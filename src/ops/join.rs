//! [`Join`]: the inner join, reactive on both sides, and [`Joined`], the
//! state a same-key join against a register computes instead of storing.

use crate::{
    dataflow::state::{State, When},
    dataflow::{Bag, Binary, Delta},
    error::Result,
    store::txn::WriteTx,
};

use super::{Groups, multiply};
use crate::stream::prelude::*;

/// What a left row and its key's right value make, in a same-key join.
/// Must be pure: [`Joined`] calls it again on every read.
pub type JoinWith<K, A, B, O> = Arc<dyn Fn(&K, &A, &B) -> O + Send + Sync>;

/// The output of a same-key [`Join`] whose right side is a register, as a
/// grouped state read on demand: for key `k`, every left value `a` and
/// right value `b` of `k` give `f(k, a, b)` at the product of their
/// multiplicities. Stores nothing, so a consumer grouped by the join key
/// (a reduction, another join, a semijoin) reads it instead of arranging
/// a copy.
///
/// `f` is opaque, so two left values can map out of order or to the
/// same output: a read collects the key's outputs, sorts them, and sums
/// equal ones, dropping any that net to zero, before visiting. It costs
/// the left group's size whatever the reader takes of it.
pub struct Joined<L: State, R: State, O> {
    left: L,
    right: R,
    f: JoinWith<L::Key, L::Value, R::Value, O>,
}

impl<L: State, R: State, O> Clone for Joined<L, R, O> {
    fn clone(&self) -> Self {
        Joined {
            left: self.left.clone(),
            right: self.right.clone(),
            f: self.f.clone(),
        }
    }
}

impl<L: State, R: State, O> Joined<L, R, O> {
    pub fn new(left: L, right: R, f: JoinWith<L::Key, L::Value, R::Value, O>) -> Self {
        Joined { left, right, f }
    }
}

impl<L, R, O> Joined<L, R, O>
where
    L: State,
    R: State<Key = L::Key>,
    O: Ord + Clone + Send + 'static,
{
    /// `key`'s outputs at `when`, ascending, each once at its nonzero
    /// multiplicity.
    fn collect(&self, tx: &mut WriteTx, key: &L::Key, when: When) -> Result<Vec<(O, Delta)>> {
        // a register: one value, or none
        let mut rights: Vec<(R::Value, Delta)> = Vec::new();
        self.right.group(tx, key, when, &mut |b, db| {
            rights.push((b.clone(), db));
            true
        })?;
        let mut out = Vec::new();
        if rights.is_empty() {
            return Ok(out);
        }
        let f = &self.f;
        self.left.group(tx, key, when, &mut |a, da| {
            for (b, db) in &rights {
                out.push((f(key, a, b), multiply(da, *db)));
            }
            true
        })?;
        out.sort_by(|x, y| x.0.cmp(&y.0));
        out.dedup_by(|later, kept| {
            let same = later.0 == kept.0;
            if same {
                kept.1 = kept
                    .1
                    .checked_add(later.1)
                    .expect("multiplicity overflowed");
            }
            same
        });
        out.retain(|(_, d)| *d != 0);
        Ok(out)
    }
}

impl<L, R, O> State for Joined<L, R, O>
where
    L: State,
    R: State<Key = L::Key>,
    O: Ord + Clone + Send + 'static,
{
    type Key = L::Key;
    type Value = O;
    type Delta = Bag<(L::Key, O)>;

    fn rows(delta: &Self::Delta, f: &mut dyn FnMut(&L::Key, &O, Delta)) {
        for ((k, o), d) in delta.diffs() {
            f(k, o, d);
        }
    }

    fn group(
        &self,
        tx: &mut WriteTx,
        key: &L::Key,
        when: When,
        f: &mut dyn FnMut(&O, Delta) -> bool,
    ) -> Result<()> {
        for (o, d) in &self.collect(tx, key, when)? {
            if !f(o, *d) {
                break;
            }
        }
        Ok(())
    }

    fn group_rev(
        &self,
        tx: &mut WriteTx,
        key: &L::Key,
        when: When,
        f: &mut dyn FnMut(&O, Delta) -> bool,
    ) -> Result<()> {
        for (o, d) in self.collect(tx, key, when)?.iter().rev() {
            if !f(o, *d) {
                break;
            }
        }
        Ok(())
    }

    /// The product of the sides' totals: merging equal outputs keeps
    /// their sum, so no group is read unless the right side has the key.
    fn total(&self, tx: &mut WriteTx, key: &L::Key, when: When) -> Result<Delta> {
        let right = self.right.total(tx, key, when)?;
        if right == 0 {
            return Ok(0);
        }
        Ok(multiply(self.left.total(tx, key, when)?, right))
    }
}

