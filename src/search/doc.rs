//! [`Doc`]: a doc's number in its space, and the operator that gives
//! the numbers out.

use std::{marker::PhantomData, sync::Arc};

use crate::{
    dataflow::state::{Declare, Stored},
    dataflow::{Bag, Buffer, Delta, Fingerprint, Nary, Register},
    error::Result,
    schema::At,
    store::codec::{Codec, DecodeError, Layout, LayoutHash, OrderedCodec, ResidentSize, Trust},
    store::merge::{Change, Mergeless},
    store::txn::{KeyspaceId, WriteTx},
    stream::Data,
};

/// A doc of the space `S`: a small number standing for one key of a
/// [`Docs`](super::Docs) view.
///
/// Numbers are dense, so a set of docs is a [`Bitmap`](super::Bitmap)
/// and a value per doc is an array. They are internal to one store: a
/// rebuild gives them out afresh and a deleted doc's number goes to a
/// later one, so a number is never a public key and never leaves in a
/// subscription. The space is in the type so that sets and columns of
/// one numbering are not used with the docs of another.
pub struct Doc<S>(u32, PhantomData<fn() -> S>);

impl<S> Doc<S> {
    /// The doc numbered `n`. A number means something only beside the
    /// [`Docs`](super::Docs) view that gave it out.
    #[inline]
    pub const fn from_number(n: u32) -> Self {
        Doc(n, PhantomData)
    }

    #[inline]
    pub const fn number(self) -> u32 {
        self.0
    }
}

impl<S> Clone for Doc<S> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S> Copy for Doc<S> {}
impl<S> PartialEq for Doc<S> {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0
    }
}
impl<S> Eq for Doc<S> {}
impl<S> PartialOrd for Doc<S> {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl<S> Ord for Doc<S> {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.0.cmp(&o.0)
    }
}
impl<S> std::hash::Hash for Doc<S> {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.0.hash(h);
    }
}
impl<S> std::fmt::Debug for Doc<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

impl<S> ResidentSize for Doc<S> {
    fn resident_size(&self) -> usize {
        size_of::<Self>()
    }
}
impl<S> Layout for Doc<S> {
    fn layout(l: &mut LayoutHash) {
        l.atom("doc");
    }
}
impl<S> Codec for Doc<S> {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
    }
    fn decode(b: &mut &[u8]) -> Result<Self, DecodeError> {
        u32::decode(b).map(Doc::from_number)
    }
    fn encode_size(&self) -> usize {
        self.0.encode_size()
    }
}
impl<S> OrderedCodec for Doc<S> {
    fn encode_ordered(&self, out: &mut Vec<u8>) {
        self.0.encode_ordered(out);
    }
    fn decode_ordered(b: &mut &[u8]) -> Result<Self, DecodeError> {
        u32::decode_ordered(b).map(Doc::from_number)
    }
    fn decode_ordered_in(b: &mut &[u8], trust: Trust) -> Result<Self, DecodeError> {
        u32::decode_ordered_in(b, trust).map(Doc::from_number)
    }
    fn encode_ordered_size(&self) -> usize {
        self.0.encode_ordered_size()
    }
}

/// `key`'s value in a register keyspace, shared where the store can
/// share it: its own decoded copy of a table's value.
pub(crate) fn shared<K, V>(
    at: At<'_>,
    id: KeyspaceId<K, Mergeless<V>>,
    key: &K,
) -> Result<Option<Arc<V>>>
where
    K: OrderedCodec + Clone + Send + Sync + 'static,
    V: Codec + Clone + Send + Sync + 'static,
{
    at.with(
        |s| s.get_shared(id, key),
        |tx| Ok(tx.keyspace(id).get(key)?.map(|v| Arc::new(v.into_owned()))),
    )
}

