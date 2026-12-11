Building a search engine from the parts: filters, ranges, text, sort,
facets and pages over one numbering of your rows.

[`SearchView`](crate::SearchView) is the short way to full-text search
and nothing else. This page is for a query that mixes kinds: a text
query within a filter, sorted by a field, with counts down the side.
Each of those is a small view of its own, they share one numbering of
the rows, and a query is set algebra over what they give.

# The parts

| part                                    | is                            | answers                         |
| --------------------------------------- | ----------------------------- | ------------------------------- |
| [`Docs<S, K, V>`](crate::search::Docs)          | a number per key              | which doc is this key, and back |
| [`SetIndex<S, T>`](crate::search::SetIndex)     | value → docs                  | filters, tags, facet counts     |
| [`RangeIndex<S, N>`](crate::search::RangeIndex) | the same, read over a range   | from, to, between               |
| [`TextIndex<S, Tok>`](crate::search::TextIndex) | term → docs, with frequencies | words, prefixes, BM25           |
| [`Column<S, T>`](crate::search::Column)         | doc → value                   | sort keys, shown fields         |
| [`Link<C, P>`](crate::search::Link)             | docs of one space ↔ another   | filter on tracks, show albums   |

Reading them:

|                                    |                                                                             |
| ---------------------------------- | --------------------------------------------------------------------------- |
| [`Bitmap<S>`](crate::search::Bitmap)       | a set of docs: what every index gives, with `and`, `or`, `and_not`          |
| [`DocSet<S>`](crate::search::DocSet)       | a set read in order without being built: a posting list, a lazy combination |
| [`Collector<S>`](crate::search::Collector) | what to keep of the docs that fit: a count, a page, a facet                 |
| [`Scorer<S>`](crate::search::Scorer)       | a score per doc, for ranking                                                |

`S` is the doc space: a type of yours that only names it. A bitmap of
albums and a column of tracks do not fit together, and the compiler
says so.

# A doc space

Indexes are fast when a row is a small number: a set of rows is then a
bitmap and a field of every row an array. [`Docs`](crate::search::Docs) gives
each key of a keyed stream such a number, a [`Doc<S>`](crate::search::Doc),
for as long as the key is present, and hands a removed key's number to
a later one, so the numbers stay as dense as the rows ever were.

The view is the stream it was defined from with each row under its
doc: `(doc, (key, value))`. Every index of the space is defined from
that, with a function saying what to take from a row. There is one
numbering however many indexes, and no index can disagree with it.

```rust
use bogkit::{Declare, Id, Schema, Table, search::{collect, Column, Count, Docs, RangeIndex, SetIndex, TopBy}};
use bogkit::Codec;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Codec)]
struct Album {
    title: String,
    year: u32,
    genres: Vec<String>,
    price: u32,
}

/// The doc space: only a name.
struct Albums;

type Row = (Id<Album>, Album);

#[derive(Schema)]
struct Shop {
    albums: Table<Id<Album>, Album>,
    #[view]
    docs: Docs<Albums, Id<Album>, Album>,
    #[view]
    genre: SetIndex<Albums, String>,
    #[view]
    year: RangeIndex<Albums, u32>,
    #[view]
    price: Column<Albums, u32>,
    #[view]
    title: Column<Albums, String>,
}

impl Declare for Shop {
    fn declare(b: &mut ShopBuilder) {
        b.docs.define(&b.albums);
        b.genre.define_ranked(&*b.docs, |(_, a): &Row| a.genres.clone());
        b.year.define(&*b.docs, |(_, a): &Row| [a.year]);
        b.price.define(&*b.docs, |(_, a): &Row| Some(a.price));
        b.title.define(&*b.docs, |(_, a): &Row| Some(a.title.clone()));
    }
}

let db = Shop::memory().build()?;
let album = |title: &str, year, genres: &[&str], price| Album {
    title: title.into(),
    year,
    genres: genres.iter().map(|g| g.to_string()).collect(),
    price,
};
let ids = db.write(|tx| {
    tx.albums.insert_all([
        album("Blue Train", 1958, &["jazz", "hard bop"], 24),
        album("Kind of Blue", 1959, &["jazz", "modal"], 30),
        album("Pet Sounds", 1966, &["pop"], 22),
        album("A Love Supreme", 1965, &["jazz", "modal"], 28),
        album("Revolver", 1966, &["pop", "rock"], 26),
    ])
})?;

db.read(|r| -> bogkit::Result<()> {
    // a filter is a bitmap; filters combine by set algebra
    let jazz = r.genre.get(&"jazz".to_string())?;
    let sixties = r.year.range(1960..1970)?;
    let fit = jazz.and(&sixties);
    assert_eq!(fit.len(), 1);

    // "not" is taken against the live docs
    let not_jazz = r.docs.live()?.and_not(&jazz);
    assert_eq!(not_jazz.len(), 2);

    // a page: the two cheapest jazz albums, and how many there are,
    // in one pass, keeping two rows however many fit
    let (page, total) = collect(&jazz, (TopBy::asc(r.price.cursor(), 2), Count::new()))?;
    assert_eq!(total, 3);
    let mut keys = r.docs.keys().cursor();
    let mut titles = r.title.cursor();
    let mut shown = Vec::new();
    for (doc, price) in page {
        let id = *keys.get(doc)?.expect("a live doc has its key");
        shown.push((id, titles.get(doc)?.cloned(), price));
    }
    assert_eq!(
        shown,
        [
            (ids[0], Some("Blue Train".to_string()), Some(24)),
            (ids[3], Some("A Love Supreme".to_string()), Some(28)),
        ]
    );

    // facets: what the sidebar shows beside a result
    let pop_or_jazz = r.genre.any([&"pop".to_string(), &"jazz".to_string()])?;
    let from_1960 = pop_or_jazz.and(&r.year.range(1960..)?);
    assert_eq!(
        r.genre.top_in(2, &from_1960)?,
        [("pop".to_string(), 2), ("jazz".to_string(), 1)]
    );
    Ok(())
})?;
# Ok::<(), bogkit::Error>(())
```

