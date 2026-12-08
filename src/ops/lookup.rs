//! [`Lookup`]: the key-preserving foreign-key join, and [`Looked`], the
//! state it computes from its parents instead of storing.

use std::sync::Arc;

use crate::{
    dataflow::state::{Declare, Edge, KeyedState, State, When},
    dataflow::{Binary, Delta, Fingerprint, Register},
    error::Result,
    store::codec::OrderedCodec,
    store::merge::{Change, Mergeless},
    store::txn::{KeyspaceId, WriteTx},
};

use super::dirty_keys_into;
use crate::stream::prelude::*;

/// The foreign key of a left row, if it has one.
pub type ForeignKeyOf<K, A, FK> = Arc<dyn Fn(&K, &A) -> Option<FK> + Send + Sync>;

/// What a left row and the right row its foreign key names (if there is
/// one) make, if anything.
pub type LookupWith<K, A, B, O> = Arc<dyn Fn(&K, &A, Option<&B>) -> Option<O> + Send + Sync>;

/// Which left rows name each foreign key: `(fk, Val(pk))`, nothing else.
pub type ForeignKeyIndex<FK, K> = KeyspaceId<(FK, Edge<K>), ()>;

/// The one value of `key` in a register-shaped state, if present.
fn one<S: State>(s: &S, tx: &mut WriteTx, key: &S::Key, when: When) -> Result<Option<S::Value>> {
    let mut out = None;
    s.group(tx, key, when, &mut |v, d| {
        if d > 0 {
            out = Some(v.clone());
            false
        } else {
            true
        }
    })?;
    Ok(out)
}

/// The output of a [`Lookup`] as a register, read on demand:
/// `f(k, left[k], right[fk(k, left[k])])`. Stores nothing, so a
/// consumer reading it by the left key costs one read of each side.
pub struct Looked<L: State, R: State, O> {
    left: L,
    right: R,
    fk: ForeignKeyOf<L::Key, L::Value, R::Key>,
    f: LookupWith<L::Key, L::Value, R::Value, O>,
}

impl<L: State, R: State, O> Clone for Looked<L, R, O> {
    fn clone(&self) -> Self {
        Looked {
            left: self.left.clone(),
            right: self.right.clone(),
            fk: self.fk.clone(),
            f: self.f.clone(),
        }
    }
}

impl<L: State, R: State, O> Looked<L, R, O> {
    pub fn new(
        left: L,
        right: R,
        fk: ForeignKeyOf<L::Key, L::Value, R::Key>,
        f: LookupWith<L::Key, L::Value, R::Value, O>,
    ) -> Self {
        Looked { left, right, fk, f }
    }
}

impl<L, R, O> State for Looked<L, R, O>
where
    L: State,
    R: State,
    O: Clone + Send + 'static,
{
    type Key = L::Key;
    type Value = O;
    type Delta = Register<L::Key, Mergeless<O>>;

    fn rows(delta: &Self::Delta, f: &mut dyn FnMut(&L::Key, &O, Delta)) {
        for (k, c) in delta.iter() {
            if let Some(o) = c.old_value() {
                f(k, o, -1);
            }
            if let Some(n) = c.new_value() {
                f(k, n, 1);
            }
        }
    }

    fn group(
        &self,
        tx: &mut WriteTx,
        key: &L::Key,
        when: When,
        f: &mut dyn FnMut(&O, Delta) -> bool,
    ) -> Result<()> {
        if let Some(o) = self.get(tx, key, when)? {
            f(&o, 1);
        }
        Ok(())
    }

    fn total(&self, tx: &mut WriteTx, key: &L::Key, when: When) -> Result<Delta> {
        Ok(self.get(tx, key, when)?.is_some() as Delta)
    }
}