/// The keyspaces a numbering is kept in.
pub(crate) struct Numbering<S: 'static, K> {
    /// Key -> its doc.
    pub(crate) ids: KeyspaceId<K, Mergeless<Doc<S>>>,
    /// Numbers given back and not given out again yet.
    pub(crate) free: KeyspaceId<u32, ()>,
    /// The number after the highest ever given out.
    pub(crate) next: KeyspaceId<(), Mergeless<u32>>,
}

impl<S: 'static, K> Clone for Numbering<S, K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S: 'static, K> Copy for Numbering<S, K> {}

/// Numbers the keys of a register's rows: each key present gets a
/// [`Doc`], kept while the key is and given to another key afterwards.
/// Emits every row under its key's doc, `(doc, (key, value))`, so what
/// is derived from the numbered rows moves with the numbering: a row
/// that leaves, leaves under the number it arrived with.
///
/// The input must be a register's changes as rows: per key, at most one
/// row leaving and one arriving in a run.
pub(crate) struct Number<S: 'static, K, V> {
    at: Numbering<S, K>,
    scratch: Bag<(K, V)>,
}

impl<S: 'static, K: Ord, V: Ord> Number<S, K, V> {
    pub(crate) fn new(at: Numbering<S, K>) -> Self {
        Number {
            at,
            scratch: Bag::new(),
        }
    }
}

/// One key's rows in a run.
struct Group<S> {
    rows: std::ops::Range<usize>,
    old: Option<Doc<S>>,
    arrives: bool,
}

impl<S: 'static, K: Data, V: Data> Number<S, K, V> {
    fn run(
        &mut self,
        tx: &mut WriteTx,
        batches: &[&Bag<(K, V)>],
        out: &mut Bag<(Doc<S>, (K, V))>,
    ) -> Result<()> {
        let rows: &Bag<(K, V)> = if let [only] = batches {
            only
        } else {
            self.scratch.clear();
            for b in batches {
                for (t, d) in b.diffs() {
                    self.scratch.push(t.clone(), d);
                }
            }
            self.scratch.consolidate();
            &self.scratch
        };
        let rows: Vec<(&(K, V), Delta)> = rows.diffs().collect();
        if rows.is_empty() {
            return Ok(());
        }

        // each key's doc as it was, read in key order
        let mut groups: Vec<Group<S>> = Vec::new();
        let mut ks = tx.keyspace(self.at.ids);
        let mut lookup = ks.lookup();
        let mut i = 0;
        while i < rows.len() {
            let key = &rows[i].0.0;
            let mut j = i;
            let mut arrives = false;
            while j < rows.len() && rows[j].0.0 == *key {
                arrives |= rows[j].1 > 0;
                j += 1;
            }
            groups.push(Group {
                rows: i..j,
                old: lookup.get(key)?.map(|d| *d),
                arrives,
            });
            i = j;
        }
        drop(lookup);

        // numbers for the keys that are new: those given back first
        let need = groups
            .iter()
            .filter(|g| g.arrives && g.old.is_none())
            .count();
        let mut fresh: Vec<u32> = Vec::with_capacity(need);
        if need > 0 {
            let mut free = tx.keyspace(self.at.free);
            for found in free.range(..).take(need) {
                fresh.push(*found?.0);
            }
            for n in &fresh {
                free.absorb(*n, Change::Delete(()))?;
            }
            let short = (need - fresh.len()) as u32;
            if short > 0 {
                let mut next = tx.keyspace(self.at.next);
                let from = next.get(&())?.map_or(0, |n| *n);
                let to = from.checked_add(short).expect("more than 2^32 docs");
                fresh.extend(from..to);
                let change = match from {
                    0 => Change::Insert(to),
                    _ => Change::Replace(from, to),
                };
                next.absorb((), change)?;
            }
        }

        let mut fresh = fresh.into_iter();
        let mut freed = Vec::new();
        let mut ids = tx.keyspace(self.at.ids);
        for g in groups {
            let key = &rows[g.rows.start].0.0;
            let new = match (g.arrives, g.old) {
                (false, _) => None,
                (true, Some(doc)) => Some(doc),
                (true, None) => Some(Doc::from_number(fresh.next().expect("counted"))),
            };
            match (g.old, new) {
                (None, Some(n)) => ids.absorb(key.clone(), Change::Insert(n))?,
                (Some(o), None) => {
                    ids.absorb(key.clone(), Change::Delete(o))?;
                    freed.push(o.number());
                }
                _ => {}
            }
            for (row, d) in &rows[g.rows] {
                // a row leaving a key that has no doc was never numbered
                if let Some(doc) = if *d > 0 { new } else { g.old } {
                    out.push((doc, (*row).clone()), *d);
                }
            }
        }
        let mut free = tx.keyspace(self.at.free);
        for n in freed {
            free.absorb(n, Change::Insert(()))?;
        }
        Ok(())
    }
}