Numbers are internal. A rebuild gives them out afresh and a removed
row's number goes to another, so a `Doc` is never stored in a table of
yours, sent to a client or kept between reads: results leave as keys,
through [`DocsRead::keys`](crate::search::DocsRead::keys).

# Filters

A [`SetIndex`](crate::search::SetIndex) keeps, for each value, the docs having
it. The function you define it with gives a row's values: one, several
(tags), or none. A doc is in a value's set once however often its row
names the value.

| read            | gives                                           |
| --------------- | ----------------------------------------------- |
| `get(&v)`       | the docs having `v`                             |
| `any([&a, &b])` | the docs having any of them                     |
| `range(lo..hi)` | the docs having a value in the range            |
| `len(&v)`       | how many docs have `v`, without reading the set |
| `values(range)` | the values there are, with their sizes          |

A set is a compressed bitmap kept in chunks of 65536 docs. A change
rewrites the chunk the doc is in; a read shares the store's decoded
chunks, so the filters every request uses are decoded once per process
and not once per request. Intersecting two sets costs their chunks, not
their members.

For values that sort usefully, the same index is a
[`RangeIndex`](crate::search::RangeIndex): `range` unions the sets of the
values between two bounds. It keeps one set per distinct value, so
index years, whole prices or a date's day, and round a continuous
measure to a bucket first. A string index read over a range is a
prefix filter: `range("blu".to_string().."blv".to_string())`.

# Combining

Every index gives a [`Bitmap`](crate::search::Bitmap), and bitmaps combine
with `and`, `or`, `and_not` and [`Bitmap::union`](crate::search::Bitmap::union)
into bitmaps. That is the whole of a filter query: intersect what the
conditions give, smallest first if there are many.

Some sets are better not built. A common word's posting list, or the
union of a hundred values, of which the query wants the first twenty
docs that also pass a narrow filter. Those are read as a
[`DocSet`](crate::search::DocSet): anything that can seek to the next doc at
or after a number. [`Bitmap::docs`](crate::search::Bitmap::docs) is one, so is
a text index's cursor over a term, and so are the lazy
[`and`](crate::search::DocSet::and), [`or`](crate::search::DocSet::or) and
[`and_not`](crate::search::DocSet::and_not) of any two. An intersection of
several ([`AndAll`](crate::search::AndAll)) is led by the one it estimates
smallest. A source of docs of your own takes part by implementing the
trait's two methods.

# Sort, and a page

A [`Column`](crate::search::Column) keeps a value per doc in blocks of
consecutive docs. Reading a doc's value is an index into a decoded
block the store shares, where reading it from the table would decode
the whole row; a [cursor](crate::search::ColumnRead::cursor) holds the block
it last read, so the values of docs in order cost one read per 1024.

Keep a column for each field a query sorts by, and for the fields a
result row shows if rows are large. Then a page is a
[`Collector`](crate::search::Collector) run over the docs that fit:

| collector                                                                     | gives                                          |
| ----------------------------------------------------------------------------- | ---------------------------------------------- |
| [`TopBy::asc`](crate::search::TopBy::asc), [`desc`](crate::search::TopBy::desc), `.offset(n)` | a page ordered by a column                     |
| [`Count`](crate::search::Count)                                                       | how many fit                                   |
| [`Facet`](crate::search::Facet)                                                       | counts of a column's values among them         |
| [`Span`](crate::search::Span)                                                         | a column's least and greatest value among them |
| [`All`](crate::search::All)                                                           | the docs themselves                            |
| [`TopScored`](crate::search::TopScored)                                               | the best by a [`Scorer`](crate::search::Scorer)        |

