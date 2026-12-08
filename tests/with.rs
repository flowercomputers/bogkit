//! Same-key joins against a register, which store nothing: a `min`, a
//! `max` and a `sum` over a grouped `with`, a second `with` off one (as a
//! group view), a view on register ⋈ register, and a lookup chained off
//! one, against a naive recomputation after every transaction, inside
//! transactions, and across reopens.

use std::{collections::BTreeMap, path::PathBuf};

use bogkit::{
    Error,
    schema::{Declare, GroupView, MapView, Schema, Table},
};

#[derive(Schema)]
struct Shop {
    /// album -> price
    albums: Table<u32, i64>,
    /// order -> (album, quantity)
    orders: Table<u32, (u32, i64)>,
    /// album -> units in stock
    stock: Table<u32, i64>,
    /// album -> discount
    discount: Table<u32, i64>,

    /// album -> its cheapest order's cost
    #[view]
    cheapest: MapView<u32, i64>,
    /// album -> its dearest order's cost
    #[view]
    dearest: MapView<u32, i64>,
    /// album -> its orders' total cost
    #[view]
    revenue: MapView<u32, i64>,
    /// album -> each order's cost less the album's discount
    #[view]
    discounted: GroupView<u32, i64>,
    /// album -> (price, stock): register ⋈ register
    #[view]
    shelf: MapView<u32, (i64, i64)>,
    /// album -> (price, stock, the discount of the album numbered by
    /// the stock count, if any): a lookup off a same-key join
    #[view]
    chained: MapView<u32, (i64, i64, Option<i64>)>,
}

impl Declare for Shop {
    fn declare(b: &mut ShopBuilder) {
        let costs = b
            .orders
            .key_by(|(album, _)| *album)
            .map(|(_, qty)| *qty)
            .with(&b.albums, |_, qty, price| qty * price);
        b.cheapest.define(&costs.min());
        b.dearest.define(&costs.max());
        b.revenue.define(&costs.sum());
        b.discounted
            .define(&costs.with(&b.discount, |_, cost, off| cost - off));
        let shelf = b.albums.with(&b.stock, |_, price, n| (*price, *n));
        b.shelf.define(&shelf);
        b.chained.define(&shelf.lookup(
            &b.discount,
            |_, (_, n)| Some(*n as u32),
            |_, (price, n), off| Some((*price, *n, off.copied())),
        ));
    }
}

/// The tables, as plain maps.
#[derive(Clone, Default, Debug)]
struct Model {
    albums: BTreeMap<u32, i64>,
    orders: BTreeMap<u32, (u32, i64)>,
    stock: BTreeMap<u32, i64>,
    discount: BTreeMap<u32, i64>,
}

impl Model {
    /// album -> each order's cost, ascending.
    fn costs(&self) -> BTreeMap<u32, Vec<i64>> {
        let mut out: BTreeMap<u32, Vec<i64>> = BTreeMap::new();
        for (album, qty) in self.orders.values() {
            if let Some(price) = self.albums.get(album) {
                out.entry(*album).or_default().push(qty * price);
            }
        }
        for v in out.values_mut() {
            v.sort();
        }
        out
    }

    fn cheapest(&self) -> BTreeMap<u32, i64> {
        self.costs().into_iter().map(|(k, v)| (k, v[0])).collect()
    }

    fn dearest(&self) -> BTreeMap<u32, i64> {
        self.costs()
            .into_iter()
            .map(|(k, v)| (k, *v.last().unwrap()))
            .collect()
    }

    fn revenue(&self) -> BTreeMap<u32, i64> {
        self.costs()
            .into_iter()
            .map(|(k, v)| (k, v.iter().sum()))
            .collect()
    }

    /// album -> (value, multiplicity), ascending.
    fn discounted(&self) -> BTreeMap<u32, Vec<(i64, i64)>> {
        let mut out = BTreeMap::new();
        for (k, costs) in self.costs() {
            let Some(off) = self.discount.get(&k) else {
                continue;
            };
            let mut g: BTreeMap<i64, i64> = BTreeMap::new();
            for c in costs {
                *g.entry(c - off).or_default() += 1;
            }
            out.insert(k, g.into_iter().collect());
        }
        out
    }