/// Pairs each left row `(k, a)` with every right row `(k, b)` and emits
/// `logic(&k, &a, &b)` at the product of their multiplicities: SQL's
/// INNER JOIN. Retracting a row on either side retracts its pairs.
///
/// It keeps nothing: it reads its parents' states, which must be grouped
/// by the join key: tables and other registers keyed by it, or
/// [`Arrange`] nodes. A run emits
/// `ΔA ⋈ B_old + A_new ⋈ ΔB`, so rows arriving on both sides at once
/// pair exactly once. A dirty key costs reading its group on the other
/// side: one lookup for a register.
pub struct Join<L: State, R: State, F> {
    left: L,
    right: R,
    logic: F,
    /// Each side's delta grouped by key: scratch, reused across runs.
    left_rows: Groups<L::Key, L::Value>,
    right_rows: Groups<R::Key, R::Value>,
}

impl<L: State, R: State, F> Join<L, R, F> {
    /// Build with [`OpDag::binary_with`](crate::dataflow::graph::OpDag::binary_with),
    /// which hands over the parents' states.
    pub fn new(left: L, right: R, logic: F) -> Self {
        Join {
            left,
            right,
            logic,
            left_rows: Groups::default(),
            right_rows: Groups::default(),
        }
    }
}

impl<L, R, O, F> Join<L, R, F>
where
    L: State,
    R: State<Key = L::Key>,
    O: Ord + Send + 'static,
    F: FnMut(&L::Key, &L::Value, &R::Value) -> O + Send,
{
    fn run(
        &mut self,
        tx: &mut WriteTx,
        l: &L::Delta,
        r: &R::Delta,
        out: &mut Bag<O>,
    ) -> Result<()> {
        // ΔA ⋈ B_old: every dirty left key's rows against the right group
        self.left_rows.fill::<L>(l);
        let mut rows = self.left_rows.iter().peekable();
        let logic = &mut self.logic;
        self.right
            .groups(tx, self.left_rows.keys(), When::Old, &mut |k, b, db| {
                while rows.next_if(|(lk, _)| *lk < k).is_some() {}
                if let Some((_, group)) = rows.peek() {
                    for (a, da) in *group {
                        out.push(logic(k, a, b), multiply(*da, db));
                    }
                }
            })?;
        // A_new ⋈ ΔB
        self.right_rows.fill::<R>(r);
        let mut rows = self.right_rows.iter().peekable();
        self.left
            .groups(tx, self.right_rows.keys(), When::New, &mut |k, a, da| {
                while rows.next_if(|(rk, _)| *rk < k).is_some() {}
                if let Some((_, group)) = rows.peek() {
                    for (b, db) in *group {
                        out.push(logic(k, a, b), multiply(da, *db));
                    }
                }
            })?;
        Ok(())
    }
}

impl<L, R, O, F> Binary for Join<L, R, F>
where
    L: State,
    R: State<Key = L::Key>,
    O: Ord + Send + 'static,
    F: FnMut(&L::Key, &L::Value, &R::Value) -> O + Send,
{
    type Left = L::Delta;
    type Right = R::Delta;
    type Gives = Bag<O>;
    type State = ();

    fn state(&self) {}

    fn scratch(&mut self, release: bool) -> usize {
        self.left_rows.scratch(release) + self.right_rows.scratch(release)
    }

    fn eval(&mut self, tx: &mut WriteTx, l: &L::Delta, r: &R::Delta, out: &mut Bag<O>) {
        // on failure the tx has failed, and the graph stops after this node
        let _ = self.run(tx, l, r, out);
    }
}

// The stream methods: how a schema declares this operator.

