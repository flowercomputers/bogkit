//! Model tests: every operator's accumulated output must equal its
//! definition recomputed from scratch, after every transaction, while
//! its state moves through layers, checkpoints, compaction, reopens and
//! rebuilds.

use std::{
    collections::BTreeMap,
    fmt::Debug,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use super::{aggregate as reduce, linear::*, *};
use crate::{
    database::Db,
    dataflow::graph::{NodeRef, OpDag},
    dataflow::state::Stored,
    dataflow::{FusedLinears, Then},
    error::Error,
    ops::Map,
    store::merge::Mergeless,
    store::{DurabilityPolicy, StoreBuilder},
};
use crate::{
    dataflow::state::{Arranged, Arrangement, KeyedState, State, When},
    dataflow::{Bag, Delta, Nary, Register},
    store::merge::Merge,
    store::merge::Tally,
    store::txn::{KeyspaceId, WriteTx},
};

type Rows<T> = BTreeMap<T, Delta>;

/// Accumulates what reaches it; a run's rows count once its tx commits.
struct Sink<T> {
    shared: Arc<Mutex<(Rows<T>, Rows<T>)>>,
}

impl<T> Clone for Sink<T> {
    fn clone(&self) -> Self {
        Sink {
            shared: self.shared.clone(),
        }
    }
}

fn add<T: Ord + Clone>(rows: &mut Rows<T>, t: &T, d: Delta) {
    let e = rows.entry(t.clone()).or_default();
    *e += d;
    if *e == 0 {
        rows.remove(t);
    }
}

impl<T: Ord + Clone> Sink<T> {
    fn new() -> Self {
        Sink {
            shared: Arc::new(Mutex::new((Rows::new(), Rows::new()))),
        }
    }
    fn commit(&self) {
        let mut s = self.shared.lock().unwrap();
        let pending = std::mem::take(&mut s.1);
        for (t, d) in pending {
            add(&mut s.0, &t, d);
        }
    }
    fn abort(&self) {
        self.shared.lock().unwrap().1.clear();
    }
    fn reset(&self) {
        *self.shared.lock().unwrap() = (Rows::new(), Rows::new());
    }
    fn rows(&self) -> Rows<T> {
        self.shared.lock().unwrap().0.clone()
    }
}

impl<T: Ord + Clone + Send + 'static> Nary for Sink<T> {
    type Takes = Bag<T>;
    type Gives = Bag<()>;
    type State = ();
    fn state(&self) {}
    fn eval(&mut self, _: &mut WriteTx, batches: &[&Bag<T>], _: &mut Bag<()>) {
        let mut s = self.shared.lock().unwrap();
        for b in batches {
            for (t, d) in b.diffs() {
                add(&mut s.1, t, d);
            }
        }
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

fn tmpdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bogkit-ops-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn builder(dir: &Path) -> StoreBuilder {
    StoreBuilder::new(DurabilityPolicy::RELAXED)
        .dir(dir)
        .memtable_limit(1500)
        .options_with(|o| {
            o.max_tables = 3;
            o.compaction_width = 2;
        })
}

// ---------------------------------------------------------------------------
// Rows with multiplicities, given to unstored sources
// ---------------------------------------------------------------------------

type Src = NodeRef<Bag<(u8, u8)>>;

/// Drive random changes to two collections of `(key, value)` rows through
/// the graph `build` makes, checking the sink against `expected` of the
/// collections after every tx. Reopens twice on the way.
fn drive<O: Ord + Clone + Debug + Send + 'static>(
    name: &str,
    build: impl Fn(&mut OpDag, Src, Src) -> NodeRef<Bag<O>>,
    expected: impl Fn(&Rows<(u8, u8)>, &Rows<(u8, u8)>) -> Rows<O>,
) {
    let dir = tmpdir(name);
    let sink = Sink::<O>::new();
    let (mut left, mut right) = (Rows::new(), Rows::new());
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ name.len() as u64);
    for session in 0..3 {
        let mut g = OpDag::new();
        let (l, r) = (g.source(), g.source());
        let out = build(&mut g, l, r);
        g.nary(&[out], sink.clone());
        let db = Db::open(builder(&dir), g).unwrap();

        for step in 0..60 {
            let (mut nl, mut nr) = (left.clone(), right.clone());
            let abort = rng.below(8) == 0;
            let res = db.write(|tx| {
                for _ in 0..1 + rng.below(2) {
                    let (mut bl, mut br) = (Bag::new(), Bag::new());
                    for _ in 0..1 + rng.below(4) {
                        let row = (rng.below(5) as u8, rng.below(4) as u8);
                        let (model, bag) = if rng.below(2) == 0 {
                            (&mut nl, &mut bl)
                        } else {
                            (&mut nr, &mut br)
                        };
                        // rows never go negative
                        let d = if model.contains_key(&row) && rng.below(2) == 0 {
                            -1
                        } else {
                            1 + rng.below(2) as Delta
                        };
                        add(model, &row, d);
                        bag.push(row, d);
                    }
                    tx.give(l, &mut bl);
                    tx.give(r, &mut br);
                    tx.run()?;
                }
                if abort {
                    return Err(Error::InvalidOption("abort"));
                }
                Ok(())
            });
            match res {
                Ok(()) => {
                    sink.commit();
                    (left, right) = (nl, nr);
                }
                Err(_) => sink.abort(),
            }
            assert_eq!(
                sink.rows(),
                expected(&left, &right),
                "{name}: session {session}, step {step}\nleft {left:?}\nright {right:?}"
            );
        }
        // later sessions read whatever state there is from tables
        db.store().checkpoint().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

const AL: Arrangement<u8, u8> = KeyspaceId::new(10);
const AR: Arrangement<u8, u8> = KeyspaceId::new(11);
const TL: KeyspaceId<u8, Tally> = KeyspaceId::new(16);
const TR: KeyspaceId<u8, Tally> = KeyspaceId::new(17);

fn arrange(
    g: &mut OpDag,
    l: Src,
    r: Src,
) -> (
    NodeRef<Bag<(u8, u8)>, Arranged<u8, u8>>,
    NodeRef<Bag<(u8, u8)>, Arranged<u8, u8>>,
) {
    (
        g.nary(&[l], Arrange::new(AL, TL)),
        g.nary(&[r], Arrange::new(AR, TR)),
    )
}

fn groups(rows: &Rows<(u8, u8)>) -> BTreeMap<u8, Vec<(u8, Delta)>> {
    let mut g: BTreeMap<u8, Vec<(u8, Delta)>> = BTreeMap::new();
    for (&(k, v), &d) in rows {
        g.entry(k).or_default().push((v, d));
    }
    g
}

#[test]
fn join_pairs_rows_from_both_sides() {
    drive(
        "join",
        |g, l, r| {
            let (l, r) = arrange(g, l, r);
            g.binary_with(l, r, |l, r| {
                Join::new(l, r, |k: &u8, a: &u8, b: &u8| (*k, *a, *b))
            })
        },
        |l, r| {
            let mut out = Rows::new();
            for (&(k, a), &da) in l {
                for (&(k2, b), &db) in r {
                    if k == k2 {
                        add(&mut out, &(k, a, b), da * db);
                    }
                }
            }
            out
        },
    );
}

fn semijoin_expected(l: &Rows<(u8, u8)>, r: &Rows<(u8, u8)>, anti: bool) -> Rows<(u8, u8)> {
    let has = |k: u8| r.keys().any(|&(k2, _)| k2 == k);
    l.iter()
        .filter(|((k, _), _)| has(*k) != anti)
        .map(|(row, d)| (*row, *d))
        .collect()
}

#[test]
fn matching_passes_rows_whose_key_the_other_side_has() {
    drive(
        "matching",
        |g, l, r| {
            let (l, r) = arrange(g, l, r);
            g.binary_with(l, r, Semijoin::matching)
        },
        |l, r| semijoin_expected(l, r, false),
    );
}

#[test]
fn without_passes_rows_whose_key_the_other_side_lacks() {
    drive(
        "without",
        |g, l, r| {
            let (l, r) = arrange(g, l, r);
            g.binary_with(l, r, Semijoin::without)
        },
        |l, r| semijoin_expected(l, r, true),
    );
}

#[test]
fn minus_negates_the_right() {
    drive(
        "minus",
        |g, l, r| g.binary(l, r, Minus::default()),
        |l, r| {
            let mut out = l.clone();
            for (row, d) in r {
                add(&mut out, row, -d);
            }
            out
        },
    );
}

/// A reduction over the arranged left rows, checked against `f` of each
/// key's group, ascending by value.
fn drive_reduce<O, F>(
    name: &str,
    build: impl Fn(&mut OpDag, NodeRef<Bag<(u8, u8)>, Arranged<u8, u8>>) -> NodeRef<Bag<(u8, O)>>,
    f: F,
) where
    O: Ord + Clone + Debug + Send + 'static,
    F: Fn(&[(u8, Delta)]) -> Vec<O>,
{
    drive(
        name,
        |g, l, _| {
            let l = g.nary(&[l], Arrange::new(AL, TL));
            build(g, l)
        },
        |l, _| {
            let mut out = Rows::new();
            for (k, vals) in groups(l) {
                for o in f(&vals) {
                    add(&mut out, &(k, o), 1);
                }
            }
            out
        },
    );
}

const ONE: KeyspaceId<u8, Mergeless<u8>> = KeyspaceId::new(13);
const MANY: Arrangement<u8, u8> = KeyspaceId::new(14);

fn flat<K, M>(
    g: &mut OpDag,
    n: NodeRef<Register<K, M>, impl Clone + 'static>,
) -> NodeRef<Bag<(K, M::Value)>>
where
    K: Ord + Clone + Send + 'static,
    M: Merge + Send,
    M::Value: Ord + Send + 'static,
    M::Diff: Send,
{
    g.unary(n, Flatten::default())
}

#[test]
fn min_resurfaces_the_runner_up() {
    drive_reduce(
        "min",
        |g, l| {
            let m = g.nary_with(&[l], |s| reduce::min(s[0].clone(), ONE));
            flat(g, m)
        },
        |vals| vec![vals[0].0],
    );
}

#[test]
fn max_resurfaces_the_runner_up() {
    drive_reduce(
        "max",
        |g, l| {
            let m = g.nary_with(&[l], |s| reduce::max(s[0].clone(), ONE));
            flat(g, m)
        },
        |vals| vec![vals.last().unwrap().0],
    );
}

#[test]
fn top_k_keeps_the_greatest_distinct_values() {
    drive_reduce(
        "top-k",
        |g, l| {
            g.nary_with(&[l], |s| reduce::top_k(s[0].clone(), MANY, 2))
                .rows()
        },
        |vals| vals.iter().rev().take(2).map(|(v, _)| *v).collect(),
    );
}

#[test]
fn aggregate_recomputes_each_group() {
    const SUMS: KeyspaceId<u8, Mergeless<i64>> = KeyspaceId::new(15);
    drive_reduce(
        "aggregate",
        |g, l| {
            let a = g.nary_with(&[l], |s| {
                reduce::aggregate(s[0].clone(), SUMS, |_: &u8, vals: &[(u8, Delta)]| {
                    vals.iter().map(|(v, d)| i64::from(*v) * d).sum::<i64>()
                })
            });
            flat(g, a)
        },
        |vals| vec![vals.iter().map(|(v, d)| i64::from(*v) * d).sum::<i64>()],
    );
}

#[test]
fn linear_operators_fuse_and_reshape_rows() {
    drive(
        "linear",
        |g, l, _| {
            let x = Then(
                FilterKV(|k: &u8, _: &u8| *k != 3),
                Then(
                    ExplodeVal(|v: &u8| [(*v, 1), (v + 10, 2)]),
                    Then(Reindex(|_: &u8, v: &u8| *v % 2), Keys),
                ),
            );
            g.nary(&[l], FusedLinears::new(x))
        },
        |l, _| {
            let mut out = Rows::new();
            for (&(k, v), &d) in l {
                if k != 3 {
                    add(&mut out, &(v % 2, k), d);
                    add(&mut out, &((v + 10) % 2, k), 2 * d);
                }
            }
            out
        },
    );
}

// ---------------------------------------------------------------------------
// Tables, read as state
// ---------------------------------------------------------------------------

const L: KeyspaceId<u8, Mergeless<u8>> = KeyspaceId::new(1);
const R: KeyspaceId<u8, Mergeless<u8>> = KeyspaceId::new(2);
const BY_VALUE: Arrangement<u8, u8> = KeyspaceId::new(20);
const BY_VALUE_TOTALS: KeyspaceId<u8, Tally> = KeyspaceId::new(23);
const MAX_KEY: KeyspaceId<u8, Mergeless<u8>> = KeyspaceId::new(21);
const TOP: Arrangement<u8, u8> = KeyspaceId::new(22);

type Table = BTreeMap<u8, u8>;

/// Sinks for every operator in [`table_graph`], and what each should
/// hold for tables `l` and `r`.
#[derive(Clone)]
struct Sinks {
    join: Sink<(u8, u8, u8)>,
    matching: Sink<(u8, u8)>,
    view_join: Sink<(u8, u8, u8)>,
    max_key: Sink<(u8, u8)>,
    top: Sink<(u8, u8)>,
    by_value_join: Sink<(u8, u8, u8)>,
    lookup: Sink<(u8, Looked1)>,
    chained: Sink<(u8, Looked2)>,
    with_min: Sink<(u8, u8)>,
    with_max: Sink<(u8, u8)>,
    with_groups: Sink<(u8, Vec<(u8, Delta)>)>,
    with_join: Sink<(u8, u8, u8)>,
    same: Sink<(u8, (u8, u8))>,
    same_left: Sink<(u8, (u8, Option<u8>))>,
    same_chained: Sink<(u8, (u8, u8, Option<u8>))>,
    /// Consumers [`table_graph`] adds from version 1 on.
    extra: Extra,
}

/// Consumers of the computed `with` that [`table_graph`] adds from
/// version 1 on, so the first open of that version backfills them from
/// rows already written.
#[derive(Clone)]
struct Extra {
    /// `with` as the left of a semijoin against `l`
    matching_left: Sink<(u8, u8)>,
    /// `l` against `with`, which it reads through `Joined::total`
    matching_right: Sink<(u8, u8)>,
    /// `with` ⋈ `by_value`, many to many
    join_left: Sink<(u8, u8, u8)>,
    /// `by_value` ⋈ `with`, many to many
    join_right: Sink<(u8, u8, u8)>,
    /// the two least outputs of each key, at their merged multiplicities
    /// times their rank
    first: Sink<(u8, u8)>,
    /// the two greatest
    last: Sink<(u8, u8)>,
    /// `by_value` ⋈ each computed register: `SameKey` `with`, `SameKey`
    /// `left_with`, and the lookup
    regs: [RegSinks; 3],
}

/// What reaches each consumer of `by_value.with(register)`.
#[derive(Clone)]
struct RegSinks {
    /// the join's own rows
    rows: Sink<(u8, u8)>,
    groups: Sink<(u8, Vec<(u8, Delta)>)>,
    min: Sink<(u8, u8)>,
    /// `l` rows whose key the join has
    matching: Sink<(u8, u8)>,
}

impl RegSinks {
    fn new() -> Self {
        RegSinks {
            rows: Sink::new(),
            groups: Sink::new(),
            min: Sink::new(),
            matching: Sink::new(),
        }
    }
    fn each(&self, f: impl Fn(&dyn SinkOps)) {
        f(&self.rows);
        f(&self.groups);
        f(&self.min);
        f(&self.matching);
    }
}

/// A sink's lifecycle, without its row type.
trait SinkOps {
    fn commit(&self);
    fn abort(&self);
    fn reset(&self);
}

impl<T: Ord + Clone> SinkOps for Sink<T> {
    fn commit(&self) {
        Sink::commit(self);
    }
    fn abort(&self) {
        Sink::abort(self);
    }
    fn reset(&self) {
        Sink::reset(self);
    }
}

impl Extra {
    fn new() -> Self {
        Extra {
            matching_left: Sink::new(),
            matching_right: Sink::new(),
            join_left: Sink::new(),
            join_right: Sink::new(),
            first: Sink::new(),
            last: Sink::new(),
            regs: [RegSinks::new(), RegSinks::new(), RegSinks::new()],
        }
    }
    fn each(&self, f: impl Fn(&dyn SinkOps)) {
        f(&self.matching_left);
        f(&self.matching_right);
        f(&self.join_left);
        f(&self.join_right);
        f(&self.first);
        f(&self.last);
        for r in &self.regs {
            r.each(&f);
        }
    }

    fn check(&self, l: &Table, r: &Table, at: &str) {
        let mut by_value: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
        for (k, v) in l {
            by_value.entry(*v).or_default().push(*k);
        }
        // by_value ⋈ r through `with_f`, per value, merged
        let mut groups: Vec<(u8, Vec<(u8, Delta)>)> = Vec::new();
        for (v, ks) in &by_value {
            let Some(b) = r.get(v) else { continue };
            let mut g: BTreeMap<u8, Delta> = BTreeMap::new();
            for k in ks {
                *g.entry(with_f(k, b)).or_default() += 1;
            }
            groups.push((*v, g.into_iter().collect()));
        }
        let by_value = &by_value;
        let mut matching_left = Rows::new();
        for (v, g) in &groups {
            if l.contains_key(v) {
                for (o, d) in g {
                    add(&mut matching_left, &(*v, *o), *d);
                }
            }
        }
        assert_eq!(
            self.matching_left.rows(),
            matching_left,
            "with matching l {at}"
        );
        let has: BTreeMap<u8, ()> = groups.iter().map(|(v, _)| (*v, ())).collect();
        let matching_right = ones(
            l.iter()
                .filter(|(k, _)| has.contains_key(k))
                .map(|(k, a)| (*k, *a))
                .collect(),
        );
        assert_eq!(
            self.matching_right.rows(),
            matching_right,
            "l matching with {at}"
        );
        let (mut join_left, mut join_right) = (Rows::new(), Rows::new());
        for (v, g) in &groups {
            for (o, d) in g {
                for k in &by_value[v] {
                    add(&mut join_left, &(*v, *o, *k), *d);
                    add(&mut join_right, &(*v, *k, *o), *d);
                }
            }
        }
        assert_eq!(self.join_left.rows(), join_left, "with ⋈ by_value {at}");
        assert_eq!(self.join_right.rows(), join_right, "by_value ⋈ with {at}");
        let mut first = Rows::new();
        let mut last = Rows::new();
        for (v, g) in &groups {
            for (i, (o, d)) in g.iter().take(2).enumerate() {
                add(&mut first, &(*v, *o), d * (i as Delta + 1));
            }
            for (o, _) in g.iter().rev().take(2) {
                add(&mut last, &(*v, *o), 1);
            }
        }
        assert_eq!(self.first.rows(), first, "first 2 of with {at}");
        assert_eq!(self.last.rows(), last, "last 2 of with {at}");

        // each register, as a function of the value it is read at
        let regs: [Box<dyn Fn(u8) -> Option<u8>>; 3] = [
            Box::new(|v| Some(reg_same(&(*l.get(&v)?, *r.get(&v)?)))),
            Box::new(|v| Some(reg_left(&(*l.get(&v)?, r.get(&v).copied())))),
            Box::new(|v| {
                let a = *l.get(&v)?;
                Some(reg_left(&(a, r.get(&a).copied())))
            }),
        ];
        for (i, (reg, sinks)) in regs.iter().zip(&self.regs).enumerate() {
            let mut rows = Rows::new();
            let mut grouped = Vec::new();
            for (v, ks) in by_value {
                let Some(b) = reg(*v) else { continue };
                let mut g: BTreeMap<u8, Delta> = BTreeMap::new();
                for k in ks {
                    *g.entry(with_f(k, &b)).or_default() += 1;
                }
                for (o, d) in &g {
                    add(&mut rows, &(*v, *o), *d);
                }
                grouped.push((*v, g.into_iter().collect::<Vec<_>>()));
            }
            assert_eq!(sinks.rows.rows(), rows, "with register {i} {at}");
            assert_eq!(
                sinks.groups.rows(),
                ones(grouped.clone()),
                "with register {i} groups {at}"
            );
            assert_eq!(
                sinks.min.rows(),
                ones(grouped.iter().map(|(v, g)| (*v, g[0].0)).collect()),
                "with register {i} min {at}"
            );
            let has: BTreeMap<u8, ()> = grouped.iter().map(|(v, _)| (*v, ())).collect();
            assert_eq!(
                sinks.matching.rows(),
                ones(
                    l.iter()
                        .filter(|(k, _)| has.contains_key(k))
                        .map(|(k, a)| (*k, *a))
                        .collect()
                ),
                "l matching with register {i} {at}"
            );
        }
    }
}

/// What `by_value.with(register)` passes to [`with_f`] for a register
/// value: few outputs, so they collide.
fn reg_same(&(a, b): &(u8, u8)) -> u8 {
    (a + b) % 4
}

fn reg_left(&(a, b): &(u8, Option<u8>)) -> u8 {
    (a + b.unwrap_or(3)) % 4
}

impl Sinks {
    fn new() -> Self {
        Sinks {
            join: Sink::new(),
            matching: Sink::new(),
            view_join: Sink::new(),
            max_key: Sink::new(),
            top: Sink::new(),
            by_value_join: Sink::new(),
            lookup: Sink::new(),
            chained: Sink::new(),
            with_min: Sink::new(),
            with_max: Sink::new(),
            with_groups: Sink::new(),
            with_join: Sink::new(),
            same: Sink::new(),
            same_left: Sink::new(),
            same_chained: Sink::new(),
            extra: Extra::new(),
        }
    }
    fn commit(&self) {
        self.extra.each(|s| s.commit());
        self.join.commit();
        self.matching.commit();
        self.view_join.commit();
        self.max_key.commit();
        self.top.commit();
        self.by_value_join.commit();
        self.lookup.commit();
        self.chained.commit();
        self.with_min.commit();
        self.with_max.commit();
        self.with_groups.commit();
        self.with_join.commit();
        self.same.commit();
        self.same_left.commit();
        self.same_chained.commit();
    }
    fn abort(&self) {
        self.extra.each(|s| s.abort());
        self.join.abort();
        self.matching.abort();
        self.view_join.abort();
        self.max_key.abort();
        self.top.abort();
        self.by_value_join.abort();
        self.lookup.abort();
        self.chained.abort();
        self.with_min.abort();
        self.with_max.abort();
        self.with_groups.abort();
        self.with_join.abort();
        self.same.abort();
        self.same_left.abort();
        self.same_chained.abort();
    }
    fn reset(&self) {
        self.extra.each(|s| s.reset());
        self.join.reset();
        self.matching.reset();
        self.view_join.reset();
        self.max_key.reset();
        self.top.reset();
        self.by_value_join.reset();
        self.lookup.reset();
        self.chained.reset();
        self.with_min.reset();
        self.with_max.reset();
        self.with_groups.reset();
        self.with_join.reset();
        self.same.reset();
        self.same_left.reset();
        self.same_chained.reset();
    }
    /// `extra`: whether the graph has [`Extra`]'s consumers.
    fn check(&self, l: &Table, r: &Table, extra: bool, at: &str) {
        if extra {
            self.extra.check(l, r, at);
        }
        let join = ones(
            l.iter()
                .filter_map(|(k, a)| Some((*k, *a, *r.get(k)?)))
                .collect(),
        );
        assert_eq!(self.join.rows(), join, "join {at}");
        let matching = ones(
            l.iter()
                .filter(|(k, _)| r.contains_key(k))
                .map(|(k, a)| (*k, *a))
                .collect(),
        );
        assert_eq!(self.matching.rows(), matching, "matching {at}");
        let view = ones(
            l.iter()
                .filter_map(|(k, a)| Some((*k, *a, *r.get(k)? % 3)))
                .collect(),
        );
        assert_eq!(self.view_join.rows(), view, "view join {at}");
        let mut by_value: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
        for (k, v) in l {
            by_value.entry(*v).or_default().push(*k);
        }
        let max_key = ones(
            by_value
                .iter()
                .map(|(v, ks)| (*v, *ks.last().unwrap()))
                .collect(),
        );
        assert_eq!(self.max_key.rows(), max_key, "max key {at}");
        let top = ones(
            by_value
                .iter()
                .flat_map(|(v, ks)| ks.iter().rev().take(2).map(|k| (*v, *k)))
                .collect(),
        );
        assert_eq!(self.top.rows(), top, "top {at}");
        let bvj = ones(
            l.iter()
                .filter_map(|(k, v)| Some((*v, *k, *r.get(v)?)))
                .collect(),
        );
        assert_eq!(self.by_value_join.rows(), bvj, "by-value join {at}");
        let lookup = ones(
            l.iter()
                .map(|(k, a)| (*k, (*a, r.get(a).copied())))
                .collect(),
        );
        assert_eq!(self.lookup.rows(), lookup, "lookup {at}");
        let chained = ones(
            l.iter()
                .filter(|(_, a)| **a != 0)
                .map(|(k, a)| {
                    let b = r.get(a).copied();
                    (*k, (*a, b, b.and_then(|b| r.get(&b).copied())))
                })
                .collect(),
        );
        assert_eq!(self.chained.rows(), chained, "chained lookup {at}");
        // by_value ⋈ r on the value, read in place by its consumers
        let joined = |v: &u8| -> Vec<(u8, Delta)> {
            let (Some(b), Some(ks)) = (r.get(v), by_value.get(v)) else {
                return Vec::new();
            };
            let mut out: BTreeMap<u8, Delta> = BTreeMap::new();
            for k in ks {
                *out.entry(with_f(k, b)).or_default() += 1;
            }
            out.into_iter().collect()
        };
        let groups: Vec<(u8, Vec<(u8, Delta)>)> = by_value
            .keys()
            .map(|v| (*v, joined(v)))
            .filter(|(_, g)| !g.is_empty())
            .collect();
        let with_min = ones(groups.iter().map(|(v, g)| (*v, g[0].0)).collect());
        assert_eq!(self.with_min.rows(), with_min, "min over with {at}");
        let with_max = ones(
            groups
                .iter()
                .map(|(v, g)| (*v, g.last().unwrap().0))
                .collect(),
        );
        assert_eq!(self.with_max.rows(), with_max, "max over with {at}");
        assert_eq!(
            self.with_groups.rows(),
            ones(groups.clone()),
            "with groups {at}"
        );
        let mut with_join = Rows::new();
        for (v, g) in &groups {
            for (o, d) in g {
                add(&mut with_join, &(*v, *o, r[v]), *d);
            }
        }
        assert_eq!(self.with_join.rows(), with_join, "join off with {at}");
        let same = ones(
            l.iter()
                .filter_map(|(k, a)| Some((*k, (*a, *r.get(k)?))))
                .collect(),
        );
        assert_eq!(self.same.rows(), same, "same-key with {at}");
        let same_left = ones(
            l.iter()
                .map(|(k, a)| (*k, (*a, r.get(k).copied())))
                .collect(),
        );
        assert_eq!(self.same_left.rows(), same_left, "same-key left_with {at}");
        let same_chained = ones(
            l.iter()
                .filter_map(|(k, a)| {
                    let b = *r.get(k)?;
                    Some((*k, (*a, b, r.get(&b).copied())))
                })
                .collect(),
        );
        assert_eq!(
            self.same_chained.rows(),
            same_chained,
            "lookup off with {at}"
        );
    }
}

fn ones<T: Ord>(rows: Vec<T>) -> Rows<T> {
    rows.into_iter().map(|t| (t, 1)).collect()
}

/// Every table-reading operator at once, with `version` mixed into the
/// fingerprint.
fn table_graph(version: u64, sinks: &Sinks) -> OpDag {
    let mut g = OpDag::new();
    g.version(version);
    let l = g.table(L);
    let r = g.table(R);
    // both sides are tables keyed by the join key: no state at all
    let join = g.binary_with(l, r, |l, r| {
        Join::new(l, r, |k: &u8, a: &u8, b: &u8| (*k, *a, *b))
    });
    g.nary(&[join], sinks.join.clone());
    let matching = g.binary_with(l, r, Semijoin::matching);
    g.nary(&[matching], sinks.matching.clone());
    // a view stores nothing either
    let view = g.map_values(r, |b: &u8| b % 3);
    let vj = g.binary_with(l, view, |l, v| {
        Join::new(l, v, |k: &u8, a: &u8, b: &u8| (*k, *a, *b))
    });
    g.nary(&[vj], sinks.view_join.clone());
    // one arrangement by value, shared by three readers
    let rows = g.unary(l, Flatten::default());
    let swapped = g.nary(&[rows], FusedLinears::new(Map(|&(k, v): &(u8, u8)| (v, k))));
    let by_value = g.nary(&[swapped], Arrange::new(BY_VALUE, BY_VALUE_TOTALS));
    let max = g.nary_with(&[by_value], |s| reduce::max(s[0].clone(), MAX_KEY));
    let max = g.unary(max, Flatten::default());
    g.nary(&[max], sinks.max_key.clone());
    let top = g.nary_with(&[by_value], |s| reduce::top_k(s[0].clone(), TOP, 2));
    g.nary(&[top.rows()], sinks.top.clone());
    let bvj = g.binary_with(by_value, r, |a, r: Stored<u8, Mergeless<u8>>| {
        Join::new(a, r, |v: &u8, k: &u8, b: &u8| (*v, *k, *b))
    });
    g.nary(&[bvj], sinks.by_value_join.clone());
    // l's value is a foreign key into r; the output is read from both
    let looked = Looked::new(
        g.state(l),
        g.state(r),
        Arc::new(|_: &u8, a: &u8| Some(*a)),
        Arc::new(|_: &u8, a: &u8, b: Option<&u8>| Some((*a, b.copied()))),
    );
    let lookup = g.binary(l, r, Lookup::new(looked.clone(), LOOKUP_INDEX));
    let rows = g.unary(lookup, Flatten::default());
    g.nary(&[rows], sinks.lookup.clone());
    // and again from that output, which it reads through
    let chained = Looked::new(
        looked,
        g.state(r),
        Arc::new(|_: &u8, o: &Looked1| o.1),
        Arc::new(|_: &u8, &(a, b): &Looked1, c: Option<&u8>| (a != 0).then(|| (a, b, c.copied()))),
    );
    let chained = g.binary(lookup, r, Lookup::new(chained, CHAINED_INDEX));
    let rows = g.unary(chained, Flatten::default());
    g.nary(&[rows], sinks.chained.clone());
    // by_value ⋈ r on the value: its consumers on that key read the
    // computed state, and f maps out of order and onto itself
    let wf: join::JoinWith<u8, u8, u8, u8> = Arc::new(|_, k, b| with_f(k, b));
    let joined = Joined::new(g.state(by_value), g.state(r), wf.clone());
    let with = g.binary_with(by_value, r, |a, r: Stored<u8, Mergeless<u8>>| {
        Join::new(a, r, move |v: &u8, k: &u8, b: &u8| (*v, wf(v, k, b)))
    });
    let min = g.nary(&[with], reduce::min(joined.clone(), WITH_MIN));
    let min = g.unary(min, Flatten::default());
    g.nary(&[min], sinks.with_min.clone());
    let max = g.nary(&[with], reduce::max(joined.clone(), WITH_MAX));
    let max = g.unary(max, Flatten::default());
    g.nary(&[max], sinks.with_max.clone());
    let whole = g.nary(
        &[with],
        reduce::aggregate(
            joined.clone(),
            WITH_GROUPS,
            |_: &u8, vals: &[(u8, Delta)]| vals.to_vec(),
        ),
    );
    let whole = g.unary(whole, Flatten::default());
    g.nary(&[whole], sinks.with_groups.clone());
    let wj = g.binary_with(with, r, |(), r: Stored<u8, Mergeless<u8>>| {
        Join::new(joined.clone(), r, |v: &u8, o: &u8, b: &u8| (*v, *o, *b))
    });
    g.nary(&[wj], sinks.with_join.clone());
    // l ⋈ r on their own key: no index, and a lookup chains off it
    let same = Looked::new(
        g.state(l),
        g.state(r),
        Arc::new(|k: &u8, _: &u8| Some(*k)),
        Arc::new(|_: &u8, a: &u8, b: Option<&u8>| Some((*a, *b?))),
    );
    let same_node = g.binary(l, r, SameKey::new(same.clone()));
    let rows = g.unary(same_node, Flatten::default());
    g.nary(&[rows], sinks.same.clone());
    let left = Looked::new(
        g.state(l),
        g.state(r),
        Arc::new(|k: &u8, _: &u8| Some(*k)),
        Arc::new(|_: &u8, a: &u8, b: Option<&u8>| Some((*a, b.copied()))),
    );
    let left = g.binary(l, r, SameKey::new(left));
    let rows = g.unary(left, Flatten::default());
    g.nary(&[rows], sinks.same_left.clone());
    let chained = Looked::new(
        same.clone(),
        g.state(r),
        Arc::new(|_: &u8, &(_, b): &(u8, u8)| Some(b)),
        Arc::new(|_: &u8, &(a, b): &(u8, u8), c: Option<&u8>| Some((a, b, c.copied()))),
    );
    let chained = g.binary(same_node, r, Lookup::new(chained, SAME_CHAINED_INDEX));
    let rows = g.unary(chained, Flatten::default());
    g.nary(&[rows], sinks.same_chained.clone());
    if version == 0 {
        return g;
    }

    // from version 1 on, more consumers of the computed `with`, which
    // the first open of the version backfills from existing rows
    let x = &sinks.extra;
    let m = g.binary_with(with, l, |(), ls| Semijoin::matching(joined.clone(), ls));
    g.nary(&[m], x.matching_left.clone());
    let m = g.binary_with(l, with, |ls, ()| Semijoin::matching(ls, joined.clone()));
    g.nary(&[m], x.matching_right.clone());
    let j = g.binary_with(with, by_value, |(), bv| {
        Join::new(joined.clone(), bv, |v: &u8, o: &u8, k: &u8| (*v, *o, *k))
    });
    g.nary(&[j], x.join_left.clone());
    let j = g.binary_with(by_value, with, |bv, ()| {
        Join::new(bv, joined.clone(), |v: &u8, k: &u8, o: &u8| (*v, *k, *o))
    });
    g.nary(&[j], x.join_right.clone());
    let first = ReduceMany::new(
        joined.clone(),
        WITH_FIRST,
        // weighted by rank, so the order read matters even for two
        |_: &u8, vals: &[(u8, Delta)], out: &mut Vec<(u8, Delta)>| {
            for (i, (v, d)) in vals.iter().enumerate() {
                out.push((*v, d * (i as Delta + 1)));
            }
        },
    )
    .reading(Take::First(2));
    let first = g.nary(&[with], first);
    g.nary(&[first.rows()], x.first.clone());
    let last = g.nary(&[with], reduce::top_k(joined.clone(), WITH_LAST, 2));
    g.nary(&[last.rows()], x.last.clone());

    // by_value ⋈ a computed register, whose rows come from l too: a
    // write to l can change both sides at once
    with_register(
        &mut g,
        (l, by_value, same_node),
        same,
        reg_same,
        REG_IDS[0],
        &x.regs[0],
    );
    let left = Looked::new(
        g.state(l),
        g.state(r),
        Arc::new(|k: &u8, _: &u8| Some(*k)),
        Arc::new(|_: &u8, a: &u8, b: Option<&u8>| Some((*a, b.copied()))),
    );
    let left_node = g.binary(l, r, SameKey::new(left.clone()));
    with_register(
        &mut g,
        (l, by_value, left_node),
        left,
        reg_left,
        REG_IDS[1],
        &x.regs[1],
    );
    let looked = looked_again(&g, l, r);
    with_register(
        &mut g,
        (l, by_value, lookup),
        looked,
        reg_left,
        REG_IDS[2],
        &x.regs[2],
    );
    g
}

/// [`table_graph`]'s lookup state, again: l's value names an r row.
fn looked_again(
    g: &OpDag,
    l: NodeRef<Register<u8, Mergeless<u8>>, Stored<u8, Mergeless<u8>>>,
    r: NodeRef<Register<u8, Mergeless<u8>>, Stored<u8, Mergeless<u8>>>,
) -> Looked<Stored<u8, Mergeless<u8>>, Stored<u8, Mergeless<u8>>, Looked1> {
    Looked::new(
        g.state(l),
        g.state(r),
        Arc::new(|_: &u8, a: &u8| Some(*a)),
        Arc::new(|_: &u8, a: &u8, b: Option<&u8>| Some((*a, b.copied()))),
    )
}

type TableNode = NodeRef<Register<u8, Mergeless<u8>>, Stored<u8, Mergeless<u8>>>;

/// `by_value.with(right)`, a computed register on the value, through
/// `reg` then [`with_f`]; and its consumers: a sink of its rows, the
/// whole groups and the least of each, read in place from the
/// [`Joined`] whose right side is `right`, and `l` matching it.
fn with_register<RS>(
    g: &mut OpDag,
    (l, by_value, right_node): (
        TableNode,
        NodeRef<Bag<(u8, u8)>, Arranged<u8, u8>>,
        NodeRef<RS::Delta>,
    ),
    right: RS,
    reg: fn(&RS::Value) -> u8,
    (groups_id, min_id): (
        KeyspaceId<u8, Mergeless<Vec<(u8, Delta)>>>,
        KeyspaceId<u8, Mergeless<u8>>,
    ),
    sinks: &RegSinks,
) where
    RS: State<Key = u8> + Clone + 'static,
{
    let f: join::JoinWith<u8, u8, RS::Value, u8> = Arc::new(move |_, k, b| with_f(k, &reg(b)));
    let bv = g.state(by_value);
    let joined = Joined::new(bv.clone(), right.clone(), f.clone());
    let with = g.binary(
        by_value,
        right_node,
        Join::new(bv, right, move |v: &u8, k: &u8, b: &RS::Value| {
            (*v, f(v, k, b))
        }),
    );
    g.nary(&[with], sinks.rows.clone());
    let whole = g.nary(
        &[with],
        reduce::aggregate(joined.clone(), groups_id, |_: &u8, vals: &[(u8, Delta)]| {
            vals.to_vec()
        }),
    );
    let whole = g.unary(whole, Flatten::default());
    g.nary(&[whole], sinks.groups.clone());
    let min = g.nary(&[with], reduce::min(joined.clone(), min_id));
    let min = g.unary(min, Flatten::default());
    g.nary(&[min], sinks.min.clone());
    let m = g.binary_with(l, with, |ls, ()| Semijoin::matching(ls, joined));
    g.nary(&[m], sinks.matching.clone());
}

const WITH_FIRST: Arrangement<u8, u8> = KeyspaceId::new(53);
const WITH_LAST: Arrangement<u8, u8> = KeyspaceId::new(54);
#[allow(clippy::type_complexity)]
const REG_IDS: [(
    KeyspaceId<u8, Mergeless<Vec<(u8, Delta)>>>,
    KeyspaceId<u8, Mergeless<u8>>,
); 3] = [
    (KeyspaceId::new(60), KeyspaceId::new(61)),
    (KeyspaceId::new(62), KeyspaceId::new(63)),
    (KeyspaceId::new(64), KeyspaceId::new(65)),
];

type Looked1 = (u8, Option<u8>);
type Looked2 = (u8, Option<u8>, Option<u8>);
const LOOKUP_INDEX: lookup::ForeignKeyIndex<u8, u8> = KeyspaceId::new(40);
const CHAINED_INDEX: lookup::ForeignKeyIndex<u8, u8> = KeyspaceId::new(41);
const SAME_CHAINED_INDEX: lookup::ForeignKeyIndex<u8, u8> = KeyspaceId::new(42);
const WITH_MIN: KeyspaceId<u8, Mergeless<u8>> = KeyspaceId::new(50);
const WITH_MAX: KeyspaceId<u8, Mergeless<u8>> = KeyspaceId::new(51);
const WITH_GROUPS: KeyspaceId<u8, Mergeless<Vec<(u8, Delta)>>> = KeyspaceId::new(52);

/// What the computed `with` in [`table_graph`] makes of a left row `k`
/// and right value `b`: descending in `k`, and two `k`s to each output.
fn with_f(k: &u8, b: &u8) -> u8 {
    (5 - k) / 2 + 10 * b
}

/// Records a register's changes, as `(key, old, new)`.
struct Changes<O>(Arc<Mutex<Vec<(u8, Option<O>, Option<O>)>>>);

impl<O: Clone + Send + 'static> Nary for Changes<O> {
    type Takes = Register<u8, Mergeless<O>>;
    type Gives = Bag<()>;
    type State = ();
    fn state(&self) {}
    fn eval(&mut self, _: &mut WriteTx, batches: &[&Self::Takes], _: &mut Bag<()>) {
        let mut seen = self.0.lock().unwrap();
        for b in batches {
            for (k, c) in b.iter() {
                seen.push((*k, c.old_value().cloned(), c.new_value().cloned()));
            }
        }
    }
}

#[test]
fn lookup_changes_each_affected_key_once() {
    let dir = tmpdir("lookup-deltas");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut g = OpDag::new();
    let (l, r) = (g.table(L), g.table(R));
    let looked = Looked::new(
        g.state(l),
        g.state(r),
        Arc::new(|_: &u8, a: &u8| Some(*a)),
        Arc::new(|_: &u8, a: &u8, b: Option<&u8>| Some((*a, b.copied()))),
    );
    let lookup = g.binary(l, r, Lookup::new(looked, LOOKUP_INDEX));
    g.nary(&[lookup], Changes(seen.clone()));
    let db = Db::open(builder(&dir), g).unwrap();
    // one transaction of writes `(table, key, value)`, and its changes
    let step = |writes: &[(KeyspaceId<u8, Mergeless<u8>>, u8, Option<u8>)]| {
        seen.lock().unwrap().clear();
        db.write(|tx| {
            for &(t, k, v) in writes {
                tx.table(t).set(k, v)?;
            }
            Ok(())
        })
        .unwrap();
        std::mem::take(&mut *seen.lock().unwrap())
    };
    const A: u8 = 1;
    const B: u8 = 2;
    const C: u8 = 3;

    // many left rows share one foreign key; C's is missing
    assert_eq!(
        step(&[
            (R, 1, Some(10)),
            (L, A, Some(1)),
            (L, B, Some(1)),
            (L, C, Some(2))
        ]),
        [
            (A, None, Some((1, Some(10)))),
            (B, None, Some((1, Some(10)))),
            (C, None, Some((2, None))),
        ]
    );
    // a right update re-emits every row naming it, and no other
    assert_eq!(
        step(&[(R, 1, Some(11))]),
        [
            (A, Some((1, Some(10))), Some((1, Some(11)))),
            (B, Some((1, Some(10))), Some((1, Some(11)))),
        ]
    );
    // A moves to key 2 as key 2 arrives: A once, old pairing retracted
    assert_eq!(
        step(&[(L, A, Some(2)), (R, 2, Some(20))]),
        [
            (A, Some((1, Some(11))), Some((2, Some(20)))),
            (C, Some((2, None)), Some((2, Some(20)))),
        ]
    );
    // a right delete turns Some into None
    assert_eq!(
        step(&[(R, 1, None)]),
        [(B, Some((1, Some(11))), Some((1, None)))]
    );
    // a left update and a right delete together: each key once
    assert_eq!(
        step(&[(L, B, Some(2)), (R, 2, None)]),
        [
            (A, Some((2, Some(20))), Some((2, None))),
            (B, Some((1, None)), Some((2, None))),
            (C, Some((2, Some(20))), Some((2, None))),
        ]
    );
    // a left delete, and a right insert in the same tx that it named
    assert_eq!(
        step(&[(L, A, None), (R, 2, Some(21))]),
        [
            (A, Some((2, None)), None),
            (B, Some((2, None)), Some((2, Some(21)))),
            (C, Some((2, None)), Some((2, Some(21)))),
        ]
    );
    // a write that changes nothing the lookup shows emits nothing
    assert_eq!(step(&[(R, 5, Some(50)), (L, B, Some(2))]), []);

    // the index holds just (fk, pk), one per left row
    let index: Vec<_> = db
        .store()
        .snapshot()
        .range(LOOKUP_INDEX, ..)
        .map(|r| r.unwrap().0.into_owned())
        .collect();
    assert_eq!(
        index,
        [
            (2, crate::dataflow::state::Edge::Val(B)),
            (2, crate::dataflow::state::Edge::Val(C))
        ]
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn operators_read_tables_views_and_shared_arrangements() {
    // the graph changes in sessions 2 and 4, so derived state is rebuilt
    // from the tables, at most two rows at a time; session 2 adds
    // consumers of the computed `with`, backfilled from existing rows
    table_sessions("tables", &[0, 0, 1, 1, 2], 0x2545_f491_4f6c_dd1d);
}

#[test]
fn consumers_of_a_computed_with_match_their_definitions() {
    // `table_graph`'s later versions from the start, so a fault in one
    // of [`Extra`]'s consumers is what fails
    table_sessions("with-consumers", &[1, 1, 2], 0x9e37_79b9_7f4a_7c15);
}

/// Random writes to `table_graph(version)` for each of `versions` in
/// turn, reopening between them, checking every sink after each tx.
fn table_sessions(name: &str, versions: &[u64], seed: u64) {
    let dir = tmpdir(name);
    let sinks = Sinks::new();
    let (mut l, mut r) = (Table::new(), Table::new());
    let mut rng = Rng(seed);
    for (session, &version) in versions.iter().enumerate() {
        let rebuilds = session > 0 && version != versions[session - 1];
        if rebuilds {
            sinks.reset();
        }
        let db = Db::open_inner(builder(&dir), table_graph(version, &sinks), 2, None).unwrap();
        sinks.commit();
        sinks.check(
            &l,
            &r,
            version > 0,
            &format!("after opening session {session}"),
        );
        for step in 0..50 {
            let (mut nl, mut nr) = (l.clone(), r.clone());
            let abort = rng.below(10) == 0;
            let res = db.write(|tx| {
                for _ in 0..1 + rng.below(2) {
                    for _ in 0..1 + rng.below(4) {
                        let (k, v) = (rng.below(6) as u8, rng.below(4) as u8);
                        let value = (rng.below(4) != 0).then_some(v);
                        let (model, id) = if rng.below(2) == 0 {
                            (&mut nl, L)
                        } else {
                            (&mut nr, R)
                        };
                        match value {
                            Some(v) => model.insert(k, v),
                            None => model.remove(&k),
                        };
                        tx.table(id).set(k, value)?;
                    }
                    tx.run()?;
                }
                if abort {
                    return Err(Error::InvalidOption("abort"));
                }
                Ok(())
            });
            match res {
                Ok(()) => {
                    sinks.commit();
                    (l, r) = (nl, nr);
                }
                Err(_) => sinks.abort(),
            }
            sinks.check(
                &l,
                &r,
                version > 0,
                &format!("session {session}, step {step}"),
            );
        }
        db.store().checkpoint().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn derived_keyspaces_are_the_graphs_to_write() {
    let dir = tmpdir("derived-writes");
    let sinks = Sinks::new();
    let db = Db::open(builder(&dir), table_graph(0, &sinks)).unwrap();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        db.write(|tx| {
            tx.table(MAX_KEY).set(1, Some(1))?;
            Ok(())
        })
    }));
    assert!(res.is_err(), "writing a derived keyspace panics");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[should_panic(expected = "is written by node")]
fn a_keyspace_has_one_writer() {
    let mut g = OpDag::new();
    let l = g.table(L);
    let rows = g.unary(l, Flatten::default());
    g.nary(&[rows], Arrange::new(BY_VALUE, BY_VALUE_TOTALS));
    g.nary(&[rows], Arrange::new(BY_VALUE, BY_VALUE_TOTALS));
}

#[test]
fn foreign_keys_report_dangling_references_and_reject() {
    const CHILDREN: KeyspaceId<u8, Mergeless<u8>> = KeyspaceId::new(30);
    const PARENTS: KeyspaceId<u8, Mergeless<()>> = KeyspaceId::new(31);
    const BY_PARENT: Arrangement<u8, u8> = KeyspaceId::new(32);
    #[derive(Debug)]
    struct Dangling(u8);
    impl std::fmt::Display for Dangling {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "no parent {}", self.0)
        }
    }
    impl std::error::Error for Dangling {}

    let mut g = OpDag::new();
    let children = g.table(CHILDREN);
    let parents = g.table(PARENTS);
    let rows = g.unary(children, Flatten::default());
    let swapped = g.nary(&[rows], FusedLinears::new(Map(|&(c, p): &(u8, u8)| (p, c))));
    let by_parent = g.nary(&[swapped], Arrange::new(BY_PARENT, KeyspaceId::new(33)));
    let dangling = g.binary_with(by_parent, parents, ForeignKey::new);
    let sink = Sink::new();
    g.nary(&[dangling], sink.clone());
    g.nary(&[dangling], Reject::new(|k: &u8| Dangling(*k)));
    let db = Db::open(StoreBuilder::new(DurabilityPolicy::NONE), g).unwrap();

    let write = |c: &[(u8, Option<u8>)], p: &[(u8, bool)]| {
        let res = db.write(|tx| {
            for &(child, parent) in c {
                tx.table(CHILDREN).set(child, parent)?;
            }
            for &(k, live) in p {
                tx.table(PARENTS).set(k, live.then_some(()))?;
            }
            Ok(())
        });
        // a refused tx still reported its violation
        sink.commit();
        res
    };

    // a parent and its child in one tx, then a second child
    write(&[(10, Some(1))], &[(1, true)]).unwrap();
    write(&[(11, Some(1))], &[]).unwrap();
    // a child without a parent is refused, and leaves nothing behind
    let err = write(&[(12, Some(2))], &[]).unwrap_err();
    assert!(
        matches!(&err, Error::Rejected(e) if e.to_string() == "no parent 2"),
        "{err}"
    );
    // removing a referenced parent is refused
    assert!(write(&[], &[(1, false)]).is_err());
    // removing its children first frees it
    write(&[(10, None), (11, None)], &[(1, false)]).unwrap();
    write(&[(12, Some(2))], &[(2, true)]).unwrap();
    assert_eq!(
        sink.rows(),
        [(2, 1), (1, 1)].into_iter().collect(),
        "each refused tx reported its violation"
    );
}

#[test]
fn unstored_sources_need_the_application_to_replay_them() {
    const EVENTS: Arrangement<u8, u8> = KeyspaceId::new(40);
    let dir = tmpdir("given");
    let graph = |version| {
        let mut g = OpDag::new();
        g.version(version);
        let src = g.source::<Bag<(u8, u8)>>();
        g.nary(&[src], Arrange::new(EVENTS, KeyspaceId::new(41)));
        (g, src)
    };
    let rows = [(1u8, 2u8), (1, 3), (4, 5)];
    {
        let (g, src) = graph(0);
        let db = Db::open(builder(&dir), g).unwrap();
        db.write(|tx| {
            let mut b = Bag::new();
            for r in rows {
                b.push(r, 1);
            }
            tx.give(src, &mut b);
            Ok(())
        })
        .unwrap();
    }
    let (g, src) = graph(1);
    assert!(matches!(
        Db::open(builder(&dir), g),
        Err(Error::RebuildRequired)
    ));
    let (g, _) = graph(1);
    let mut replayed = false;
    let db = Db::open_with(builder(&dir), g, &mut |tx, g| {
        let mut b = Bag::new();
        for r in rows {
            b.push(r, 1);
        }
        g.give(src, &mut b);
        g.run(tx);
        replayed = true;
        Ok(false)
    })
    .unwrap();
    assert!(replayed);
    let arranged: Vec<(u8, u8)> = db
        .snapshot()
        .range(EVENTS, ..)
        .map(|r| {
            r.map(|(k, _)| match &k.1 {
                crate::dataflow::state::Edge::Val(v) => (k.0, *v),
                _ => unreachable!(),
            })
            .unwrap()
        })
        .collect();
    assert_eq!(arranged, rows);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn matching_reads_a_distincts_state() {
    const SEEN: KeyspaceId<u8, Tally> = KeyspaceId::new(18);
    drive(
        "distinct-state",
        |g, l, r| {
            let l = g.nary(&[l], Arrange::new(AL, TL));
            let keys = g.nary(&[r], FusedLinears::new(Keys));
            let seen = g.nary(&[keys], crate::ops::Distinct::new(SEEN));
            g.binary_with(l, seen, Semijoin::matching)
        },
        |l, r| semijoin_expected(l, r, false),
    );
}

#[test]
fn a_key_is_present_while_its_rows_total_positive() {
    let dir = tmpdir("totals");
    let mut g = OpDag::new();
    let (ls, rs) = (g.source::<Bag<(u8, u8)>>(), g.source::<Bag<(u8, u8)>>());
    let l = g.nary(&[ls], Arrange::new(AL, TL));
    let r = g.nary(&[rs], Arrange::new(AR, TR));
    let m = g.binary_with(l, r, Semijoin::matching);
    let sink = Sink::new();
    g.nary(&[m], sink.clone());
    let db = Db::open(builder(&dir), g).unwrap();
    let step = |left: &[((u8, u8), Delta)], right: &[((u8, u8), Delta)]| {
        db.write(|tx| {
            let (mut bl, mut br) = (Bag::new(), Bag::new());
            for &(row, d) in left {
                bl.push(row, d);
            }
            for &(row, d) in right {
                br.push(row, d);
            }
            tx.give(ls, &mut bl);
            tx.give(rs, &mut br);
            Ok(())
        })
        .unwrap();
        sink.commit();
        sink.rows()
    };
    // key 1's right rows net to zero, so it is absent despite a positive row
    assert!(step(&[((1, 7), 1)], &[((1, 0), 1), ((1, 1), -1)]).is_empty());
    assert_eq!(step(&[], &[((1, 2), 1)]), ones(vec![(1, 7)]));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Same-key joins against a register, computed instead of stored
// ---------------------------------------------------------------------------

/// `key`'s whole group in `s` at `when`.
fn group_of<S: State>(s: &S, tx: &mut WriteTx, key: &S::Key, when: When) -> Vec<(S::Value, Delta)> {
    let mut g = Vec::new();
    s.group(tx, key, when, &mut |v, d| {
        g.push((v.clone(), d));
        true
    })
    .unwrap();
    g
}

/// Each key's group in a computed state, as of a run's start and end.
type Seen<V> = Arc<Mutex<BTreeMap<u8, (Vec<(V, Delta)>, Vec<(V, Delta)>)>>>;

/// Reads a computed state for every key in `keys` at the run's start
/// and end, checks the reads against the [`State`] contract and against
/// the delta its node emitted, and emits the difference of the two
/// reads, so a sink below holds the state itself.
struct Probe<S: State> {
    state: S,
    keys: std::ops::Range<u8>,
    seen: Seen<S::Value>,
}

impl<S> Nary for Probe<S>
where
    S: State<Key = u8> + Sync,
    S::Value: Ord + Debug + Send,
{
    type Takes = Bag<(u8, S::Value)>;
    type Gives = Bag<(u8, S::Value)>;
    type State = ();
    fn state(&self) {}
    fn eval(&mut self, tx: &mut WriteTx, batches: &[&Self::Takes], out: &mut Self::Gives) {
        let mut delta = Rows::new();
        for b in batches {
            for (row, d) in b.diffs() {
                add(&mut delta, row, d);
            }
        }
        for k in self.keys.clone() {
            let old = group_of(&self.state, tx, &k, When::Old);
            let new = group_of(&self.state, tx, &k, When::New);
            for (g, when) in [(&old, When::Old), (&new, When::New)] {
                assert!(
                    g.windows(2).all(|w| w[0].0 < w[1].0),
                    "{k} at {when:?}: ascending, each value once: {g:?}"
                );
                assert!(g.iter().all(|(_, d)| *d != 0), "{k}: no zero rows: {g:?}");
                let mut rev = Vec::new();
                self.state
                    .group_rev(tx, &k, when, &mut |v, d| {
                        rev.push((v.clone(), d));
                        true
                    })
                    .unwrap();
                rev.reverse();
                assert_eq!(&rev, g, "{k} at {when:?}: group_rev is group reversed");
                let total: Delta = g.iter().map(|(_, d)| d).sum();
                assert_eq!(self.state.total(tx, &k, when).unwrap(), total, "{k} total");
                let mut first = None;
                self.state
                    .group(tx, &k, when, &mut |v, _| {
                        first = Some(v.clone());
                        false
                    })
                    .unwrap();
                assert_eq!(first.as_ref(), g.first().map(|(v, _)| v), "{k}: stops");
            }
            let mut diff = Rows::new();
            for (v, d) in &new {
                add(&mut diff, &(k, v.clone()), *d);
            }
            for (v, d) in &old {
                add(&mut diff, &(k, v.clone()), -d);
            }
            let emitted: Rows<_> = delta
                .iter()
                .filter(|((dk, _), _)| *dk == k)
                .map(|(row, d)| (row.clone(), *d))
                .collect();
            assert_eq!(diff, emitted, "{k}: the state moved as the delta says");
            for (row, d) in diff {
                out.push(row, d);
            }
            self.seen.lock().unwrap().insert(k, (old, new));
        }
    }
}

/// What the probed `with`s make of a left value `a` and a right value
/// `b`: descending in `a`, and two `a`s to each output.
fn probe_f(a: &u8, b: &u8) -> u8 {
    (3 - a) / 2 + 4 * b
}

/// `l ⋈ r` through [`probe_f`], every pair at the product of its
/// multiplicities: what the computed state should hold.
fn probe_expected(l: &Rows<(u8, u8)>, r: &Rows<(u8, u8)>) -> Rows<(u8, u8)> {
    let mut out = Rows::new();
    for (&(k, a), &da) in l {
        for (&(k2, b), &db) in r {
            if k == k2 {
                add(&mut out, &(k, probe_f(&a, &b)), da * db);
            }
        }
    }
    out
}

/// A [`Join`] of `l` and `r` through [`probe_f`], probed through its
/// computed [`Joined`] state.
fn probed_with(g: &mut OpDag, l: Src, r: Src, seen: Seen<u8>) -> NodeRef<Bag<(u8, u8)>> {
    let (l, r) = arrange(g, l, r);
    let f: join::JoinWith<u8, u8, u8, u8> = Arc::new(|_, a, b| probe_f(a, b));
    let state = Joined::new(g.state(l), g.state(r), f.clone());
    let with = g.binary_with(l, r, |l, r| {
        Join::new(l, r, move |k: &u8, a: &u8, b: &u8| (*k, f(k, a, b)))
    });
    g.nary(
        &[with],
        Probe {
            state,
            keys: 0..6,
            seen,
        },
    )
}

#[test]
fn a_with_reads_as_the_join_it_emits() {
    let seen = Seen::default();
    drive(
        "joined",
        |g, l, r| probed_with(g, l, r, seen.clone()),
        probe_expected,
    );
}

#[test]
fn a_with_sorts_and_merges_what_f_maps() {
    let dir = tmpdir("joined-merge");
    let seen = Seen::default();
    let mut g = OpDag::new();
    let (ls, rs) = (g.source::<Bag<(u8, u8)>>(), g.source::<Bag<(u8, u8)>>());
    let out = probed_with(&mut g, ls, rs, seen.clone());
    let sink = Sink::new();
    g.nary(&[out], sink.clone());
    let db = Db::open(builder(&dir), g).unwrap();
    // one tx of rows on each side, and what key 1 then reads as, at the
    // run's start and end
    let step = |left: &[((u8, u8), Delta)], right: &[((u8, u8), Delta)]| {
        db.write(|tx| {
            let (mut bl, mut br) = (Bag::new(), Bag::new());
            for &(row, d) in left {
                bl.push(row, d);
            }
            for &(row, d) in right {
                br.push(row, d);
            }
            tx.give(ls, &mut bl);
            tx.give(rs, &mut br);
            Ok(())
        })
        .unwrap();
        sink.commit();
        seen.lock().unwrap().clone()
    };
    let at = |seen: &BTreeMap<u8, _>, k: u8| -> (Vec<(u8, Delta)>, Vec<(u8, Delta)>) {
        seen.get(&k).cloned().unwrap()
    };

    // four left values, out of order and in pairs, against a right
    // value arriving in the same tx: sorted, and each pair summed
    let s = step(
        &[((1, 0), 1), ((1, 1), 1), ((1, 2), 1), ((1, 3), 1)],
        &[((1, 1), 1)],
    );
    assert_eq!(at(&s, 1), (vec![], vec![(4, 2), (5, 2)]));
    // the right value changes as a left row leaves: old as it was
    let s = step(&[((1, 0), -1)], &[((1, 1), -1), ((1, 2), 1)]);
    assert_eq!(at(&s, 1), (vec![(4, 2), (5, 2)], vec![(8, 2), (9, 1)]));
    // a left change alone
    let s = step(&[((1, 3), 1)], &[]);
    assert_eq!(at(&s, 1), (vec![(8, 2), (9, 1)], vec![(8, 3), (9, 1)]));
    // the right value leaves: the group empties, left rows kept
    let s = step(&[], &[((1, 2), -1)]);
    assert_eq!(at(&s, 1), (vec![(8, 3), (9, 1)], vec![]));
    // and comes back
    let s = step(&[], &[((1, 0), 1)]);
    assert_eq!(at(&s, 1), (vec![], vec![(0, 3), (1, 1)]));
    // two rows that map alike and net to zero are no row at all
    let s = step(&[((2, 0), 1), ((2, 1), -1)], &[((2, 0), 1)]);
    assert_eq!(at(&s, 2), (vec![], vec![]));
    // the sink of the probe holds the state itself
    assert_eq!(
        sink.rows(),
        [((1, 0), 3), ((1, 1), 1)].into_iter().collect()
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_same_key_with_changes_each_key_once() {
    let dir = tmpdir("same-key-deltas");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut g = OpDag::new();
    let (l, r) = (g.table(L), g.table(R));
    let looked = Looked::new(
        g.state(l),
        g.state(r),
        Arc::new(|k: &u8, _: &u8| Some(*k)),
        Arc::new(|_: &u8, a: &u8, b: Option<&u8>| Some((*a, *b?))),
    );
    let with = g.binary(l, r, SameKey::new(looked.clone()));
    g.nary(&[with], Changes(seen.clone()));
    // the register as read at the run's start and end, beside its changes
    let reads = Arc::new(Mutex::new(Vec::new()));
    g.nary(&[with], ReadBack(looked, reads.clone()));
    let db = Db::open(builder(&dir), g).unwrap();
    let step = |writes: &[(KeyspaceId<u8, Mergeless<u8>>, u8, Option<u8>)]| {
        seen.lock().unwrap().clear();
        db.write(|tx| {
            for &(t, k, v) in writes {
                tx.table(t).set(k, v)?;
            }
            Ok(())
        })
        .unwrap();
        // every change is what the state reads at the start and end
        for (k, old, new) in seen.lock().unwrap().iter() {
            let r = reads.lock().unwrap();
            let (_, o, n) = r.iter().find(|(rk, ..)| rk == k).unwrap();
            assert_eq!((old, new), (o, n), "key {k}");
        }
        std::mem::take(&mut *seen.lock().unwrap())
    };

    // both sides of a key in one tx; a left row with no right row
    assert_eq!(
        step(&[(L, 1, Some(5)), (R, 1, Some(10)), (L, 2, Some(6))]),
        [(1, None, Some((5, 10)))]
    );
    // the right row appears
    assert_eq!(step(&[(R, 2, Some(20))]), [(2, None, Some((6, 20)))]);
    // a right row with no left row changes nothing
    assert_eq!(step(&[(R, 3, Some(30))]), []);
    // both sides of one key change in one tx: one change, old to new
    assert_eq!(
        step(&[(L, 1, Some(7)), (R, 1, Some(11))]),
        [(1, Some((5, 10)), Some((7, 11)))]
    );
    // the right row disappears as another key's left row changes
    assert_eq!(
        step(&[(R, 1, None), (L, 2, Some(8))]),
        [(1, Some((7, 11)), None), (2, Some((6, 20)), Some((8, 20)))]
    );
    // a left delete and a right insert under one key: nothing to nothing
    assert_eq!(step(&[(L, 1, None), (R, 1, Some(12))]), []);
    // a left row and its right row leave together
    assert_eq!(
        step(&[(L, 2, None), (R, 2, None)]),
        [(2, Some((8, 20)), None)]
    );
    // a write that changes nothing the join shows emits nothing
    assert_eq!(step(&[(R, 3, Some(31))]), []);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Reads a register state at the run's start and end for each key in
/// the changes it is given.
struct ReadBack<S: State>(S, Arc<Mutex<Vec<(u8, Option<S::Value>, Option<S::Value>)>>>);

impl<S> Nary for ReadBack<S>
where
    S: KeyedState<Key = u8> + Sync,
{
    type Takes = Register<u8, Mergeless<S::Value>>;
    type Gives = Bag<()>;
    type State = ();
    fn state(&self) {}
    fn eval(&mut self, tx: &mut WriteTx, batches: &[&Self::Takes], _: &mut Bag<()>) {
        let mut reads = self.1.lock().unwrap();
        reads.clear();
        for b in batches {
            for (k, _) in b.iter() {
                let old = self.0.get(tx, k, When::Old).unwrap();
                let new = self.0.get(tx, k, When::New).unwrap();
                reads.push((*k, old, new));
            }
        }
    }
}
