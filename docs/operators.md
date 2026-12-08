The operators a view is built from, what each keeps, and recipes for
the questions that come up first.

A view is defined in [`Declare::declare`](crate::Declare::declare) as a
chain of combinators over the schema's sources and other views. This
page lists them by the kind of stream they apply to. The
[`schema`](crate::schema) module docs cover the struct, the sources and
the read side.

# The three kinds of stream

| kind | rows | what it means |
|---|---|---|
| [`Stream<T>`](crate::Stream) | `T` | a bag: any row any number of times |
| [`Grouped<K, V>`](crate::Grouped) | `(K, V)` | any number of values under each key |
| [`Keyed<K, V>`](crate::Keyed) | `(K, V)` | at most one value under each key: a register |

[`Value<V>`](crate::Value) is a `Keyed<(), V>`: one value, or none.

The kind is what the type system knows about the rows, and it decides
which combinators and which views are open to you. A `Keyed` can be
used wherever a `Grouped` is wanted. Going the other way takes an
operator that makes it true (`sum`, `min`, `aggregate`) or checks it
(`unique`).

Every row has a multiplicity, a [`Delta`](crate::Delta): how many times
it is present. A source row is present once. Retracting a row is the
same row at `-1`, and everything downstream is maintained from such
changes; nothing is recomputed from scratch after the first build.

# Where streams come from

Each field of the builder dereferences to a stream:

| field | is a |
|---|---|
| `Table<K, V>` | `Keyed<K, V>` |
| `Events<V>` | `Keyed<Id<V>, V>` |
| `Set<T>` | `Keyed<T, ()>` |
| `Cell<V>` | `Value<V>` |
| `Multiset<T>` | `Stream<T>` |
| `MapView<K, V>`, `OrderedView<K, V>` | `Keyed<K, V>`, once defined |
| `GroupView<K, V>` | `Grouped<K, V>`, once defined |
| `ValueView<V>` | `Value<V>`, once defined |

A view is usable as a stream only after its `define`, so define views
in the order they build on each other.

# Row by row

These keep nothing. A chain of them is fused into one step and costs
its closures.

On a `Stream<T>`:

| method | gives | |
|---|---|---|
| `map(f)` | `Stream<U>` | |
| `filter(p)` | `Stream<T>` | |
| `filter_map(f)` | `Stream<U>` | |
| `flat_map(f)` | `Stream<U>` | any number of rows per row |
| `explode(f)` | `Stream<U>` | rows with weights: `(row, times)` |
| `negate()` | `Stream<T>` | every multiplicity flipped |
| `concat(&other)` | `Stream<T>` | bag union |
| `key_by(f)` | `Grouped<K, T>` | `t` becomes `(f(&t), t)` |

On a `Keyed<K, V>` or `Grouped<K, V>`, keeping the kind unless noted:

| method | gives | |
|---|---|---|
| `map(f)`, `map_with(f)` | same kind, new value | `map_with` also sees the key |
| `filter(p)` | same kind | `p` sees key and value |
| `filter_map(f)` | same kind, new value | |
| `flat_map(f)`, `explode(f)` | `Grouped<K, W>` | on `Grouped` only |
| `key_by(f)`, `key_by_with(f)` | `Grouped<K2, V>` | regroup by `f` of the value, or of key and value |
| `index_by(f)` | `Keyed<(X, K), V>` | on `Keyed` only: a secondary index, still one row per key |
| `concat(&other)` | `Grouped<K, V>` | union on the same key |
| `keys()`, `values()` | `Stream<K>`, `Stream<V>` | |
| `entries()` | `Stream<(K, V)>` | leave the keyed world |
| `grouped()` | `Grouped<K, V>` | forget that it is one row per key |

Closures take rows by reference. Clone what you keep.

# Per key

These keep state, named after the stream they were built from. Where
the input is already kept by key (a table, a view, the output of
another of these) they read it in place. Otherwise they first arrange
it: a copy of the rows by key, plus a count per key.

On a `Grouped<K, V>`:

