//! The `join` stream methods: how a schema declares the operator.

use super::prelude::*;
use crate::ops::join::JoinWith;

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
