//! [`SetIndex`]: for each value, the docs having it, as a bitmap.

use std::{
    borrow::Cow,
    cell::{Cell, OnceCell},
    collections::BinaryHeap,
    marker::PhantomData,
    ops::{Bound, Deref, RangeBounds},
    sync::Arc,
};

use crate::{
    dataflow::state::Declare,
    dataflow::{Bag, Buffer, Delta, Fingerprint, Nary, NodeRef, vec_scratch},
    error::Result,
    schema::{
        At, Data, Grouped, KeyedFeed, Root, Rows, Shared,
        view::{SlotCore, ViewDecl},
    },
    store::codec::{Codec, OrderedCodec},
    store::merge::{Change, Merge, Mergeless},
    store::txn::{KeyspaceId, WriteTx},
};

use super::{
    bitmap::{Bitmap, Container, Dense},
    doc::{Doc, shared},
};

/// A value's directory entry: how many docs have it, and the chunks of
/// the doc space its bitmap has a container in.
type Dir = (u32, Vec<u16>);

/// For each value of `T`, the set of docs of `S` having it: the index
/// behind an equality filter, a facet, and, read over a range of
/// values, a range filter.
///
/// Defined from a numbered stream ([`Docs`](super::Docs), or anything
/// keyed by [`Doc`]) and a function giving each row's values. A doc is
/// in a value's set once however often its row names the value.
///
/// A set is kept as a compressed bitmap in chunks of 65536 docs, each
/// chunk written whole when a doc enters or leaves it; a read shares
/// the store's decoded chunks rather than copying them.
pub struct SetIndex<S, T>(PhantomData<fn() -> (S, T)>);

/// An index read over a range of its values: a [`SetIndex`] over
/// numbers or dates, with [`SetIndexRead::range`] the docs between two
/// bounds. One bitmap per distinct value, which suits years, prices in
/// whole units and the like; a continuous measure wants rounding to a
/// bucket first.
pub type RangeIndex<S, N> = SetIndex<S, N>;

/// The keyspaces of a [`SetIndex`].
pub struct SetAt<S: 'static, T: 'static> {
    /// `(value, chunk)` -> the chunk's docs.
    pub(crate) bits: KeyspaceId<(T, u16), Mergeless<Container>>,
    /// Value -> its size and chunks: the value dictionary too.
    pub(crate) dir: KeyspaceId<T, Mergeless<Dir>>,
    _s: PhantomData<fn() -> S>,
}

impl<S, T> Clone for SetAt<S, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S, T> Copy for SetAt<S, T> {}

/// The values of a ranked index by size: `(u32::MAX - size, value)`.
pub(crate) type Top<T> = KeyspaceId<(u32, T), ()>;

/// Each row's values, into the vector.
pub(crate) type Values<R, T> = Box<dyn Fn(&R, &mut Vec<T>) + Send + Sync>;

/// Groups read before they are written, so that a rebuild's first run
/// holds a window of old containers and not all of them.
const WINDOW: usize = 1024;

/// The node keeping a set index. Emits `(value, doc)` as a doc enters
/// or leaves a value's set.
pub(crate) struct Sets<S: 'static, R, T: 'static> {
    at: SetAt<S, T>,
    /// Kept too, if the index is ranked.
    top: Option<Top<T>>,
    values: Values<R, T>,
    vals: Vec<T>,
    moves: Vec<((T, Doc<S>), Delta)>,
}

/// One value's changes in a run.
struct Moved {
    /// Where the value's moves start.
    at: usize,
    len: i64,
    /// Chunks that gained a container, and that lost theirs.
    gained: Vec<u16>,
    lost: Vec<u16>,
}