    fn shelf(&self) -> BTreeMap<u32, (i64, i64)> {
        self.albums
            .iter()
            .filter_map(|(k, p)| Some((*k, (*p, *self.stock.get(k)?))))
            .collect()
    }

    fn chained(&self) -> BTreeMap<u32, (i64, i64, Option<i64>)> {
        self.shelf()
            .into_iter()
            .map(|(k, (p, n))| (k, (p, n, self.discount.get(&(n as u32)).copied())))
            .collect()
    }
}

/// xorshift, so failures replay.
struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bogkit-with-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// One random write, applied to the tx and the model alike.
fn write_one(rng: &mut Rng, tx: &ShopWrite<'_>, m: &mut Model) -> bogkit::Result<()> {
    let key = rng.below(4) as u32;
    let remove = rng.below(4) == 0;
    // small values, so outputs collide
    let v = 1 + rng.below(3) as i64;
    macro_rules! table {
        ($t:ident, $v:expr) => {
            if remove {
                m.$t.remove(&key);
                tx.$t.remove(&key)?;
            } else {
                m.$t.insert(key, $v);
                tx.$t.upsert(key, $v)?;
            }
        };
    }
    match rng.below(4) {
        0 => table!(albums, v),
        1 => {
            let key = rng.below(8) as u32;
            let o = (rng.below(5) as u32, v);
            if remove {
                m.orders.remove(&key);
                tx.orders.remove(&key)?;
            } else {
                m.orders.insert(key, o);
                tx.orders.upsert(key, o)?;
            }
        }
        2 => table!(stock, v - 1),
        _ => table!(discount, v),
    }
    Ok(())
}

macro_rules! check {
    ($r:expr, $m:expr, $at:expr) => {{
        let (r, m, at) = ($r, $m, $at);
        let cheapest: BTreeMap<_, _> = r.cheapest.iter().collect::<Result<_, _>>()?;
        assert_eq!(cheapest, m.cheapest(), "cheapest {at}");
        let dearest: BTreeMap<_, _> = r.dearest.iter().collect::<Result<_, _>>()?;
        assert_eq!(dearest, m.dearest(), "dearest {at}");
        let revenue: BTreeMap<_, _> = r.revenue.iter().collect::<Result<_, _>>()?;
        assert_eq!(revenue, m.revenue(), "revenue {at}");
        let want = m.discounted();
        for k in 0..5 {
            let got: Vec<(i64, i64)> = r.discounted.values(&k).collect::<Result<_, _>>()?;
            assert_eq!(
                got,
                want.get(&k).cloned().unwrap_or_default(),
                "discounted {k} {at}"
            );
        }
        let shelf: BTreeMap<_, _> = r.shelf.iter().collect::<Result<_, _>>()?;
        assert_eq!(shelf, m.shelf(), "shelf {at}");
        let chained: BTreeMap<_, _> = r.chained.iter().collect::<Result<_, _>>()?;
        assert_eq!(chained, m.chained(), "chained {at}");
        Ok::<(), Error>(())
    }};
}

