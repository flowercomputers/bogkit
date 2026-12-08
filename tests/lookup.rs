//! `lookup`, the foreign-key join that keeps the left key: left and inner
//! joins, a nullable reference, a chain of lookups, a sum over one, and a
//! same-key left join, against a naive recomputation after every
//! transaction, inside transactions, and across reopens.

use std::{collections::BTreeMap, path::PathBuf};

use bogkit::{
    Error,
    schema::{Codec, Declare, MapView, Schema, Table},
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Codec)]
struct Album {
    title: String,
    price: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Codec)]
struct Order {
    album: u32,
    /// A reference that may be empty.
    customer: Option<u32>,
    qty: i64,
}

/// An order's line: quantity, the album's title and the customer's
/// region where each is known.
type Line = (i64, Option<String>, Option<String>);

#[derive(Schema)]
struct Shop {
    /// customer -> region
    customers: Table<u32, String>,
    albums: Table<u32, Album>,
    orders: Table<u32, Order>,
    /// album -> units in stock
    stock: Table<u32, i64>,

    /// Every order: two left lookups, chained.
    #[view]
    lines: MapView<u32, Line>,
    /// Orders whose album exists: an inner lookup.
    #[view]
    titled: MapView<u32, String>,
    /// Region (`""` for none) -> revenue of orders with a known album.
    #[view]
    revenue: MapView<String, i64>,
    /// Every album and its stock, if counted: a same-key left join.
    #[view]
    catalog: MapView<u32, (String, Option<i64>)>,
}

impl Declare for Shop {
    fn declare(b: &mut ShopBuilder) {
        let priced = b.orders.lookup(
            &b.albums,
            |_, o| o.album,
            |_, o, a| Some((o.clone(), a.cloned())),
        );
        let lines = priced.lookup(
            &b.customers,
            |_, (o, _)| o.customer,
            |_, (o, a), region| Some((o.qty, a.as_ref().map(|a| a.title.clone()), region.cloned())),
        );
        b.lines.define(&lines);

        b.titled.define(&b.orders.lookup(
            &b.albums,
            |_, o| o.album,
            |_, _, a| Some(a?.title.clone()),
        ));

        // a sum straight off a chained lookup: no widened rows kept
        b.revenue.define(
            &priced
                .lookup(
                    &b.customers,
                    |_, (o, _)| o.customer,
                    |_, (o, a), region| {
                        let cents = o.qty * a.as_ref()?.price;
                        Some((region.cloned().unwrap_or_default(), cents))
                    },
                )
                .key_by(|(region, _)| region.clone())
                .map(|(_, cents)| *cents)
                .sum(),
        );

        // on the key itself: no index
        b.catalog.define(
            &b.albums
                .left_with(&b.stock, |_, a, n| (a.title.clone(), n.copied())),
        );
    }
}

/// The tables, as plain maps.
#[derive(Clone, Default, Debug)]
struct Model {
    customers: BTreeMap<u32, String>,
    albums: BTreeMap<u32, Album>,
    orders: BTreeMap<u32, Order>,
    stock: BTreeMap<u32, i64>,
}

impl Model {
    fn lines(&self) -> BTreeMap<u32, Line> {
        self.orders
            .iter()
            .map(|(id, o)| {
                let title = self.albums.get(&o.album).map(|a| a.title.clone());
                let region = o.customer.and_then(|c| self.customers.get(&c).cloned());
                (*id, (o.qty, title, region))
            })
            .collect()
    }

    fn titled(&self) -> BTreeMap<u32, String> {
        self.orders
            .iter()
            .filter_map(|(id, o)| Some((*id, self.albums.get(&o.album)?.title.clone())))
            .collect()
    }

    fn revenue(&self) -> BTreeMap<String, i64> {
        let mut out = BTreeMap::new();
        for o in self.orders.values() {
            let Some(a) = self.albums.get(&o.album) else {
                continue;
            };
            let region = o
                .customer
                .and_then(|c| self.customers.get(&c).cloned())
                .unwrap_or_default();
            *out.entry(region).or_default() += o.qty * a.price;
        }
        out
    }