impl<S: 'static, R: Data, T: Data> Sets<S, R, T> {
    fn run(
        &mut self,
        tx: &mut WriteTx,
        batches: &[&Bag<(Doc<S>, R)>],
        out: &mut Bag<(T, Doc<S>)>,
    ) -> Result<()> {
        // each row's values once, so a doc's net move per value is one
        // step either way
        self.moves.clear();
        for b in batches {
            for ((doc, row), d) in b.diffs() {
                self.vals.clear();
                (self.values)(row, &mut self.vals);
                self.vals.sort();
                self.vals.dedup();
                for v in self.vals.drain(..) {
                    self.moves.push(((v, *doc), d));
                }
            }
        }
        self.moves.sort_by(|a, b| a.0.cmp(&b.0));
        let mut kept = 0;
        for i in 0..self.moves.len() {
            if kept > 0 && self.moves[kept - 1].0 == self.moves[i].0 {
                self.moves[kept - 1].1 += self.moves[i].1;
            } else {
                self.moves.swap(kept, i);
                kept += 1;
            }
        }
        self.moves.truncate(kept);
        self.moves.retain(|m| m.1 != 0);
        let moves = &self.moves;
        let chunk = |i: usize| (moves[i].0.1.number() >> 16) as u16;

        let mut moved: Vec<Moved> = Vec::new();
        let mut i = 0;
        while i < moves.len() {
            // a window of chunks as they were, read in key order
            let mut groups: Vec<(std::ops::Range<usize>, Option<Container>)> = Vec::new();
            {
                let mut ks = tx.keyspace(self.at.bits);
                let mut lookup = ks.lookup();
                while i < moves.len() && groups.len() < WINDOW {
                    let (value, hi) = (&moves[i].0.0, chunk(i));
                    let mut j = i + 1;
                    while j < moves.len() && moves[j].0.0 == *value && chunk(j) == hi {
                        j += 1;
                    }
                    let old = lookup.get(&(value.clone(), hi))?.map(Cow::into_owned);
                    groups.push((i..j, old));
                    i = j;
                }
            }
            let mut ks = tx.keyspace(self.at.bits);
            for (rows, old) in groups {
                let (value, hi) = (&moves[rows.start].0.0, chunk(rows.start));
                if moved.last().is_none_or(|m| moves[m.at].0.0 != *value) {
                    moved.push(Moved {
                        at: rows.start,
                        len: 0,
                        gained: Vec::new(),
                        lost: Vec::new(),
                    });
                }
                let m = moved.last_mut().expect("pushed");
                let mut new = old.clone().unwrap_or_default();
                for ((_, doc), d) in &moves[rows] {
                    let low = doc.number() as u16;
                    let step = match *d > 0 {
                        true if new.insert(low) => 1,
                        false if new.remove(low) => -1,
                        _ => continue,
                    };
                    m.len += step;
                    out.push((value.clone(), *doc), step);
                }
                let change = match (old, new.is_empty()) {
                    (None, true) => continue,
                    (None, false) => {
                        m.gained.push(hi);
                        Change::Insert(new)
                    }
                    (Some(o), true) => {
                        m.lost.push(hi);
                        Change::Delete(o)
                    }
                    (Some(o), false) if o == new => continue,
                    (Some(o), false) => Change::Replace(o, new),
                };
                ks.absorb((value.clone(), hi), change)?;
            }
        }

        for m in moved {
            if m.len == 0 && m.gained.is_empty() && m.lost.is_empty() {
                continue;
            }
            let value = &moves[m.at].0.0;
            let mut ks = tx.keyspace(self.at.dir);
            let old: Option<Dir> = ks.get(value)?.map(Cow::into_owned);
            let (old_len, mut chunks) = old.clone().unwrap_or_default();
            chunks.retain(|c| !m.lost.contains(c));
            chunks.extend(m.gained);
            chunks.sort_unstable();
            chunks.dedup();
            let len = (i64::from(old_len) + m.len).max(0) as u32;
            let new = (len > 0).then_some((len, chunks));
            let change = match (old, new) {
                (None, None) => continue,
                (None, Some(n)) => Change::Insert(n),
                (Some(o), None) => Change::Delete(o),
                (Some(o), Some(n)) => Change::Replace(o, n),
            };
            ks.absorb(value.clone(), change)?;
            if let Some(top) = self.top
                && old_len != len
            {
                let mut ks = tx.keyspace(top);
                if old_len > 0 {
                    ks.absorb((u32::MAX - old_len, value.clone()), Change::Delete(()))?;
                }
                if len > 0 {
                    ks.absorb((u32::MAX - len, value.clone()), Change::Insert(()))?;
                }
            }
        }
        Ok(())
    }
}