impl<L, R, O> KeyedState for Looked<L, R, O>
where
    L: State,
    R: State,
    O: Clone + Send + 'static,
{
    fn get(&self, tx: &mut WriteTx, key: &L::Key, when: When) -> Result<Option<O>> {
        let Some(a) = one(&self.left, tx, key, when)? else {
            return Ok(None);
        };
        let b = match (self.fk)(key, &a) {
            Some(fk) => one(&self.right, tx, &fk, when)?,
            None => None,
        };
        Ok((self.f)(key, &a, b.as_ref()))
    }

    fn changes(delta: &Self::Delta, f: &mut dyn FnMut(&L::Key, Option<&O>, Option<&O>)) {
        for (k, c) in delta.iter() {
            f(k, c.old_value(), c.new_value());
        }
    }
}

/// For each left row `(k, a)` of a register, the right row
/// `right[fk(k, a)]` if there is one, and their output
/// `f(k, a, right)`, still keyed by `k`: a LEFT JOIN along a foreign key
/// that keeps the left key, or an inner one where `f` gives `None`
/// without a right row.
///
/// It stores only [`ForeignKeyIndex`], which left rows name each foreign
/// key, to find the rows a right change touches. Its output is
/// [`Looked`], read from both parents on demand. A run recomputes each
/// key whose left row changed or whose right row (old or new) changed,
/// as of the run's start and end, so a key changed on both sides at once
/// changes once. Each right row the run needs is read once.
pub struct Lookup<L: State, R: State, O> {
    looked: Looked<L, R, O>,
    index: ForeignKeyIndex<R::Key, L::Key>,
    /// Scratch, reused across runs: the keys to recompute, each with
    /// whether its left row changed; the right keys that changed; each
    /// dirty key's left rows and foreign keys at the run's start and
    /// end; and the right rows those name, sorted by `(fk, at the end)`.
    dirty: Vec<(L::Key, bool)>,
    fks: Vec<R::Key>,
    rows: Vec<Sides<L::Value, R::Key>>,
    rights: Vec<Right<R::Key, R::Value>>,
}

/// One dirty key's left row and foreign key, at the run's start and end.
struct Sides<A, FK> {
    old: Option<(A, Option<FK>)>,
    new: Option<(A, Option<FK>)>,
}

/// A right row as of the run's start (`false`) or end (`true`).
type Right<FK, B> = ((FK, bool), Option<B>);

impl<L: State, R: State, O> Lookup<L, R, O> {
    pub fn new(looked: Looked<L, R, O>, index: ForeignKeyIndex<R::Key, L::Key>) -> Self {
        Lookup {
            looked,
            index,
            dirty: Vec::new(),
            fks: Vec::new(),
            rows: Vec::new(),
            rights: Vec::new(),
        }
    }
}