impl<K, V, C> Grouped<K, V, C>
where
    K: Data,
    V: Data,
    C: Chain<Out = (K, V)>,
{
    /// Inner join against a grouped stream on the same key: every row
    /// pairs with every right row of its key, at the product of their
    /// multiplicities. Reads both sides' state; see the module docs.
    pub fn join<B: Data, O: Data, F>(
        &self,
        other: &impl GroupedFeed<K, B>,
        mut f: F,
    ) -> Grouped<K, O>
    where
        F: FnMut(&K, &V, &B) -> O + Send + 'static,
    {
        let name = self.flow.name("join", Some(&other.label()));
        let (l, ls) = arranged(self, &format!("{name}.left"));
        let (r, rs) = arranged(other, &format!("{name}.right"));
        let logic = move |k: &K, a: &V, b: &B| (k.clone(), f(k, a, b));
        let node = self
            .flow
            .build
            .borrow_mut()
            .graph
            .binary(l, r, Join::new(ls, rs, logic));
        Rows::rooted(Root::at(node), self.flow.build.clone(), name.into(), None)
    }
    /// Inner join against a register on the same key: each row pairs
    /// with the key's one right value, if it has one, giving
    /// `f(k, row, value)`. On a [`Keyed`] this is
    /// [`Keyed::with`], which keeps one row per key.
    ///
    /// It stores nothing. Its output is [`Joined`], read from both sides
    /// on demand, so a consumer on the same key (`min`, `max`, `sum`,
    /// `aggregate`, a second `with` or `join`, `matching`) reads it in
    /// place instead of arranging a copy. A read of one key maps the
    /// key's whole left group and sorts it. A consumer on another key
    /// (after `key_by`) or a view keeps its own copy, as for any other
    /// stream. A side whose rows no operator keeps is arranged first.
    ///
    /// `f` must be pure: it runs again on every read of the output, and
    /// two calls with the same arguments must agree.
    ///
    /// ```
    /// use bogkit::schema::{Declare, MapView, Schema, Table};
    ///
    /// #[derive(Schema)]
    /// struct Shop {
    ///     /// album -> price
    ///     albums: Table<u32, i64>,
    ///     /// order -> (album, quantity)
    ///     orders: Table<u32, (u32, i64)>,
    ///     /// album -> its cheapest order's cost
    ///     #[view]
    ///     cheapest: MapView<u32, i64>,
    /// }
    ///
    /// impl Declare for Shop {
    ///     fn declare(b: &mut ShopBuilder) {
    ///         let costs = b
    ///             .orders
    ///             .key_by(|(album, _)| *album)
    ///             .map(|(_, qty)| *qty)
    ///             .with(&b.albums, |_, qty, price| qty * price);
    ///         // reads the join's output in place: nothing arranged twice
    ///         b.cheapest.define(&costs.min());
    ///     }
    /// }
    ///
    /// let db = Shop::memory().build()?;
    /// db.write(|tx| {
    ///     tx.albums.upsert(7, 10)?;
    ///     tx.orders.upsert(1, (7, 3))?;
    ///     tx.orders.upsert(2, (7, 2))
    /// })?;
    /// assert_eq!(db.read(|r| r.cheapest.get(&7))?, Some(20));
    /// db.write(|tx| tx.albums.upsert(7, 5))?;
    /// assert_eq!(db.read(|r| r.cheapest.get(&7))?, Some(10));
    /// # Ok::<(), bogkit::Error>(())
    /// ```
    pub fn with<B: Data, O: Data, F>(&self, other: &impl KeyedFeed<K, B>, f: F) -> Grouped<K, O>
    where
        F: Fn(&K, &V, &B) -> O + Send + Sync + 'static,
    {
        let name = self.flow.name("with", Some(&other.label()));
        let (l, ls) = arranged(self, &format!("{name}.left"));
        let (r, rs) = arranged(other, &format!("{name}.right"));
        let f: JoinWith<K, V, B, O> = Arc::new(f);
        let joined = Joined::new(ls.clone(), rs.clone(), f.clone());
        let logic = move |k: &K, a: &V, b: &B| (k.clone(), f(k, a, b));
        let node = self
            .flow
            .build
            .borrow_mut()
            .graph
            .binary(l, r, Join::new(ls, rs, logic));
        let origin = KeyedOrigin::computed_grouped(DynState::new(joined));
        Rows::rooted(
            Root::at(node),
            self.flow.build.clone(),
            name.into(),
            Some(origin),
        )
    }
}