impl<S: 'static, R: Data, T: Data> Nary for Sets<S, R, T> {
    type Takes = Bag<(Doc<S>, R)>;
    type Gives = Bag<(T, Doc<S>)>;
    type State = ();

    fn state(&self) {}

    fn keyspaces(&self) -> Vec<Declare> {
        let mut all = vec![
            Declare::derived(self.at.bits),
            Declare::derived(self.at.dir),
        ];
        all.extend(self.top.map(Declare::derived));
        all
    }

    fn fingerprint(&self, fp: &mut Fingerprint) {
        fp.write_u64(self.at.bits.raw());
        fp.write_u64(u64::from(self.top.is_some()));
    }

    fn scratch(&mut self, release: bool) -> usize {
        vec_scratch(&mut self.vals, release) + vec_scratch(&mut self.moves, release)
    }

    fn eval(&mut self, tx: &mut WriteTx, batches: &[&Self::Takes], out: &mut Self::Gives) {
        if self.run(tx, batches, out).is_err() {
            Buffer::clear(out);
        }
    }
}

/// A set index under `name`, over the rows `inputs` give, its values
/// kept by size in `top` if there is one.
pub(crate) fn build<S: 'static, R: Data, T: Data>(
    build: &Shared,
    name: &str,
    inputs: &[NodeRef<Bag<(Doc<S>, R)>>],
    values: Values<R, T>,
    top: Option<Top<T>>,
) -> (SetAt<S, T>, NodeRef<Bag<(T, Doc<S>)>>) {
    let mut b = build.borrow_mut();
    let at = SetAt {
        bits: b.id(&format!("{name}.bits")),
        dir: b.id(&format!("{name}.dir")),
        _s: PhantomData,
    };
    let node = b.graph.nary(
        inputs,
        Sets {
            at,
            top,
            values,
            vals: Vec::new(),
            moves: Vec::new(),
        },
    );
    (at, node)
}

/// The builder slot of a [`SetIndex`]: `define` it, then it is a
/// [`Grouped`] stream of `(value, doc)`, a row as a doc enters a
/// value's set.
pub struct SetSlot<S: 'static, T: Data> {
    core: SlotCore<T, Doc<S>>,
    head: OnceCell<Grouped<T, Doc<S>>>,
    at: OnceCell<SetAt<S, T>>,
}

impl<S: 'static, T: Data> SetSlot<S, T> {
    /// Index each doc under the values `values` gives for its row.
    pub fn define<R: Data, I>(
        &self,
        from: &impl KeyedFeed<Doc<S>, R>,
        values: impl Fn(&R) -> I + Send + Sync + 'static,
    ) where
        I: IntoIterator<Item = T>,
    {
        self.define_as(from, values, None);
    }

    fn define_as<R: Data, I>(
        &self,
        from: &impl KeyedFeed<Doc<S>, R>,
        values: impl Fn(&R) -> I + Send + Sync + 'static,
        top: Option<Top<T>>,
    ) where
        I: IntoIterator<Item = T>,
    {
        self.core.defining();
        let inputs = from.inputs();
        let (at, node) = build(
            &self.core.build,
            &self.core.name,
            &inputs,
            Box::new(move |row, out| out.extend(values(row))),
            top,
        );
        let head = Rows::rooted(
            Root::at(node),
            self.core.build.clone(),
            self.core.name.clone(),
            None,
        );
        let _ = self.head.set(head);
        let _ = self.at.set(at);
    }
}