impl<L, R, O> Lookup<L, R, O>
where
    L: State,
    L::Key: OrderedCodec + Sync,
    R: State,
    R::Key: OrderedCodec + Sync,
    O: Clone + PartialEq + Send + 'static,
{
    fn run(
        &mut self,
        tx: &mut WriteTx,
        l: &L::Delta,
        r: &R::Delta,
        out: &mut Register<L::Key, Mergeless<O>>,
    ) -> Result<()> {
        self.dirty.clear();
        self.fks.clear();
        self.rows.clear();
        self.rights.clear();
        let dirty = &mut self.dirty;
        L::rows(l, &mut |k, _, _| {
            if dirty.last().is_none_or(|(last, _)| last != k) {
                dirty.push((k.clone(), true));
            }
        });
        // the rows naming a changed right key: the index as of the run's
        // start, which for rows whose left side did not change is also
        // its end
        dirty_keys_into::<R>(r, &mut self.fks);
        if !self.fks.is_empty() {
            let mut ix = tx.keyspace(self.index);
            for fk in &self.fks {
                let span = (fk.clone(), Edge::Lo)..=(fk.clone(), Edge::Hi);
                for row in ix.range(span) {
                    let (key, _) = row?;
                    if let (_, Edge::Val(k)) = &*key {
                        self.dirty.push((k.clone(), false));
                    }
                }
            }
        }
        // each key once, as left-dirty if it is
        self.dirty.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        self.dirty.dedup_by(|a, b| a.0 == b.0);

        self.read_lefts(tx)?;
        self.read_rights(tx)?;
        self.emit(out);
        Ok(())
    }

    /// Each dirty key's left rows and foreign keys, keeping the index
    /// up to date, and the right rows they name, to read.
    fn read_lefts(&mut self, tx: &mut WriteTx) -> Result<()> {
        let fk = &self.looked.fk;
        for (k, left_changed) in &self.dirty {
            let new = one(&self.looked.left, tx, k, When::New)?;
            let old = if *left_changed {
                one(&self.looked.left, tx, k, When::Old)?
            } else {
                new.clone()
            };
            let old = old.map(|a| {
                let fk = fk(k, &a);
                (a, fk)
            });
            let new = new.map(|a| {
                let fk = fk(k, &a);
                (a, fk)
            });
            let old_fk = old.as_ref().and_then(|(_, fk)| fk.as_ref());
            let new_fk = new.as_ref().and_then(|(_, fk)| fk.as_ref());
            if *left_changed && old_fk != new_fk {
                let mut ix = tx.keyspace(self.index);
                if let Some(o) = old_fk {
                    ix.absorb((o.clone(), Edge::Val(k.clone())), Change::Delete(()))?;
                }
                if let Some(n) = new_fk {
                    ix.absorb((n.clone(), Edge::Val(k.clone())), Change::Insert(()))?;
                }
            }
            if let Some(o) = old_fk {
                self.rights.push(((o.clone(), false), None));
            }
            if let Some(n) = new_fk {
                self.rights.push(((n.clone(), true), None));
            }
            self.rows.push(Sides { old, new });
        }
        Ok(())
    }

    /// Read each right row the dirty keys name, once.
    fn read_rights(&mut self, tx: &mut WriteTx) -> Result<()> {
        self.rights.sort_by(|a, b| a.0.cmp(&b.0));
        self.rights.dedup_by(|a, b| a.0 == b.0);
        for ((fk, new), b) in &mut self.rights {
            let when = if *new { When::New } else { When::Old };
            *b = one(&self.looked.right, tx, fk, when)?;
        }
        Ok(())
    }

    fn emit(&self, out: &mut Register<L::Key, Mergeless<O>>) {
        let f = &self.looked.f;
        let right = |fk: &Option<R::Key>, new: bool| -> Option<&R::Value> {
            let fk = fk.as_ref()?;
            let i = self
                .rights
                .binary_search_by(|((k, n), _)| k.cmp(fk).then(n.cmp(&new)))
                .expect("every named right row was read");
            self.rights[i].1.as_ref()
        };
        for ((k, _), sides) in self.dirty.iter().zip(&self.rows) {
            let old = sides
                .old
                .as_ref()
                .and_then(|(a, fk)| f(k, a, right(fk, false)));
            let new = sides
                .new
                .as_ref()
                .and_then(|(a, fk)| f(k, a, right(fk, true)));
            let change = match (old, new) {
                (None, None) => continue,
                (Some(o), Some(n)) if o == n => continue,
                (None, Some(n)) => Change::Insert(n),
                (Some(o), None) => Change::Delete(o),
                (Some(o), Some(n)) => Change::Replace(o, n),
            };
            out.absorb_one(k.clone(), change);
        }
    }
}

impl<L, R, O> Binary for Lookup<L, R, O>
where
    L: State,
    L::Key: OrderedCodec + Sync,
    R: State,
    R::Key: OrderedCodec + Sync,
    O: Clone + PartialEq + Send + 'static,
{
    type Left = L::Delta;
    type Right = R::Delta;
    type Gives = Register<L::Key, Mergeless<O>>;
    type State = ();

    fn state(&self) {}

    fn keyspaces(&self) -> Vec<Declare> {
        vec![Declare::derived(self.index)]
    }

    fn fingerprint(&self, fp: &mut Fingerprint) {
        fp.write_u64(self.index.raw());
    }

    fn scratch(&mut self, release: bool) -> usize {
        crate::dataflow::vec_scratch(&mut self.dirty, release)
            + crate::dataflow::vec_scratch(&mut self.fks, release)
            + crate::dataflow::vec_scratch(&mut self.rows, release)
            + crate::dataflow::vec_scratch(&mut self.rights, release)
    }

    fn eval(&mut self, tx: &mut WriteTx, l: &L::Delta, r: &R::Delta, out: &mut Self::Gives) {
        // on failure the tx has failed, and the graph stops after this node
        let _ = self.run(tx, l, r, out);
    }
}