#[test]
fn same_key_joins_match_a_naive_recomputation() {
    let dir = dir("random");
    let mut model = Model::default();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for session in 0..3 {
        let db = Shop::open(&dir).build().unwrap();
        db.read(|r| check!(r, &model, format!("reopening session {session}")))
            .unwrap();
        for step in 0..150 {
            let mut next = model.clone();
            let abort = rng.below(8) == 0;
            let res = db.write(|tx| {
                for _ in 0..1 + rng.below(6) {
                    write_one(&mut rng, tx, &mut next)?;
                }
                // a read inside the tx runs the graph; more writes follow
                if rng.below(3) == 0 {
                    check!(&*tx, &next, format!("inside {session}/{step}"))?;
                    for _ in 0..1 + rng.below(3) {
                        write_one(&mut rng, tx, &mut next)?;
                    }
                }
                if abort {
                    return Err(Error::InvalidOption("abort"));
                }
                Ok(())
            });
            if res.is_ok() {
                model = next;
            }
            db.read(|r| check!(r, &model, format!("session {session}, step {step}")))
                .unwrap();
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Shop`'s tables, with consumers of `with` that `Shop` lacks: opening
/// it over a store `Shop` wrote backfills them from the rows there.
mod grown {
    use bogkit::schema::{Declare, GroupView, MapView, Schema, Table};

    /// What an order's quantity and its album's price make: descending
    /// in the quantity, and 2 and 3 collide.
    pub fn cost(qty: i64, price: i64) -> i64 {
        (5 - qty) / 2 * price
    }

    /// What a quantity and a computed register's row make: odd
    /// quantities collide.
    pub fn bundle(qty: i64, price: i64, other: Option<i64>) -> i64 {
        (qty % 2) * price - other.unwrap_or(-1)
    }

    #[derive(Schema)]
    pub struct Grown {
        pub albums: Table<u32, i64>,
        pub orders: Table<u32, (u32, i64)>,
        pub stock: Table<u32, i64>,
        pub discount: Table<u32, i64>,

        /// `min` over `orders ⋈ albums` through `cost`
        #[view]
        pub cheapest: MapView<u32, i64>,
        /// its two greatest distinct costs
        #[view]
        pub top: GroupView<u32, i64>,
        /// its costs of albums counted in stock: `with` on the left of a
        /// semijoin
        #[view]
        pub stocked_costs: GroupView<u32, i64>,
        /// stock rows of albums with a cost: `with` on the right
        #[view]
        pub costed_stock: MapView<u32, i64>,
        /// each cost against each quantity of its album, many to many
        #[view]
        pub pairs: GroupView<u32, (i64, i64)>,
        /// each quantity against each cost
        #[view]
        pub pairs_rev: GroupView<u32, (i64, i64)>,
        /// quantities ⋈ (albums ⋈ stock), and the least of each album
        #[view]
        pub on_shelf: GroupView<u32, i64>,
        #[view]
        pub on_shelf_min: MapView<u32, i64>,
        /// quantities ⋈ (albums ⟕ discount)
        #[view]
        pub on_sale: GroupView<u32, i64>,
        #[view]
        pub on_sale_min: MapView<u32, i64>,
        /// quantities ⋈ (albums looking up the discount their price
        /// names)
        #[view]
        pub by_price: GroupView<u32, i64>,
        #[view]
        pub by_price_min: MapView<u32, i64>,
        /// stock rows whose album each of the three has, read through
        /// its total
        #[view]
        pub stock_on_shelf: MapView<u32, i64>,
        #[view]
        pub stock_on_sale: MapView<u32, i64>,
        #[view]
        pub stock_by_price: MapView<u32, i64>,
        /// albums ⟕ discount, and a lookup off it into stock by price
        #[view]
        pub catalog: MapView<u32, (i64, Option<i64>)>,
        #[view]
        pub catalog_stock: MapView<u32, (i64, Option<i64>, Option<i64>)>,
    }

    impl Declare for Grown {
        fn declare(b: &mut GrownBuilder) {
            let qtys = b.orders.key_by(|(album, _)| *album).map(|(_, q)| *q);
            let costs = qtys.with(&b.albums, |_, q, p| cost(*q, *p));
            b.cheapest.define(&costs.min());
            b.top.define(&costs.top_k(2));
            b.stocked_costs.define(&costs.matching(&b.stock));
            b.costed_stock.define(&b.stock.matching(&costs));
            b.pairs.define(&costs.join(&qtys, |_, c, q| (*c, *q)));
            b.pairs_rev.define(&qtys.join(&costs, |_, q, c| (*q, *c)));

            let shelf = b.albums.with(&b.stock, |_, p, n| (*p, *n));
            let on_shelf = qtys.with(&shelf, |_, q, (p, n)| bundle(*q, *p, Some(*n)));
            b.on_shelf.define(&on_shelf);
            b.on_shelf_min.define(&on_shelf.min());
            let catalog = b
                .albums
                .left_with(&b.discount, |_, p, off| (*p, off.copied()));
            let on_sale = qtys.with(&catalog, |_, q, (p, off)| bundle(*q, *p, *off));
            b.on_sale.define(&on_sale);
            b.on_sale_min.define(&on_sale.min());
            let by_price = b.albums.lookup(
                &b.discount,
                |_, p| *p as u32,
                |_, p, off| Some((*p, off.copied())),
            );
            let by_price = qtys.with(&by_price, |_, q, (p, off)| bundle(*q, *p, *off));
            b.by_price.define(&by_price);
            b.by_price_min.define(&by_price.min());
            b.stock_on_shelf.define(&b.stock.matching(&on_shelf));
            b.stock_on_sale.define(&b.stock.matching(&on_sale));
            b.stock_by_price.define(&b.stock.matching(&by_price));
            b.catalog.define(&catalog);
            b.catalog_stock.define(&catalog.lookup(
                &b.stock,
                |_, (p, _)| *p as u32,
                |_, (p, off), n| Some((*p, *off, n.copied())),
            ));
        }
    }
}

use grown::{Grown, bundle, cost};

/// Keys in the rebuild test: enough rows that a rebuild delivers each
/// table in several steps.
const ALBUMS: u64 = 24;
const ORDERS: u64 = 90;

/// A group as (value, multiplicity), ascending.
type Group<V> = Vec<(V, i64)>;

fn merged<V: Ord>(vals: impl IntoIterator<Item = (V, i64)>) -> Group<V> {
    let mut g: BTreeMap<V, i64> = BTreeMap::new();
    for (v, d) in vals {
        *g.entry(v).or_default() += d;
    }
    g.into_iter().filter(|(_, d)| *d != 0).collect()
}

impl Model {
    /// album -> its orders' quantities.
    fn qtys(&self) -> BTreeMap<u32, Vec<i64>> {
        let mut out: BTreeMap<u32, Vec<i64>> = BTreeMap::new();
        for (album, qty) in self.orders.values() {
            out.entry(*album).or_default().push(*qty);
        }
        out
    }

    /// `qtys` ⋈ a register through `f`, merged.
    fn grown_with<B>(
        &self,
        reg: impl Fn(u32) -> Option<B>,
        f: impl Fn(i64, &B) -> i64,
    ) -> BTreeMap<u32, Group<i64>> {
        let mut out = BTreeMap::new();
        for (album, qs) in self.qtys() {
            let Some(b) = reg(album) else { continue };
            out.insert(album, merged(qs.iter().map(|q| (f(*q, &b), 1))));
        }
        out
    }

    fn grown_costs(&self) -> BTreeMap<u32, Group<i64>> {
        self.grown_with(|a| self.albums.get(&a).copied(), |q, p| cost(q, *p))
    }

    fn catalog(&self) -> BTreeMap<u32, (i64, Option<i64>)> {
        self.albums
            .iter()
            .map(|(k, p)| (*k, (*p, self.discount.get(k).copied())))
            .collect()
    }

    fn by_price(&self) -> BTreeMap<u32, (i64, Option<i64>)> {
        self.albums
            .iter()
            .map(|(k, p)| (*k, (*p, self.discount.get(&(*p as u32)).copied())))
            .collect()
    }
}

/// One random write over the larger key space, applied to the tx and
/// the model alike.
macro_rules! write_wide {
    ($rng:expr, $tx:expr, $m:expr) => {{
        let (rng, tx, m) = (&mut *$rng, &*$tx, &mut *$m);
        let key = rng.below(ALBUMS) as u32;
        let remove = rng.below(5) == 0;
        let v = 1 + rng.below(3) as i64;
        macro_rules! table {
            ($t:ident, $v:expr) => {
                if remove {
                    m.$t.remove(&key);
                    tx.$t.remove(&key)?;
                } else {
                    m.$t.insert(key, $v);
                    tx.$t.upsert(key, $v)?;
                }
            };
        }
        // an order, and in one case in six a row of its album too: both
        // sides of a join change in the same run
        let paired = rng.below(6) == 0;
        match if paired { 1 } else { rng.below(5) } {
            0 => table!(albums, v),
            1 | 2 => {
                let album = if paired {
                    key
                } else {
                    rng.below(ALBUMS + 2) as u32
                };
                let key = rng.below(ORDERS) as u32;
                let o = (album, 1 + rng.below(3) as i64);
                if remove {
                    m.orders.remove(&key);
                    tx.orders.remove(&key)?;
                } else {
                    m.orders.insert(key, o);
                    tx.orders.upsert(key, o)?;
                }
            }
            3 => table!(stock, v - 1),
            _ => table!(discount, v),
        }
        if paired {
            match rng.below(3) {
                0 => table!(albums, v),
                1 => table!(stock, v - 1),
                _ => table!(discount, v),
            }
        }
    }};
}

macro_rules! check_grown {
    ($r:expr, $m:expr, $at:expr) => {{
        let (r, m, at) = ($r, $m, $at);
        let costs = m.grown_costs();
        let map = |f: &dyn Fn(&Group<i64>) -> Option<i64>| -> BTreeMap<u32, i64> {
            costs
                .iter()
                .filter_map(|(k, g)| Some((*k, f(g)?)))
                .collect()
        };
        let cheapest: BTreeMap<_, _> = r.cheapest.iter().collect::<Result<_, _>>()?;
        assert_eq!(cheapest, map(&|g| Some(g[0].0)), "cheapest {at}");
        let costed: BTreeMap<_, _> = r.costed_stock.iter().collect::<Result<_, _>>()?;
        let want: BTreeMap<_, _> = m
            .stock
            .iter()
            .filter(|(k, _)| costs.contains_key(k))
            .map(|(k, v)| (*k, *v))
            .collect();
        assert_eq!(costed, want, "costed stock {at}");
        let qtys = m.qtys();
        let shelf = m.grown_with(
            |a| Some((*m.albums.get(&a)?, *m.stock.get(&a)?)),
            |q, (p, n)| bundle(q, *p, Some(*n)),
        );
        let catalog = m.catalog();
        let on_sale = m.grown_with(
            |a| catalog.get(&a).copied(),
            |q, (p, off)| bundle(q, *p, *off),
        );
        let by_price = m.by_price();
        let by_price_g = m.grown_with(
            |a| by_price.get(&a).copied(),
            |q, (p, off)| bundle(q, *p, *off),
        );
        for k in 0..ALBUMS as u32 + 2 {
            let none = Vec::new();
            let g = costs.get(&k).unwrap_or(&none);
            let top: Group<i64> = r.top.values(&k).collect::<Result<_, _>>()?;
            let want: Group<i64> = merged(g.iter().rev().take(2).map(|(c, _)| (*c, 1)));
            assert_eq!(top, want, "top {k} {at}");
            let stocked: Group<i64> = r.stocked_costs.values(&k).collect::<Result<_, _>>()?;
            let want = if m.stock.contains_key(&k) {
                g.clone()
            } else {
                Vec::new()
            };
            assert_eq!(stocked, want, "stocked costs {k} {at}");
            let qs = qtys.get(&k).cloned().unwrap_or_default();
            let pairs: Group<(i64, i64)> = r.pairs.values(&k).collect::<Result<_, _>>()?;
            let want = merged(
                g.iter()
                    .flat_map(|(c, d)| qs.iter().map(move |q| ((*c, *q), *d))),
            );
            assert_eq!(pairs, want, "pairs {k} {at}");
            let pairs: Group<(i64, i64)> = r.pairs_rev.values(&k).collect::<Result<_, _>>()?;
            let want = merged(
                g.iter()
                    .flat_map(|(c, d)| qs.iter().map(move |q| ((*q, *c), *d))),
            );
            assert_eq!(pairs, want, "pairs rev {k} {at}");
            for (name, view, want) in [
                ("on shelf", &r.on_shelf, &shelf),
                ("on sale", &r.on_sale, &on_sale),
                ("by price", &r.by_price, &by_price_g),
            ] {
                let got: Group<i64> = view.values(&k).collect::<Result<_, _>>()?;
                assert_eq!(&got, want.get(&k).unwrap_or(&none), "{name} {k} {at}");
            }
        }
        for (name, view, want) in [
            ("on shelf min", &r.on_shelf_min, &shelf),
            ("on sale min", &r.on_sale_min, &on_sale),
            ("by price min", &r.by_price_min, &by_price_g),
        ] {
            let got: BTreeMap<_, _> = view.iter().collect::<Result<_, _>>()?;
            let want: BTreeMap<_, _> = want.iter().map(|(k, g)| (*k, g[0].0)).collect();
            assert_eq!(got, want, "{name} {at}");
        }
        for (name, view, want) in [
            ("stock on shelf", &r.stock_on_shelf, &shelf),
            ("stock on sale", &r.stock_on_sale, &on_sale),
            ("stock by price", &r.stock_by_price, &by_price_g),
        ] {
            let got: BTreeMap<_, _> = view.iter().collect::<Result<_, _>>()?;
            let want: BTreeMap<_, _> = m
                .stock
                .iter()
                .filter(|(k, _)| want.contains_key(k))
                .map(|(k, v)| (*k, *v))
                .collect();
            assert_eq!(got, want, "{name} {at}");
        }
        let got: BTreeMap<_, _> = r.catalog.iter().collect::<Result<_, _>>()?;
        assert_eq!(got, catalog, "catalog {at}");
        let got: BTreeMap<_, _> = r.catalog_stock.iter().collect::<Result<_, _>>()?;
        let want: BTreeMap<_, _> = catalog
            .iter()
            .map(|(k, (p, off))| (*k, (*p, *off, m.stock.get(&(*p as u32)).copied())))
            .collect();
        assert_eq!(got, want, "catalog stock {at}");
        Ok::<(), Error>(())
    }};
}

fn open_grown(dir: &std::path::Path, version: u64) -> bogkit::Result<bogkit::Db<Grown>> {
    Grown::open(dir)
        .version(version)
        // commits partway through a rebuild, too
        .options_with(|o| o.tx_memory_limit = 256 << 10)
        .build()
}

#[test]
fn consumers_added_over_existing_rows_are_backfilled() {
    let dir = dir("grown");
    let mut model = Model::default();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    {
        let db = Shop::open(&dir).build().unwrap();
        for _ in 0..40 {
            db.write(|tx| {
                for _ in 0..8 {
                    write_wide!(&mut rng, tx, &mut model);
                }
                Ok(())
            })
            .unwrap();
        }
    }
    // the graph changed: every derived keyspace is rebuilt from the
    // tables, a step of rows at a time; then reopened as it is; then
    // rebuilt again for a new version
    for (session, version) in [0, 0, 1].into_iter().enumerate() {
        let db = open_grown(&dir, version).unwrap();
        db.read(|r| check_grown!(r, &model, format!("opening session {session}")))
            .unwrap();
        for step in 0..60 {
            let mut next = model.clone();
            let abort = rng.below(8) == 0;
            let res = db.write(|tx| {
                for _ in 0..1 + rng.below(6) {
                    write_wide!(&mut rng, tx, &mut next);
                }
                if rng.below(3) == 0 {
                    check_grown!(&*tx, &next, format!("inside {session}/{step}"))?;
                    for _ in 0..1 + rng.below(3) {
                        write_wide!(&mut rng, tx, &mut next);
                    }
                }
                if abort {
                    return Err(Error::InvalidOption("abort"));
                }
                Ok(())
            });
            if res.is_ok() {
                model = next;
            }
            db.read(|r| check_grown!(r, &model, format!("session {session}, step {step}")))
                .unwrap();
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