impl<S: 'static, T: Data> Deref for SetSlot<S, T> {
    type Target = Grouped<T, Doc<S>>;
    fn deref(&self) -> &Grouped<T, Doc<S>> {
        self.head.get().unwrap_or_else(|| self.core.undefined())
    }
}

impl<S: 'static, T: Data> ViewDecl for SetIndex<S, T> {
    type Slot = SetSlot<S, T>;
    type Handle = SetAt<S, T>;
    type Read<'a> = SetIndexRead<'a, S, T>;

    fn open(name: Arc<str>, build: &Shared) -> Self::Slot {
        SetSlot {
            core: SlotCore::new(name, build),
            head: OnceCell::new(),
            at: OnceCell::new(),
        }
    }

    fn finish(slot: Self::Slot) -> Self::Handle {
        match slot.at.into_inner() {
            Some(at) => at,
            None => slot.core.undefined(),
        }
    }

    fn read<'a>(h: &'a Self::Handle, at: At<'a>) -> Self::Read<'a> {
        SetIndexRead::new(*h, at)
    }
}

/// A [`SetIndex`] that keeps its values by size too: every read of a
/// `SetIndex`, and the largest values, over all docs
/// ([`top`](RankedSetIndexRead::top)) or among some
/// ([`top_in`](RankedSetIndexRead::top_in)). Costs a row per value, and
/// a write of it whenever a value's size changes.
pub struct RankedSetIndex<S, T>(PhantomData<fn() -> (S, T)>);

/// The keyspaces of a [`RankedSetIndex`].
pub struct RankedAt<S: 'static, T: 'static> {
    set: SetAt<S, T>,
    top: Top<T>,
}

/// The builder slot of a [`RankedSetIndex`]: a [`SetSlot`] in all but
/// what `define` keeps.
pub struct RankedSetSlot<S: 'static, T: Data> {
    set: SetSlot<S, T>,
    top: OnceCell<Top<T>>,
}

impl<S: 'static, T: Data> RankedSetSlot<S, T> {
    /// Index each doc under the values `values` gives for its row.
    pub fn define<R: Data, I>(
        &self,
        from: &impl KeyedFeed<Doc<S>, R>,
        values: impl Fn(&R) -> I + Send + Sync + 'static,
    ) where
        I: IntoIterator<Item = T>,
    {
        let name = format!("{}.top", self.set.core.name);
        let top = self.set.core.build.borrow_mut().id(&name);
        self.set.define_as(from, values, Some(top));
        let _ = self.top.set(top);
    }
}

impl<S: 'static, T: Data> Deref for RankedSetSlot<S, T> {
    type Target = Grouped<T, Doc<S>>;
    fn deref(&self) -> &Grouped<T, Doc<S>> {
        &self.set
    }
}

impl<S: 'static, T: Data> ViewDecl for RankedSetIndex<S, T> {
    type Slot = RankedSetSlot<S, T>;
    type Handle = RankedAt<S, T>;
    type Read<'a> = RankedSetIndexRead<'a, S, T>;

    fn open(name: Arc<str>, build: &Shared) -> Self::Slot {
        RankedSetSlot {
            set: SetIndex::open(name, build),
            top: OnceCell::new(),
        }
    }

    fn finish(slot: Self::Slot) -> Self::Handle {
        match slot.top.into_inner() {
            Some(top) => RankedAt {
                set: SetIndex::finish(slot.set),
                top,
            },
            None => slot.set.core.undefined(),
        }
    }

    fn read<'a>(h: &'a Self::Handle, at: At<'a>) -> Self::Read<'a> {
        RankedSetIndexRead {
            set: SetIndexRead::new(h.set, at),
            top: h.top,
        }
    }
}