impl<S: 'static, K: Data, V: Data> Nary for Number<S, K, V> {
    type Takes = Bag<(K, V)>;
    type Gives = Bag<(Doc<S>, (K, V))>;
    type State = ();

    fn state(&self) {}

    fn keyspaces(&self) -> Vec<Declare> {
        vec![
            Declare::derived(self.at.ids),
            Declare::derived(self.at.free),
            Declare::derived(self.at.next),
        ]
    }

    fn fingerprint(&self, fp: &mut Fingerprint) {
        fp.write_u64(self.at.ids.raw());
    }

    fn scratch(&mut self, release: bool) -> usize {
        Buffer::scratch(&mut self.scratch, release)
    }

    fn eval(&mut self, tx: &mut WriteTx, batches: &[&Self::Takes], out: &mut Self::Gives) {
        if self.run(tx, batches, out).is_err() {
            Buffer::clear(out);
        }
    }
}

/// The numbered rows of a [`Number`] node as the changes of its
/// `key -> doc` register, whose state it stands in for: what a join
/// against the numbering reads. Keeps nothing.
pub(crate) struct IdChanges<S: 'static, K, V> {
    ids: KeyspaceId<K, Mergeless<Doc<S>>>,
    _v: PhantomData<fn() -> V>,
}

impl<S: 'static, K, V> IdChanges<S, K, V> {
    pub(crate) fn new(ids: KeyspaceId<K, Mergeless<Doc<S>>>) -> Self {
        IdChanges {
            ids,
            _v: PhantomData,
        }
    }
}

impl<S: 'static, K: Data, V: Data> Nary for IdChanges<S, K, V> {
    type Takes = Bag<(Doc<S>, (K, V))>;
    type Gives = Register<K, Mergeless<Doc<S>>>;
    type State = Stored<K, Mergeless<Doc<S>>>;

    fn state(&self) -> Self::State {
        Stored::new(self.ids)
    }

    fn fingerprint(&self, fp: &mut Fingerprint) {
        fp.write_u64(self.ids.raw());
    }

    fn eval(&mut self, _: &mut WriteTx, batches: &[&Self::Takes], out: &mut Self::Gives) {
        // (key, leaving?, doc): a key's leaving row sorts before its
        // arriving one
        let mut moves: Vec<(&K, bool, Doc<S>)> = Vec::new();
        for b in batches {
            for ((doc, (k, _)), d) in b.diffs() {
                moves.push((k, d > 0, *doc));
            }
        }
        moves.sort();
        let mut moves = moves.into_iter().peekable();
        while let Some((k, arrives, doc)) = moves.next() {
            let (mut old, mut new) = (None, None);
            match arrives {
                true => new = Some(doc),
                false => old = Some(doc),
            }
            while let Some((_, arrives, doc)) = moves.next_if(|m| m.0 == k) {
                match arrives {
                    true => new = Some(doc),
                    false => old = Some(doc),
                }
            }
            let Some(change) = Change::between(old, new) else {
                continue;
            };
            out.absorb_one(k.clone(), change);
        }
    }
}