    fn catalog(&self) -> BTreeMap<u32, (String, Option<i64>)> {
        self.albums
            .iter()
            .map(|(id, a)| (*id, (a.title.clone(), self.stock.get(id).copied())))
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
    let dir = std::env::temp_dir().join(format!("bogkit-lookup-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// One random write, applied to the tx and the model alike.
fn write_one(rng: &mut Rng, tx: &ShopWrite<'_>, m: &mut Model) -> bogkit::Result<()> {
    let regions = ["emea", "apac", "amer"];
    let key = rng.below(4) as u32;
    let remove = rng.below(4) == 0;
    match rng.below(4) {
        0 => {
            if remove {
                m.customers.remove(&key);
                tx.customers.remove(&key)?;
            } else {
                let region = regions[rng.below(3) as usize].to_string();
                m.customers.insert(key, region.clone());
                tx.customers.upsert(key, region)?;
            }
        }
        1 => {
            if remove {
                m.albums.remove(&key);
                tx.albums.remove(&key)?;
            } else {
                let a = Album {
                    title: format!("t{}", rng.below(3)),
                    price: 100 + rng.below(3) as i64,
                };
                m.albums.insert(key, a.clone());
                tx.albums.upsert(key, a)?;
            }
        }
        2 => {
            let key = rng.below(8) as u32;
            if remove {
                m.orders.remove(&key);
                tx.orders.remove(&key)?;
            } else {
                let o = Order {
                    album: rng.below(5) as u32,
                    customer: (rng.below(4) != 0).then(|| rng.below(5) as u32),
                    qty: 1 + rng.below(3) as i64,
                };
                m.orders.insert(key, o.clone());
                tx.orders.upsert(key, o)?;
            }
        }
        _ => {
            if remove {
                m.stock.remove(&key);
                tx.stock.remove(&key)?;
            } else {
                let n = rng.below(3) as i64;
                m.stock.insert(key, n);
                tx.stock.upsert(key, n)?;
            }
        }
    }
    Ok(())
}

macro_rules! check {
    ($r:expr, $m:expr, $at:expr) => {{
        let (r, m, at) = ($r, $m, $at);
        let lines: BTreeMap<_, _> = r.lines.iter().map(|r| r.unwrap()).collect();
        assert_eq!(lines, m.lines(), "lines {at}");
        let titled: BTreeMap<_, _> = r.titled.iter().map(|r| r.unwrap()).collect();
        assert_eq!(titled, m.titled(), "titled {at}");
        let revenue: BTreeMap<_, _> = r.revenue.iter().map(|r| r.unwrap()).collect();
        assert_eq!(revenue, m.revenue(), "revenue {at}");
        let catalog: BTreeMap<_, _> = r.catalog.iter().map(|r| r.unwrap()).collect();
        assert_eq!(catalog, m.catalog(), "catalog {at}");
    }};
}

#[test]
fn lookups_match_a_naive_recomputation() {
    let dir = dir("random");
    let mut model = Model::default();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for session in 0..3 {
        let db = Shop::open(&dir).build().unwrap();
        db.read(|r| check!(r, &model, &format!("reopening session {session}")));
        for step in 0..120 {
            let mut next = model.clone();
            let abort = rng.below(8) == 0;
            let res = db.write(|tx| {
                for _ in 0..1 + rng.below(6) {
                    write_one(&mut rng, tx, &mut next)?;
                }
                // a read inside the tx runs the graph; more writes follow
                if rng.below(3) == 0 {
                    check!(&*tx, &next, format!("inside {session}/{step}"));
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
            db.read(|r| check!(r, &model, &format!("session {session}, step {step}")));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A table looked up against itself, and a lookup whose right side is
/// another lookup's output.
#[derive(Schema)]
struct Staff {
    /// employee -> (name, manager)
    staff: Table<u32, (String, Option<u32>)>,
    /// employee -> their manager's name
    #[view]
    boss: MapView<u32, Option<String>>,
    /// employee -> their manager's manager's name
    #[view]
    grand: MapView<u32, Option<String>>,
}

impl Declare for Staff {
    fn declare(b: &mut StaffBuilder) {
        let boss = b.staff.lookup(
            &b.staff,
            |_, (_, m)| *m,
            |_, _, m| Some(m.map(|(name, _)| name.clone())),
        );
        b.boss.define(&boss);
        // the right side is the computed lookup above
        let grand = b.staff.lookup(
            &boss,
            |_, (_, m)| *m,
            |_, _, up| Some(up.cloned().flatten()),
        );
        b.grand.define(&grand);
    }
}

#[test]
fn a_table_looked_up_against_itself_and_against_a_lookup() -> Result<(), Error> {
    let db = Staff::memory().build()?;
    macro_rules! check {
        () => {
            db.read(|r| {
                let staff: BTreeMap<u32, (String, Option<u32>)> =
                    r.staff.iter().collect::<Result<_, _>>()?;
                let name_of =
                    |id: Option<u32>| id.and_then(|m| staff.get(&m)).map(|(n, _)| n.clone());
                let boss: BTreeMap<u32, Option<String>> =
                    r.boss.iter().collect::<Result<_, _>>()?;
                let grand: BTreeMap<u32, Option<String>> =
                    r.grand.iter().collect::<Result<_, _>>()?;
                let want_boss: BTreeMap<_, _> =
                    staff.iter().map(|(k, (_, m))| (*k, name_of(*m))).collect();
                let want_grand: BTreeMap<_, _> = staff
                    .iter()
                    .map(|(k, (_, m))| {
                        let up = m.and_then(|m| staff.get(&m)).and_then(|(_, mm)| *mm);
                        (*k, name_of(up))
                    })
                    .collect();
                assert_eq!(boss, want_boss);
                assert_eq!(grand, want_grand);
                Ok(())
            })
        };
    }
    db.write(|tx| {
        tx.staff.upsert(1, ("ann".into(), Some(1)))?; // names herself
        tx.staff.upsert(2, ("bo".into(), Some(1)))?;
        tx.staff.upsert(3, ("cy".into(), Some(2)))?;
        tx.staff.upsert(4, ("di".into(), Some(9))) // no such manager
    })?;
    check!()?;
    // a self-naming row changes its name and its manager at once, while
    // the new manager's own row changes too
    db.write(|tx| {
        tx.staff.upsert(1, ("anna".into(), Some(3)))?;
        tx.staff.upsert(3, ("cyd".into(), Some(1)))
    })?;
    check!()?;
    db.write(|tx| {
        tx.staff.upsert(9, ("ed".into(), Some(9)))?;
        tx.staff.remove(&2)?;
        Ok(())
    })?;
    check!()?;
    db.write(|tx| tx.staff.upsert(9, ("edna".into(), None)))?;
    check!()
}