[`collect`](crate::search::collect) takes a tuple of collectors and runs them
in one pass. `TopBy` keeps `offset + limit` entries however many docs
fit, so the hundredth page costs more than the first but neither sorts
the result. Docs without a value come last in either direction, and
equal values are in doc order, which is stable between reads but not
across a rebuild: add a tie-breaking field to the column's value if
the order must be reproducible.

# Facets

Counts of a field's values among the docs that fit. Two ways, by which
is smaller:

- Set by set: [`counts_in`](crate::search::SetIndexRead::counts_in) intersects
  each value's set with the result and counts, without visiting a doc.
  Right when the result is large and the values few.
  [`top_in`](crate::search::SetIndexRead::top_in) does the same for the `n`
  most common values of an index with many, trying values from the
  largest set down and stopping when no smaller one could place; it
  needs the index defined with
  [`define_ranked`](crate::search::SetSlot::define_ranked).
- Doc by doc: the [`Facet`](crate::search::Facet) collector reads a column for
  each doc that fits and tallies. Right when the result is small, and
  it shares the pass with the page and the count.

The usual sidebar counts each facet against the result of every
_other_ filter, so that choosing a value does not empty its own list:
keep each condition's bitmap, and for each facet intersect the others.

# Text

A [`TextIndex`](crate::search::TextIndex) is postings over the same docs: for
each term, the docs containing it and how often, with each doc's
length, which is what BM25 needs. Its tokenizer is a type parameter.
Being in the doc space is the point: a word is one more filter, and a
ranking can be taken within any other.

```rust
use bogkit::{Declare, Id, Schema, Table, search::{top_scored, Bm25, DocSet, Docs, SetIndex, TextIndex}};
use bogkit::Codec;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Codec)]
struct Album {
    title: String,
    notes: String,
    in_stock: bool,
}

struct Albums;
type Row = (Id<Album>, Album);

#[derive(Schema)]
struct Shop {
    albums: Table<Id<Album>, Album>,
    #[view]
    docs: Docs<Albums, Id<Album>, Album>,
    #[view]
    text: TextIndex<Albums>,
    #[view]
    in_stock: SetIndex<Albums, bool>,
}

impl Declare for Shop {
    fn declare(b: &mut ShopBuilder) {
        b.docs.define(&b.albums);
        b.text
            .define(&*b.docs, |(_, a): &Row| format!("{} {}", a.title, a.notes));
        b.in_stock.define(&*b.docs, |(_, a): &Row| [a.in_stock]);
    }
}

let db = Shop::memory().build()?;
let album = |title: &str, notes: &str, in_stock| Album {
    title: title.into(),
    notes: notes.into(),
    in_stock,
};
let ids = db.write(|tx| {
    tx.albums.insert_all([
        album("Blue Train", "hard bop, a Blue Note classic", false),
        album("Kind of Blue", "modal jazz", true),
        album("Giant Steps", "sheets of sound", true),
    ])
})?;

db.read(|r| -> bogkit::Result<()> {
    let in_stock = r.in_stock.get(&true)?;

    // a word as a filter, beside any other
    let blue = r.text.matching("blue")?;
    assert_eq!(blue.and(&in_stock).len(), 1);
    // as-you-type: every term starting so
    assert_eq!(r.text.prefix("blu")?.len(), 2);

    // ranked, among the docs of a filter
    let hits = r.text.search_in("blue", 10, &in_stock)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(r.docs.key(hits[0].0)?, Some(ids[1]));
    // unfiltered, "blue" twice beats once
    let hits = r.text.search("blue", 10)?;
    assert_eq!(r.docs.key(hits[0].0)?, Some(ids[0]));

    // the same from the parts: a term read as a doc set, never built,
    // within a filter, scored by BM25
    let set = r.text.cursor("blue")?.and(&in_stock);
    let best = top_scored(set, r.text.scorer("blue", Bm25::default())?, 10)?;
    assert_eq!(best.len(), 1);
    Ok(())
})?;
# Ok::<(), bogkit::Error>(())
```

| read | gives |
|---|---|
| `term(t)`, `prefix(p)` | the docs with the term, or with any term starting so |
| `matching(q)`, `matching_any(q)` | the docs with every term of a query, or any |
| `cursor(t)` | a term's docs as a [`DocSet`](crate::search::DocSet), read as sought |
| `search(q, k)` | the `k` best by BM25 |
| `search_in(q, k, &filter)` | the `k` best among a filter's docs |
| `scorer(q, params)` | BM25 as a [`Scorer`](crate::search::Scorer), for [`top_scored`](crate::search::top_scored) over any doc set |
| `complete(p, k)`, `terms_with_prefix(p)`, `doc_frequency(t)` | the term dictionary |