| method | gives | keeps | a changed key costs |
|---|---|---|---|
| `sum()` | `Keyed<K, V>` | one total per key | one lookup |
| `count()` | `Keyed<K, Delta>` | one count per key | one lookup |
| `min()`, `max()` | `Keyed<K, V>` | the rows, and one value per key | reading one row |
| `top_k(k)` | `Grouped<K, V>` | the rows, and `k` values per key | reading `k` rows |
| `min_by_key(f)`, `max_by_key(f)` | `Keyed<K, V>` | the rows, and one value per key | reading its group |
| `top_by(n, f)` | `Keyed<K, Vec<V>>` | the rows, and one list per key | reading its group |
| `aggregate(f)` | `Keyed<K, O>` | the rows, and one value per key | reading its group |
| `reduce(f)` | `Grouped<K, O>` | the rows, and the outputs | reading its group |
| `distinct()` | `Grouped<K, V>` | a count per row | one lookup per row |
| `unique()` | `Keyed<K, V>` | the rows | refuses a transaction leaving two rows under a key |

`sum` and `count` never read a group, so prefer them to `aggregate`
where they will do. `sum` takes any value that adds, tuples included:
`(count, total)` sums in one pass.

`f` in `min_by_key`, `max_by_key` and `top_by` sees each value and its
multiplicity. `aggregate` and `reduce` see the whole group as a slice
of `(value, multiplicity)`, ascending.

On a `Keyed<K, V>`, over the whole register: `count()`, `sum()`,
`min()`, `max()` and `aggregate(f)`, each giving a `Value`. On a
`Stream<T>`: `count()` and `distinct()`.

# Across streams

| method | on | against | gives | |
|---|---|---|---|---|
| `with(&other, f)` | either | a `Keyed` on the same key | same kind | inner join with the key's one value |
| `left_with(&other, f)` | `Keyed` | a `Keyed` on the same key | `Keyed<K, O>` | left join: `f` sees `Option<&B>` |
| `lookup(&other, fk, f)` | `Keyed` | a `Keyed` on the key `fk` gives | `Keyed<K, O>` | left or inner join along a foreign key, keeping the key |
| `join(&other, f)` | `Grouped` | a `Grouped` on the same key | `Grouped<K, O>` | every pair under each key |
| `matching(&other)` | either | either | same kind | rows whose key the other side has |
| `without(&other)` | either | either | same kind | rows whose key the other side lacks |
| `concat(&other)` | any | same shape | `Stream` or `Grouped` | union |

A join keeps nothing of its own. It reads both sides by key, so a side
that is not already kept by key is arranged first. Joining two tables
on their own keys therefore stores nothing. Joining on a foreign key
arranges the side that had to be regrouped. `lookup` joins on a foreign key
without regrouping: it keeps an index of the references, not the rows.

`with` and `left_with` store nothing at all, not even an index: a
change on either side touches only its own key, and the joined rows are
read from both sides when needed. A consumer on the same key (`min`,
`max`, `sum`, `aggregate`, another `with` or `join`, `matching`, or a
`lookup` off a `Keyed` one) reads them in place; only a view keeps a
copy. Their `f` must be pure, since it runs again on every read. To
join two registers on their shared key, use `with` or `left_with`, never
a `lookup` with `|k, _| *k`: that pays for a `(k, k)` index.

