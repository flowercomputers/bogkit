//! [`Docs`]: the numbering of a keyed stream's keys.

use std::{cell::OnceCell, marker::PhantomData, ops::Deref, sync::Arc};

use crate::{
    dataflow::state::Stored,
    dataflow::{Bag, NodeRef},
    error::Result,
    schema::{
        At, Data, GroupedFeed, Keyed, KeyedFeed, KeyedOrigin, Root, Rows, Shared,
        read::RegisterReader,
        view::{SlotCore, ViewDecl},
    },
    stream::{Changes, dynstate::DynKeyed},
};

use super::{
    bitmap::Bitmap,
    column::{self, ColumnAt, ColumnRead},
    doc::{Doc, IdChanges, Number, Numbering},
    set::{self, SetAt, SetIndexRead},
};

/// A doc space: the keys of a [`Keyed`] stream, each given a [`Doc`]
/// number for as long as it is present.
///
/// The view is the stream it was defined from with each row under its
/// key's doc, `(doc, (key, value))`, and every index over the space is
/// defined from it: a [`SetIndex`](super::SetIndex), a
/// [`Column`](super::Column), a [`TextIndex`](super::TextIndex). So
/// there is one numbering however many indexes, and an index cannot
/// disagree with it: a row reaches each of them already numbered.
///
/// `S` names the space, any type of yours: the docs, bitmaps and
/// columns of one space do not mix with another's.
pub struct Docs<S, K, V>(PhantomData<fn() -> (S, K, V)>);

/// The keyspaces of a [`Docs`] view.
pub struct DocsAt<S: 'static, K: 'static + Send + Clone> {
    at: Numbering<S, K>,
    keys: ColumnAt<S, K>,
    live: SetAt<S, ()>,
}

impl<S, K: Send + Clone> Clone for DocsAt<S, K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S, K: Send + Clone> Copy for DocsAt<S, K> {}

/// The builder slot of a [`Docs`] view: `define` it, then it is the
/// rows it was defined from, keyed by doc.
pub struct DocsSlot<S: 'static, K: Data, V: Data> {
    core: SlotCore<Doc<S>, (K, V)>,
    head: OnceCell<Keyed<Doc<S>, (K, V)>>,
    by_key: OnceCell<Keyed<K, Doc<S>>>,
    at: OnceCell<DocsAt<S, K>>,
}

impl<S: 'static, K: Data, V: Data> DocsSlot<S, K, V> {
    /// Number the keys of `from`.
    pub fn define(&self, from: &impl KeyedFeed<K, V>) {
        self.number(from.inputs());
    }

    /// Number the keys of a stream that is a register without being
    /// typed as one: each key given by at most one row at a time, as
    /// when the rows are made from a register's by a function whose
    /// keys never collide (a release's rows, keyed by release and
    /// track). Nothing is kept to make it one, where
    /// [`define`](Self::define) would take a `Keyed` stream that keeps
    /// every row to pick one per key.
    ///
    /// The numbering is wrong, not checked, if two rows of a key are
    /// ever present at once.
    pub fn define_unique(&self, from: &impl GroupedFeed<K, V>) {
        self.number(from.inputs());
    }

    fn number(&self, inputs: Vec<NodeRef<Bag<(K, V)>>>) {
        self.core.defining();
        let (build, name) = (&self.core.build, &self.core.name);
        let mut b = build.borrow_mut();
        let at = Numbering {
            ids: b.id(&format!("{name}.ids")),
            free: b.id(&format!("{name}.free")),
            next: b.id(&format!("{name}.next")),
        };
        let node = b.graph.nary(&inputs, Number::new(at));
        drop(b);
        let (keys, _) = column::build(
            build,
            &format!("{name}.keys"),
            &[node],
            Box::new(|slot, (key, _): &(K, V), arrives| *slot = arrives.then(|| key.clone())),
        );
        let (live, _) = set::build(
            build,
            &format!("{name}.live"),
            &[node],
            Box::new(|_: &(K, V), out| out.push(())),
            None,
        );
        let head = Rows::rooted(Root::at(node), build.clone(), name.clone(), None);

        // key -> doc, read where the numbering keeps it
        let ids = at.ids;
        let changes =
            Changes::lazy(move |g| g.nary(&[node], IdChanges::<S, K, V>::new(ids)).rows());
        let origin = KeyedOrigin::register(
            DynKeyed::new(Stored::new(ids)),
            changes.clone(),
            Arc::new(RegisterReader::plain(ids)),
        );
        let by_key =
            Rows::at_register(changes, origin, build.clone(), format!("{name}.ids").into());
        let _ = self.head.set(head);
        let _ = self.by_key.set(by_key);
        let _ = self.at.set(DocsAt { at, keys, live });
    }

    /// Each key's doc, as a stream keyed by the key: what rows naming a
    /// key are joined against to learn its doc.
    pub fn by_key(&self) -> &Keyed<K, Doc<S>> {
        self.by_key.get().unwrap_or_else(|| self.core.undefined())
    }
}