/// [`Lookup`] with the key as its own foreign key: a same-key join of
/// two registers, [`Keyed::with`] and [`Keyed::left_with`]. Its output is
/// the same [`Looked`], with `fk` the identity, but it stores nothing at
/// all: a right change at `k` touches only the left row at `k`, so it
/// needs no index. A run recomputes each key either side changed, once,
/// as of the run's start and end.
pub struct SameKey<L: State, R: State, O> {
    looked: Looked<L, R, O>,
    /// Scratch, reused across runs: the keys to recompute.
    dirty: Vec<L::Key>,
}

impl<L: State, R: State, O> SameKey<L, R, O> {
    /// `looked`'s `fk` must give the left key itself.
    pub fn new(looked: Looked<L, R, O>) -> Self {
        SameKey {
            looked,
            dirty: Vec::new(),
        }
    }
}

impl<L, R, O> SameKey<L, R, O>
where
    L: State,
    R: State<Key = L::Key>,
    O: Clone + PartialEq + Send + 'static,
{
    fn run(
        &mut self,
        tx: &mut WriteTx,
        l: &L::Delta,
        r: &R::Delta,
        out: &mut Register<L::Key, Mergeless<O>>,
    ) -> Result<()> {
        self.dirty.clear();
        dirty_keys_into::<L>(l, &mut self.dirty);
        dirty_keys_into::<R>(r, &mut self.dirty);
        self.dirty.sort_unstable();
        self.dirty.dedup();
        for k in &self.dirty {
            let old = self.looked.get(tx, k, When::Old)?;
            let new = self.looked.get(tx, k, When::New)?;
            let change = match (old, new) {
                (None, None) => continue,
                (Some(o), Some(n)) if o == n => continue,
                (None, Some(n)) => Change::Insert(n),
                (Some(o), None) => Change::Delete(o),
                (Some(o), Some(n)) => Change::Replace(o, n),
            };
            out.absorb_one(k.clone(), change);
        }
        Ok(())
    }
}

impl<L, R, O> Binary for SameKey<L, R, O>
where
    L: State,
    R: State<Key = L::Key>,
    O: Clone + PartialEq + Send + 'static,
{
    type Left = L::Delta;
    type Right = R::Delta;
    type Gives = Register<L::Key, Mergeless<O>>;
    type State = ();

    fn state(&self) {}

    fn scratch(&mut self, release: bool) -> usize {
        crate::dataflow::vec_scratch(&mut self.dirty, release)
    }

    fn eval(&mut self, tx: &mut WriteTx, l: &L::Delta, r: &R::Delta, out: &mut Self::Gives) {
        // on failure the tx has failed, and the graph stops after this node
        let _ = self.run(tx, l, r, out);
    }
}

// The stream methods: how a schema declares this operator.