A change on either side re-emits the rows it pairs with. A value that
many rows join to is rewritten into all of them when it changes; see
[the operating notes](crate::guide::operating#wide-rows-and-values-that-change-often).

# Views

| view | defined from | read as | for |
|---|---|---|---|
| [`MapView<K, V>`](crate::MapView) | `Keyed<K, V>` | [`Read`](crate::Read) | `get`, `range`, `iter` by key |
| [`OrderedView<K, V>`](crate::OrderedView) | `Keyed<K, V>` | [`OrderedRead`](crate::OrderedRead) | the same, and `top`, `bottom`, `by_value` in value order |
| [`GroupView<K, V>`](crate::GroupView) | `Grouped<K, V>` | [`GroupRead`](crate::GroupRead) | `values`, `members`, `top`, `count`, `range` by key |
| [`ValueView<V>`](crate::ValueView) | `Value<V>` | [`ValueRead`](crate::ValueRead) | `get` |
| [`SearchView<D>`](crate::SearchView) | `Keyed<D, String>` | [`SearchRead`](crate::search::SearchRead) | `search`, `matching_all`, `complete` |

A view over rows an operator already keeps adopts them and stores
nothing more. `MapView` over `sum()` is the sum's own state.

A group's values are kept in their own order, so `GroupRead::top` is
"the greatest values of this key", and a group of `(score, id)` pairs
reads back best first with `values_rev`.

# Recipes

## Counts

How many under each key, how many in all, how many different.

```rust
use bogkit::schema::{Declare, Events, GroupView, MapView, Schema, ValueView};

#[derive(Schema)]
struct Plays {
    /// (listener, track)
    plays: Events<(u32, u32)>,
    #[view]
    per_track: MapView<u32, i64>,
    #[view]
    total: ValueView<i64>,
    #[view]
    listeners_per_track: MapView<u32, i64>,
    #[view]
    by_listener: GroupView<u32, u32>,
}

impl Declare for Plays {
    fn declare(b: &mut PlaysBuilder) {
        let by_track = b.plays.key_by(|p| p.1).map(|p| p.0);
        b.per_track.define(&by_track.count());
        b.total.define(&b.plays.count());
        // each listener once per track, then counted
        b.listeners_per_track.define(&by_track.distinct().count());
        b.by_listener.define(&b.plays.key_by(|p| p.0).map(|p| p.1));
    }
}

let db = Plays::memory().build()?;
db.write(|tx| {
    for play in [(1, 10), (1, 10), (2, 10), (2, 11)] {
        tx.plays.push(play)?;
    }
    Ok(())
})?;
db.read(|r| -> bogkit::Result<()> {
    assert_eq!(r.per_track.get(&10)?, Some(3));
    assert_eq!(r.total.get()?, Some(4));
    assert_eq!(r.listeners_per_track.get(&10)?, Some(2));
    // a grouped view already knows how many rows each key has
    assert_eq!(r.by_listener.count(&1)?, 2);
    Ok(())
})?;
# Ok::<(), bogkit::Error>(())
```

A key with no rows has no count: `get` gives `None`, not `Some(0)`.

## Looking a row up in another table

`lookup` follows a foreign key: each row, the row of the other table
its key names, still under the row's own key. `f` sees `None` where
there is no such row; return `Some` anyway for a left join, or give up
with `?` for an inner one.

```rust
use bogkit::schema::{Declare, MapView, Schema, Table};

#[derive(Schema)]
struct Shop {
    customers: Table<u32, String>,
    albums: Table<u32, String>,
    /// order -> (customer, album, quantity)
    orders: Table<u32, (u32, u32, i64)>,
    /// order -> (title, if the album is known, and quantity)
    #[view]
    lines: MapView<u32, (Option<String>, i64)>,
    /// order -> (customer, title): only orders whose album is known
    #[view]
    sold: MapView<u32, (String, String)>,
}

impl Declare for Shop {
    fn declare(b: &mut ShopBuilder) {
        // a left join: every order has a line
        b.lines.define(&b.orders.lookup(
            &b.albums,
            |_, (_, album, _)| *album,
            |_, (_, _, qty), title| Some((title.cloned(), *qty)),
        ));
        // inner joins, chained: order -> album, then -> customer
        let titled = b.orders.lookup(
            &b.albums,
            |_, (_, album, _)| *album,
            |_, (cust, ..), title| Some((*cust, title?.clone())),
        );
        let sold = titled.lookup(
            &b.customers,
            |_, (cust, _)| *cust,
            |_, (_, title), name| Some((name?.clone(), title.clone())),
        );
        b.sold.define(&sold);
    }
}

let db = Shop::memory().build()?;
db.write(|tx| {
    tx.customers.upsert(1, "ada".into())?;
    tx.albums.upsert(7, "Blue".into())?;
    tx.orders.upsert(1, (1, 7, 2))?;
    tx.orders.upsert(2, (1, 9, 1)) // no such album
})?;
db.read(|r| -> bogkit::Result<()> {
    assert_eq!(r.lines.get(&1)?, Some((Some("Blue".into()), 2)));
    assert_eq!(r.lines.get(&2)?, Some((None, 1)));
    assert_eq!(r.sold.get(&1)?, Some(("ada".into(), "Blue".into())));
    assert_eq!(r.sold.get(&2)?, None);
    Ok(())
})?;
// the album arrives later, and both views follow
db.write(|tx| tx.albums.upsert(9, "Green".into()))?;
db.read(|r| -> bogkit::Result<()> {
    assert_eq!(r.lines.get(&2)?, Some((Some("Green".into()), 1)));
    assert_eq!(r.sold.get(&2)?, Some(("ada".into(), "Green".into())));
    Ok(())
})?;
# Ok::<(), bogkit::Error>(())
```

`fk` may return an `Option` of the key, for a reference that may be
empty; `f` then sees `None` too. To refuse an order naming a missing
album instead, declare `b.orders.foreign_key(&b.albums, ..)`.

A lookup stores one small index entry per row, `(foreign key, key)`,
to find the rows a change on the other side touches, and nothing else:
the joined row is read from both sides when it is needed. A lookup of
a lookup, or a `sum` or `count` over one, stores no joined rows; only
a view defined from one keeps them, since a view is read and
subscribed to on its own. When the looked-up row changes, every row
naming it changes downstream, one change each.

Rows that point the other way, many per key of the other side, are a
`with` after regrouping: `b.orders.key_by(..).with(&b.albums, ..)`
gives a `Grouped` by album. A read of one album's group maps all of its
orders through `f` and sorts them.

## Top k

Three shapes, by where the ranking lives.

```rust
use bogkit::schema::{Declare, GroupView, MapView, OrderedView, Schema, Table};

#[derive(Schema)]
struct Charts {
    /// track -> (genre, plays)
    tracks: Table<u32, (String, i64)>,
    /// every track, readable in order of plays
    #[view]
    by_plays: OrderedView<u32, i64>,
    /// genre -> its three most played, as (plays, track)
    #[view]
    top_of_genre: GroupView<String, (i64, u32)>,
    /// genre -> its two tracks with the highest ids, a ranking that is
    /// not the values' own order
    #[view]
    odd_ranking: MapView<String, Vec<(i64, u32)>>,
}

impl Declare for Charts {
    fn declare(b: &mut ChartsBuilder) {
        b.by_plays.define(&b.tracks.map(|(_, plays)| *plays));
        let scored = b
            .tracks
            .entries()
            .key_by(|(_, (genre, _))| genre.clone())
            .map(|(track, (_, plays))| (*plays, *track));
        b.top_of_genre.define(&scored.top_k(3));
        b.odd_ranking.define(&scored.top_by(2, |(_, track), _| *track));
    }
}

let db = Charts::memory().build()?;
db.write(|tx| {
    for (track, plays) in [(1, 50), (2, 70), (3, 10), (4, 90)] {
        tx.tracks.upsert(track, ("house".into(), plays))?;
    }
    Ok(())
})?;
db.read(|r| -> bogkit::Result<()> {
    // over everything: an ordered view, read from the top
    assert_eq!(r.by_plays.top(2)?, [(4, 90), (2, 70)]);
    // per key: the values sort by plays, so read them backwards
    let house = "house".to_string();
    let top: Vec<_> = r.top_of_genre.members_rev(&house).collect::<bogkit::Result<_>>()?;
    assert_eq!(top, [(90, 4), (70, 2), (50, 1)]);
    // ranked by something else: the list arrives in rank order
    assert_eq!(r.odd_ranking.get(&house)?, Some(vec![(90, 4), (10, 3)]));
    Ok(())
})?;
# Ok::<(), bogkit::Error>(())
```

`top_k` keeps `k` rows per key and reads only those when one changes.
If every row of the group is wanted anyway, define the `GroupView`
from the scored rows and read `top(&key, n)`: that keeps nothing extra.

## Has, and has not

```rust
use bogkit::schema::{Declare, MapView, Schema, Set, Table};

#[derive(Schema)]
struct Catalogue {
    tracks: Table<u32, String>,
    hidden: Set<u32>,
    #[view]
    visible: MapView<u32, String>,
    #[view]
    withheld: MapView<u32, String>,
}

impl Declare for Catalogue {
    fn declare(b: &mut CatalogueBuilder) {
        b.visible.define(&b.tracks.without(&b.hidden));
        b.withheld.define(&b.tracks.matching(&b.hidden));
    }
}

let db = Catalogue::memory().build()?;
db.write(|tx| {
    tx.tracks.upsert(1, "one".into())?;
    tx.tracks.upsert(2, "two".into())?;
    tx.hidden.insert(2).map(drop)
})?;
db.read(|r| -> bogkit::Result<()> {
    assert!(r.visible.contains(&1)? && !r.visible.contains(&2)?);
    assert_eq!(r.withheld.len()?, 1);
    Ok(())
})?;
# Ok::<(), bogkit::Error>(())
```

## A second key to read by

`index_by` puts a derived prefix in front of the key, so rows sort by
it and a range reads one prefix. `unique_key` is the same for a value
that must not repeat, and refuses the write that would repeat it.

```rust
use bogkit::schema::{Declare, MapView, Schema, Table};

#[derive(Schema)]
struct People {
    /// id -> (email, city)
    people: Table<u32, (String, String)>,
    #[view]
    by_city: MapView<(String, u32), String>,
    #[view]
    by_email: MapView<String, (String, String)>,
}

impl Declare for People {
    fn declare(b: &mut PeopleBuilder) {
        b.by_city.define(
            &b.people
                .index_by(|_, (_, city)| city.clone())
                .map(|(email, _)| email.clone()),
        );
        b.by_email.define(&b.people.unique_key(|(email, _)| email.clone()));
    }
}

let db = People::memory().build()?;
db.write(|tx| {
    tx.people.upsert(1, ("ann@x".into(), "Leeds".into()))?;
    tx.people.upsert(2, ("bob@x".into(), "Leeds".into()))?;
    tx.people.upsert(3, ("cat@x".into(), "York".into()))
})?;
db.read(|r| -> bogkit::Result<()> {
    let leeds = "Leeds".to_string();
    let in_leeds = r.by_city.range((leeds.clone(), 0)..=(leeds, u32::MAX)).count();
    assert_eq!(in_leeds, 2);
    assert!(r.by_email.contains(&"cat@x".to_string())?);
    Ok(())
})?;
// a second person with ann's address is refused
let taken = db.write(|tx| tx.people.upsert(4, ("ann@x".into(), "Hull".into())));
assert!(taken.is_err());
# Ok::<(), bogkit::Error>(())
```

## Things that fall due

Time is not an input: nothing in a view changes because a clock moved.
Keep what is waiting in a view ordered by when it is due, and have a
loop outside take what has come due and write the consequence.

```rust
use bogkit::schema::{Declare, MapView, Schema, Table};

#[derive(Schema)]
struct Holds {
    /// release -> held until (a timestamp)
    holds: Table<u32, u64>,
    #[view]
    due: MapView<(u64, u32), ()>,
}

impl Declare for Holds {
    fn declare(b: &mut HoldsBuilder) {
        b.due.define(&b.holds.index_by(|_, until| *until).map(|_| ()));
    }
}

/// Lift every hold that has lapsed by `now`. Call it on a timer.
fn lapse(db: &bogkit::Db<Holds>, now: u64) -> bogkit::Result<usize> {
    db.write(|tx| {
        let lapsed: Vec<u32> = tx
            .due
            .range(..=(now, u32::MAX))
            .map(|row| row.map(|((_, release), ())| release))
            .collect::<bogkit::Result<_>>()?;
        for release in &lapsed {
            tx.holds.remove(release)?;
        }
        Ok(lapsed.len())
    })
}

let db = Holds::memory().build()?;
db.write(|tx| {
    tx.holds.upsert(1, 100)?;
    tx.holds.upsert(2, 200)
})?;
assert_eq!(lapse(&db, 150)?, 1);
assert_eq!(lapse(&db, 150)?, 0);
assert!(db.read(|r| r.holds.contains(&2))?);
# Ok::<(), bogkit::Error>(())
```

The read and the removal are one transaction, so a hold is lifted
once however many loops run. [`tick`](crate::tick) batches such work
with other writes into one commit.