Ranked reads skip what cannot place: postings carry, per block, the
most a doc in it could score, and a block that cannot reach the `k`th
best score so far is passed over unread.

[`SearchView`](crate::SearchView) is these two views, `Docs` and
`TextIndex`, behind one field, answering in your keys.

# Two granularities

Filter on tracks, show albums. Two doc spaces, and a
[`Link`](crate::search::Link) between them defined from `(child doc, parent
doc)` pairs: [`up`](crate::search::LinkRead::up) takes a set of children to
the set of their parents, [`down`](crate::search::LinkRead::down) the other
way.

```rust
use bogkit::{Declare, Id, Schema, Table, search::{Doc, Docs, Link, SetIndex}};
use bogkit::Codec;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Codec)]
struct Album {
    title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Codec)]
struct Track {
    album: Id<Album>,
    key: String,
    bpm: u32,
}

struct Albums;
struct Tracks;

#[derive(Schema)]
struct Shop {
    albums: Table<Id<Album>, Album>,
    tracks: Table<Id<Track>, Track>,
    #[view]
    album_docs: Docs<Albums, Id<Album>, Album>,
    #[view]
    track_docs: Docs<Tracks, Id<Track>, Track>,
    #[view]
    key: SetIndex<Tracks, String>,
    #[view]
    bpm: SetIndex<Tracks, u32>,
    #[view]
    on: Link<Tracks, Albums>,
}

impl Declare for Shop {
    fn declare(b: &mut ShopBuilder) {
        b.album_docs.define(&b.albums);
        b.track_docs.define(&b.tracks);
        b.key.define(&*b.track_docs, |(_, t): &(Id<Track>, Track)| [t.key.clone()]);
        b.bpm.define(&*b.track_docs, |(_, t): &(Id<Track>, Track)| [t.bpm]);
        // each track's doc under its album's key, joined to the album's doc
        let pairs = b
            .track_docs
            .entries()
            .key_by(|(_, (_, track))| track.album)
            .map(|(doc, _)| *doc)
            .with(b.album_docs.by_key(), |_, track, album| (*track, *album))
            .values()
            .key_by(|(track, _)| *track)
            .map(|(_, album)| *album);
        b.on.define(&pairs);
    }
}

let db = Shop::memory().build()?;
let (a, b) = db.write(|tx| {
    let a = tx.albums.insert(Album { title: "A".into() })?;
    let b = tx.albums.insert(Album { title: "B".into() })?;
    let track = |album, key: &str, bpm| Track { album, key: key.into(), bpm };
    tx.tracks.insert_all([
        track(a, "Am", 120),
        track(a, "C", 90),
        track(b, "Am", 90),
        track(b, "C", 120),
    ])?;
    Ok((a, b))
})?;

db.read(|r| -> bogkit::Result<()> {
    // both conditions of one track: only album A has an Am track at 120
    let tracks = r.key.get(&"Am".to_string())?.and(&r.bpm.get(&120)?);
    let albums = r.on.up(&tracks)?;
    let found: Vec<Doc<Albums>> = albums.iter().collect();
    assert_eq!(found, [r.album_docs.doc(&a)?.unwrap()]);
    assert!(!albums.contains(r.album_docs.doc(&b)?.unwrap()));
    Ok(())
})?;
# Ok::<(), bogkit::Error>(())
```

Indexing the tracks' fields on the album instead would lose that: each
album above has an Am track and a track at 120. Where a condition is
single, indexing a child's field in the parent space remains a fine
shortcut, and is an ordinary `SetIndex` there.

`up` reads one list per child, so it costs the size of the child set;
intersect before going up. A facet counted across the link, "albums
per key, given this track filter", is `up(fit.and(&key_set)).len()`
for each key: exact, and an `up` per value. Counting in the parent
space against `up(fit)` is cheaper and right where the facet is a
field of the parent.

# What each part keeps

| part        | keeps                                                                                                              |
| ----------- | ------------------------------------------------------------------------------------------------------------------ |
| `Docs`      | key → doc, the keys as a column, the live docs as a bitmap, the freed numbers                                      |
| `SetIndex`  | a bitmap chunk per value and 65536 docs; a size and chunk list per value; with `define_ranked`, the values by size |
| `Column`    | a block per 1024 docs                                                                                              |
| `TextIndex` | a posting per term and doc, a count per term, a length per doc                                                     |
| `Link`      | the pairs; each child's parents as a column; each parent's children as a set index                                 |

A changed row costs each index a rewrite of the chunk or block its doc
is in: a few kilobytes at most, whatever the index's size. That is the
trade against a plain [`GroupView`](crate::GroupView), which writes
one small row per change and reads one row per member: these write
more per change and read a set at the cost of its chunks.