/// Visit a keyspace's rows in `range`, in key order or the reverse,
/// until `f` returns `false`.
pub(crate) fn scan<K, M>(
    at: At<'_>,
    id: KeyspaceId<K, M>,
    range: (Bound<K>, Bound<K>),
    rev: bool,
    f: impl FnMut(&K, &M::Value) -> bool,
) -> Result<()>
where
    K: OrderedCodec + Clone + Send + Sync + 'static,
    M: Merge,
    M::Value: Codec + Clone + Send + Sync,
{
    let range2 = range.clone();
    let f = Cell::new(Some(f));
    at.with(
        |s| {
            let mut f = f.take().expect("one side runs");
            let rows = match rev {
                false => s.range(id, range2),
                true => s.range_rev(id, range2),
            };
            for row in rows {
                let (k, v) = row?;
                if !f(&k, &v) {
                    break;
                }
            }
            Ok(())
        },
        |tx| {
            let mut f = f.take().expect("one side runs");
            let mut ks = tx.keyspace(id);
            let rows = match rev {
                false => ks.range(range),
                true => ks.range_rev(range),
            };
            for row in rows {
                let (k, v) = row?;
                if !f(&k, &v) {
                    break;
                }
            }
            Ok(())
        },
    )
}

/// The reads of a [`SetIndex`].
pub struct SetIndexRead<'a, S: 'static, T: 'static> {
    at: At<'a>,
    h: SetAt<S, T>,
}

impl<S, T> Clone for SetIndexRead<'_, S, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S, T> Copy for SetIndexRead<'_, S, T> {}

/// A count with its value, ordered by count then by value descending:
/// the least of a heap of these is the entry a better one replaces.
struct Counted<T>(u64, T);

impl<T: Ord> PartialEq for Counted<T> {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}
impl<T: Ord> Eq for Counted<T> {}
impl<T: Ord> PartialOrd for Counted<T> {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl<T: Ord> Ord for Counted<T> {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        // reversed, for a max-heap whose top is the worst kept
        o.0.cmp(&self.0).then_with(|| self.1.cmp(&o.1))
    }
}

/// The chunk `hi` of `set`, if it has one.
fn chunk_of<S>(set: &Bitmap<S>, hi: u16) -> Option<&Container> {
    let chunks = set.chunks();
    chunks
        .binary_search_by_key(&hi, |c| c.0)
        .ok()
        .map(|i| &*chunks[i].1)
}

/// The bounds of a range of values as bounds on `(value, chunk)` keys.
fn chunk_bounds<T: Clone>(range: &impl RangeBounds<T>) -> (Bound<(T, u16)>, Bound<(T, u16)>) {
    let lo = match range.start_bound() {
        Bound::Included(v) => Bound::Included((v.clone(), 0)),
        Bound::Excluded(v) => Bound::Excluded((v.clone(), u16::MAX)),
        Bound::Unbounded => Bound::Unbounded,
    };
    let hi = match range.end_bound() {
        Bound::Included(v) => Bound::Included((v.clone(), u16::MAX)),
        Bound::Excluded(v) => Bound::Excluded((v.clone(), 0)),
        Bound::Unbounded => Bound::Unbounded,
    };
    (lo, hi)
}