impl<K, A, C> Keyed<K, A, C>
where
    K: Data,
    A: Data,
    C: Chain<Out = (K, A)>,
{
    /// Follow a foreign key: for each row `(k, a)`, the row of `other`
    /// that `fk(k, a)` names, if any, and `f(k, a, that row)`, still
    /// keyed by `k`. One row per left row (none where `f` gives `None`),
    /// so the result is a register and lookups chain.
    ///
    /// `fk` returns the key, or an `Option` of it for a reference that
    /// may be empty. `f` sees `None` both for an empty reference and for
    /// one naming a row `other` lacks: return `Some` regardless for SQL's
    /// LEFT JOIN, or `b?` first for an inner join.
    ///
    /// ```
    /// use bogkit::schema::{Declare, MapView, Schema, Table};
    ///
    /// #[derive(Schema)]
    /// struct Shop {
    ///     albums: Table<u32, String>,
    ///     /// order -> (album, quantity)
    ///     orders: Table<u32, (u32, i64)>,
    ///     /// order -> (title, if the album is known, and quantity)
    ///     #[view]
    ///     lines: MapView<u32, (Option<String>, i64)>,
    /// }
    ///
    /// impl Declare for Shop {
    ///     fn declare(b: &mut ShopBuilder) {
    ///         let lines = b.orders.lookup(
    ///             &b.albums,
    ///             |_, (album, _)| *album,
    ///             |_, (_, qty), title| Some((title.cloned(), *qty)),
    ///         );
    ///         b.lines.define(&lines);
    ///     }
    /// }
    ///
    /// let db = Shop::memory().build()?;
    /// db.write(|tx| {
    ///     tx.albums.upsert(7, "Blue".into())?;
    ///     tx.orders.upsert(1, (7, 2))?;
    ///     tx.orders.upsert(2, (9, 1)) // no such album, yet
    /// })?;
    /// assert_eq!(db.read(|r| r.lines.get(&2))?, Some((None, 1)));
    /// db.write(|tx| tx.albums.upsert(9, "Green".into()))?;
    /// assert_eq!(db.read(|r| r.lines.get(&2))?, Some((Some("Green".into()), 1)));
    /// # Ok::<(), bogkit::Error>(())
    /// ```
    ///
    /// It stores one small index entry per left row with a foreign key,
    /// `(fk, k)`, to find the rows a change to `other` touches; the
    /// joined rows themselves are read from both sides on demand, so a
    /// lookup, a lookup of it, or a `sum` over it stores no widened
    /// rows. A view defined from it does keep them: a view's
    /// subscriptions need its own keyspace. A side whose rows no
    /// operator keeps is arranged first, as for [`with`](Self::with).
    ///
    /// To join on the key itself, use [`with`](Self::with) or
    /// [`left_with`](Self::left_with): the same output with no index.
    pub fn lookup<FK, B, O, X, P, F>(
        &self,
        other: &impl KeyedFeed<FK, B>,
        fk: P,
        f: F,
    ) -> Keyed<K, O>
    where
        FK: Data,
        B: Data,
        O: Data,
        X: Into<Option<FK>>,
        P: Fn(&K, &A) -> X + Send + Sync + 'static,
        F: Fn(&K, &A, Option<&B>) -> Option<O> + Send + Sync + 'static,
    {
        let name = self.flow.name("lookup", Some(&other.label()));
        let (l, ls) = arranged(self, &format!("{name}.left"));
        let (r, rs) = arranged(other, &format!("{name}.right"));
        let looked = Looked::new(ls, rs, Arc::new(move |k, a| fk(k, a).into()), Arc::new(f));
        let mut b = self.flow.build.borrow_mut();
        let index: ForeignKeyIndex<FK, K> = b.id(&format!("{name}.index"));
        let node = b.graph.binary(l, r, Lookup::new(looked.clone(), index));
        drop(b);
        let changes = Changes::at(node);
        let origin = KeyedOrigin::computed(DynKeyed::new(looked), changes.clone());
        Rows::at_register(changes, origin, self.flow.build.clone(), name.into())
    }

    /// Inner join against a register on the same key: for each row
    /// `(k, a)` whose key `other` has, `f(k, a, other[k])`, still keyed by
    /// `k`. One row per key, so the result is a register: a view adopts
    /// it as one and lookups chain off it. On a [`Grouped`] this is
    /// [`Grouped::with`].
    ///
    /// It stores nothing, not even an index: a change on either side
    /// touches only its own key, and the joined row is read from both
    /// sides on demand, like a [`lookup`](Self::lookup)'s. A view defined
    /// from it keeps the rows, as for a lookup. `f` must be pure: it runs
    /// again on every read. For a LEFT JOIN, keeping rows `other` lacks,
    /// use [`left_with`](Self::left_with).
    ///
    /// ```
    /// use bogkit::schema::{Declare, MapView, Schema, Table};
    ///
    /// #[derive(Schema)]
    /// struct Shop {
    ///     albums: Table<u32, String>,
    ///     /// album -> units in stock
    ///     stock: Table<u32, i64>,
    ///     /// album -> (title, stock), for albums counted in stock
    ///     #[view]
    ///     shelf: MapView<u32, (String, i64)>,
    ///     /// album -> (title, stock if counted)
    ///     #[view]
    ///     catalog: MapView<u32, (String, Option<i64>)>,
    /// }
    ///
    /// impl Declare for Shop {
    ///     fn declare(b: &mut ShopBuilder) {
    ///         let shelf = b.albums.with(&b.stock, |_, title, n| (title.clone(), *n));
    ///         b.shelf.define(&shelf);
    ///         let catalog = b.albums.left_with(&b.stock, |_, title, n| (title.clone(), n.copied()));
    ///         b.catalog.define(&catalog);
    ///     }
    /// }
    ///
    /// let db = Shop::memory().build()?;
    /// db.write(|tx| {
    ///     tx.albums.upsert(7, "Blue".into())?;
    ///     tx.albums.upsert(8, "Green".into())?;
    ///     tx.stock.upsert(7, 3)
    /// })?;
    /// db.read(|r| -> bogkit::Result<()> {
    ///     assert_eq!(r.shelf.get(&7)?, Some(("Blue".into(), 3)));
    ///     assert_eq!(r.shelf.get(&8)?, None);
    ///     assert_eq!(r.catalog.get(&8)?, Some(("Green".into(), None)));
    ///     Ok(())
    /// })?;
    /// # Ok::<(), bogkit::Error>(())
    /// ```
    pub fn with<B, O, F>(&self, other: &impl KeyedFeed<K, B>, f: F) -> Keyed<K, O>
    where
        B: Data,
        O: Data,
        F: Fn(&K, &A, &B) -> O + Send + Sync + 'static,
    {
        self.same_key(
            "with",
            other,
            Arc::new(move |k, a, b| b.map(|b| f(k, a, b))),
        )
    }

    /// LEFT JOIN against a register on the same key: for each row
    /// `(k, a)`, `f(k, a, other[k])`, where `f` sees `None` if `other`
    /// lacks `k`. Every row has an output, under its own key. Stores
    /// nothing, as for [`with`](Self::with), and `f` must be pure the
    /// same way.
    pub fn left_with<B, O, F>(&self, other: &impl KeyedFeed<K, B>, f: F) -> Keyed<K, O>
    where
        B: Data,
        O: Data,
        F: Fn(&K, &A, Option<&B>) -> O + Send + Sync + 'static,
    {
        self.same_key(
            "left_with",
            other,
            Arc::new(move |k, a, b| Some(f(k, a, b))),
        )
    }

    fn same_key<B: Data, O: Data>(
        &self,
        kind: &str,
        other: &impl KeyedFeed<K, B>,
        f: LookupWith<K, A, B, O>,
    ) -> Keyed<K, O> {
        let name = self.flow.name(kind, Some(&other.label()));
        let (l, ls) = arranged(self, &format!("{name}.left"));
        let (r, rs) = arranged(other, &format!("{name}.right"));
        let looked = Looked::new(ls, rs, Arc::new(|k: &K, _: &A| Some(k.clone())), f);
        let node = self
            .flow
            .build
            .borrow_mut()
            .graph
            .binary(l, r, SameKey::new(looked.clone()));
        let changes = Changes::at(node);
        let origin = KeyedOrigin::computed(DynKeyed::new(looked), changes.clone());
        Rows::at_register(changes, origin, self.flow.build.clone(), name.into())
    }
}
