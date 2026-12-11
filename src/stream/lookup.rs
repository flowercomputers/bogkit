//! The `lookup` stream methods: how a schema declares the operator.

use super::prelude::*;
use crate::ops::lookup::{ForeignKeyIndex, LookupWith};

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