impl<'a, S: 'static, T: Data> SetIndexRead<'a, S, T> {
    pub(crate) fn new(h: SetAt<S, T>, at: At<'a>) -> Self {
        SetIndexRead { at, h }
    }

    fn dir(&self, value: &T) -> Result<Option<Arc<Dir>>> {
        shared(self.at, self.h.dir, value)
    }

    /// The docs having `value`.
    pub fn get(&self, value: &T) -> Result<Bitmap<S>> {
        let Some(dir) = self.dir(value)? else {
            return Ok(Bitmap::new());
        };
        let mut chunks = Vec::with_capacity(dir.1.len());
        for &hi in &dir.1 {
            if let Some(c) = shared(self.at, self.h.bits, &(value.clone(), hi))? {
                chunks.push((hi, c));
            }
        }
        Ok(Bitmap::from_chunks(chunks))
    }

    /// How many docs have `value`.
    pub fn len(&self, value: &T) -> Result<u64> {
        Ok(self.dir(value)?.map_or(0, |d| u64::from(d.0)))
    }

    /// Whether `doc` has `value`.
    pub fn contains(&self, value: &T, doc: Doc<S>) -> Result<bool> {
        let key = (value.clone(), (doc.number() >> 16) as u16);
        Ok(shared(self.at, self.h.bits, &key)?.is_some_and(|c| c.contains(doc.number() as u16)))
    }

    /// The docs having any of `values`.
    pub fn any<'v>(&self, values: impl IntoIterator<Item = &'v T>) -> Result<Bitmap<S>> {
        let mut values = values.into_iter();
        let (Some(first), second) = (values.next(), values.next()) else {
            return Ok(Bitmap::new());
        };
        let first = self.get(first)?;
        let Some(second) = second else {
            return Ok(first);
        };
        let mut all = Dense::new();
        all.or(&first);
        all.or(&self.get(second)?);
        for v in values {
            all.or(&self.get(v)?);
        }
        Ok(all.finish())
    }

    /// The docs having a value in `range`.
    pub fn range(&self, range: impl RangeBounds<T>) -> Result<Bitmap<S>> {
        let mut all = Dense::new();
        scan(self.at, self.h.bits, chunk_bounds(&range), false, |k, c| {
            all.or_chunk(k.1, c);
            true
        })?;
        Ok(all.finish())
    }

    /// Visit the values in `range` a container at a time, until `f`
    /// returns `false`: each value's chunks in turn, `(value, chunk,
    /// members)` with `chunk` the high bits of the docs. In value order,
    /// or from the last value back with `rev`. One call per container
    /// read, so for reads that take values apart against a set of
    /// their own: the least or greatest value some doc of a set has,
    /// or each value's docs within a set. `f` runs inside the scan, so
    /// in a write transaction it must not read the store itself.
    pub fn each_chunk(
        &self,
        range: impl RangeBounds<T>,
        rev: bool,
        mut f: impl FnMut(&T, u16, &Container) -> bool,
    ) -> Result<()> {
        scan(self.at, self.h.bits, chunk_bounds(&range), rev, |k, c| {
            f(&k.0, k.1, c)
        })
    }

    /// The values in `range` with their sizes, in value order.
    pub fn values(&self, range: impl RangeBounds<T>) -> Result<Vec<(T, u64)>> {
        let mut all = Vec::new();
        self.each_value(range, |v, n| {
            all.push((v.clone(), n));
            true
        })?;
        Ok(all)
    }

    /// Visit the values in `range` with their sizes, in value order,
    /// until `f` returns `false`. `f` runs inside the scan, so in a
    /// write transaction it must not read the store itself.
    pub fn each_value(
        &self,
        range: impl RangeBounds<T>,
        mut f: impl FnMut(&T, u64) -> bool,
    ) -> Result<()> {
        let range = (range.start_bound().cloned(), range.end_bound().cloned());
        scan(self.at, self.h.dir, range, false, |v, d| {
            f(v, u64::from(d.0))
        })
    }

    /// How many values the index holds.
    pub fn distinct(&self) -> Result<usize> {
        let mut n = 0;
        self.each_value(.., |_, _| {
            n += 1;
            true
        })?;
        Ok(n)
    }

    /// How many docs of `within` have `value`.
    pub fn count_in(&self, value: &T, within: &Bitmap<S>) -> Result<u64> {
        let Some(dir) = self.dir(value)? else {
            return Ok(0);
        };
        let mut n = 0;
        for &hi in &dir.1 {
            let Some(theirs) = chunk_of(within, hi) else {
                continue;
            };
            if let Some(c) = shared(self.at, self.h.bits, &(value.clone(), hi))? {
                n += c.and_len(theirs) as u64;
            }
        }
        Ok(n)
    }

    /// For each value in `range` with a doc in `within`, how many: a
    /// facet's counts under a filter, in value order. One pass over the
    /// range's bitmaps, so for an index of few values.
    pub fn counts_in(
        &self,
        range: impl RangeBounds<T>,
        within: &Bitmap<S>,
    ) -> Result<Vec<(T, u64)>> {
        let mut all: Vec<(T, u64)> = Vec::new();
        scan(self.at, self.h.bits, chunk_bounds(&range), false, |k, c| {
            let n = chunk_of(within, k.1).map_or(0, |w| c.and_len(w) as u64);
            if n > 0 {
                match all.last_mut() {
                    Some(last) if last.0 == k.0 => last.1 += n,
                    _ => all.push((k.0.clone(), n)),
                }
            }
            true
        })?;
        Ok(all)
    }
}