impl<S: 'static, K: Data, V: Data> Deref for DocsSlot<S, K, V> {
    type Target = Keyed<Doc<S>, (K, V)>;
    fn deref(&self) -> &Keyed<Doc<S>, (K, V)> {
        self.head.get().unwrap_or_else(|| self.core.undefined())
    }
}

impl<S: 'static, K: Data, V: Data> ViewDecl for Docs<S, K, V> {
    type Slot = DocsSlot<S, K, V>;
    type Handle = DocsAt<S, K>;
    type Read<'a> = DocsRead<'a, S, K>;

    fn open(name: Arc<str>, build: &Shared) -> Self::Slot {
        DocsSlot {
            core: SlotCore::new(name, build),
            head: OnceCell::new(),
            by_key: OnceCell::new(),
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
        DocsRead { at, h: *h }
    }
}

/// The reads of a [`Docs`] view.
pub struct DocsRead<'a, S: 'static, K: 'static + Send + Clone> {
    at: At<'a>,
    h: DocsAt<S, K>,
}

impl<S, K: Send + Clone> Clone for DocsRead<'_, S, K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S, K: Send + Clone> Copy for DocsRead<'_, S, K> {}

impl<'a, S: 'static, K: Data> DocsRead<'a, S, K> {
    /// `key`'s doc, if the key is present.
    pub fn doc(&self, key: &K) -> Result<Option<Doc<S>>> {
        let id = self.h.at.ids;
        self.at.with(
            |s| Ok(s.get(id, key)?.map(|d| *d)),
            |tx| Ok(tx.keyspace(id).get(key)?.map(|d| *d)),
        )
    }

    /// `doc`'s key, if the doc is live.
    pub fn key(&self, doc: Doc<S>) -> Result<Option<K>> {
        self.keys().get(doc)
    }

    /// The docs' keys as a column: for the keys of a page of results,
    /// through a [cursor](ColumnRead::cursor).
    pub fn keys(&self) -> ColumnRead<'a, S, K> {
        ColumnRead::new(self.h.keys, self.at)
    }

    /// Every live doc: what "all" and "not" are taken against.
    pub fn live(&self) -> Result<Bitmap<S>> {
        SetIndexRead::new(self.h.live, self.at).get(&())
    }

    /// How many docs are live.
    pub fn len(&self) -> Result<u64> {
        SetIndexRead::new(self.h.live, self.at).len(&())
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// One more than the highest number ever given out: the length an
    /// array indexed by doc number needs.
    pub fn bound(&self) -> Result<u32> {
        let id = self.h.at.next;
        self.at.with(
            |s| Ok(s.get(id, &())?.map_or(0, |n| *n)),
            |tx| Ok(tx.keyspace(id).get(&())?.map_or(0, |n| *n)),
        )
    }
}
