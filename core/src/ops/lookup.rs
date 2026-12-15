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
        Ok(Delta::from(self.get(tx, key, when)?.is_some()))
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
/// two registers, `Keyed::with` and `Keyed::left_with`. Its output is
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