/// The reads of a [`RankedSetIndex`]: those of a [`SetIndex`], and its
/// values by size.
pub struct RankedSetIndexRead<'a, S: 'static, T: 'static> {
    set: SetIndexRead<'a, S, T>,
    top: Top<T>,
}

impl<S, T> Clone for RankedSetIndexRead<'_, S, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S, T> Copy for RankedSetIndexRead<'_, S, T> {}

impl<'a, S: 'static, T: 'static> Deref for RankedSetIndexRead<'a, S, T> {
    type Target = SetIndexRead<'a, S, T>;
    fn deref(&self) -> &Self::Target {
        &self.set
    }
}

impl<S: 'static, T: Data> RankedSetIndexRead<'_, S, T> {
    /// The `n` largest values with their sizes, largest first and by
    /// value among equals.
    pub fn top(&self, n: usize) -> Result<Vec<(T, u64)>> {
        let mut all = Vec::with_capacity(n);
        if n == 0 {
            return Ok(all);
        }
        scan(
            self.set.at,
            self.top,
            (Bound::Unbounded, Bound::Unbounded),
            false,
            |k, ()| {
                all.push((k.1.clone(), u64::from(u32::MAX - k.0)));
                all.len() < n
            },
        )?;
        Ok(all)
    }

    /// The `n` values most common among the docs of `within`, with
    /// their counts there, most common first and by value among equals.
    /// Values are tried from the largest down, and the walk stops once
    /// no smaller value could displace one kept, so its cost follows
    /// the sizes of the leading values and not how many there are.
    pub fn top_in(&self, n: usize, within: &Bitmap<S>) -> Result<Vec<(T, u64)>> {
        if n == 0 || within.is_empty() {
            return Ok(Vec::new());
        }
        let mut best: BinaryHeap<Counted<T>> = BinaryHeap::with_capacity(n + 1);
        // a page of candidates at a time: counting reads the index, which
        // a scan in progress within a transaction does not allow
        let mut from = Bound::Unbounded;
        let mut page: Vec<(u32, T)> = Vec::new();
        'walk: loop {
            page.clear();
            scan(
                self.set.at,
                self.top,
                (from, Bound::Unbounded),
                false,
                |k, ()| {
                    page.push(k.clone());
                    page.len() < 64
                },
            )?;
            for (rank, value) in &page {
                let size = u64::from(u32::MAX - rank);
                // nothing this small can displace the worst kept
                if best.len() == n && best.peek().is_some_and(|w| w.0 > size) {
                    break 'walk;
                }
                let count = self.count_in(value, within)?;
                if count > 0 {
                    best.push(Counted(count, value.clone()));
                    if best.len() > n {
                        best.pop();
                    }
                }
            }
            match page.pop() {
                Some(last) if page.len() == 63 => from = Bound::Excluded(last),
                _ => break,
            }
        }
        Ok(best
            .into_sorted_vec()
            .into_iter()
            .map(|c| (c.1, c.0))
            .collect())
    }
}
