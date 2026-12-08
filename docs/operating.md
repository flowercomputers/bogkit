Notes for running bogkit under an application: what a write costs, when
state is rebuilt, where memory goes, and what to watch.

# One writer, any number of readers

[`Db::write`](crate::Db::write) takes the store's one writer lock, runs
your closure, runs the graph over what it wrote, and commits. A second
write waits for the first. Reads never wait: each
[`Db::read`](crate::Db::read) takes a snapshot of the last commit and
reads that, whatever is being written meanwhile.

So a write's latency is its own work plus the views it touches, and it
is paid by every writer queued behind it. Keep transactions to what
must commit together, and see [`tick`](crate::tick) for gathering many
small writes into one commit.

A snapshot holds the memory of the version it reads until it is
dropped. One kept for minutes while writes continue shows up as
`pinned_bytes` in [`MemoryStats`](crate::MemoryStats).

# In async code

Every call here is synchronous. A write may wait for the writer lock
and, depending on the [`DurabilityPolicy`](crate::DurabilityPolicy),
for the disk. A read may read a block from disk. On an async runtime,
run them where blocking is allowed: under tokio that is
`tokio::task::block_in_place` or `spawn_blocking`. Reads served from
memory are quick enough that many applications call them inline and
move only writes; measure before deciding.

Commit hooks ([`commit_hook`](crate::DbBuilder::commit_hook),
[`on_changes`](crate::DbBuilder::on_changes)) run on the committing
thread, before `write` returns. Hand their work to a channel.

# Writing a row that has not changed

An upsert of the value a row already has does no work downstream: the
graph compares old with new and passes nothing on. No view changes and
no subscriber hears of it.

```rust
use bogkit::schema::{Declare, MapView, Schema, Table};

#[derive(Schema)]
struct Names {
    people: Table<u32, String>,
    #[view]
    lengths: MapView<u32, u64>,
}

impl Declare for Names {
    fn declare(b: &mut NamesBuilder) {
        b.lengths.define(&b.people.map(|name| name.len() as u64));
    }
}

let db = Names::memory().build()?;
db.write(|tx| tx.people.upsert(1, "ann".into()))?;
let changes = db.read(|r| r.lengths.subscribe());
db.write(|tx| tx.people.upsert(1, "ann".into()))?;
assert!(changes.try_recv().unwrap().is_none());
# Ok::<(), bogkit::Error>(())
```

The row is still written to the log. A sync that rewrites a large
table every round saves that by reading first and writing only what
differs, or by using [`update`](crate::TableWrite::update), which
compares for you. Neither is needed for correctness or to spare the
views.

# Checkpoints

Do not call [`checkpoint`](crate::Db::checkpoint) as a matter of
routine. The store checkpoints by itself, in the background, once the
log reaches `wal_limit` or the data held in memory reaches
`memtable_limit`, and compacts the tables that result.
[`close`](crate::Db::close) checkpoints on the way out.

A checkpoint after every small write makes a small table each time,
which then has to be compacted away. Call it by hand only when you want
the log short at a moment you choose: before copying the directory, or
before a restart you want to be quick, since opening replays the log.

Whether a commit survives a crash is the
[`DurabilityPolicy`](crate::DurabilityPolicy)'s business, not the
checkpoint's.

# Changing the schema

What happens at the next open, by what changed:

| change | at open |
|---|---|
| a view's definition: an operator added, removed or reordered | every view is rebuilt from the sources |
| only the body of a closure | **nothing**, until you bump [`version`](crate::DbBuilder::version) |
| a view added or removed | every view is rebuilt; a removed one is dropped |
| a source added | it starts empty; every view is rebuilt |
| a source removed | its rows are dropped, and every view is rebuilt |
| a source renamed | its rows are dropped and the new name starts empty |
| a view renamed | every view is rebuilt, this one under its new name |
| a stored type's shape | the open fails with [`KeyspaceLayout`](crate::Error::KeyspaceLayout) |

Three of those deserve care.

**Closure bodies are invisible.** The graph is identified by its
shape, not by what its closures compute. Change `|t| t.amount` to
`|t| t.amount * 2` and the stored view still holds the old answers for
old rows. Bump `version` whenever a closure's meaning changes.

**Renaming a source removes it.** Sources and views are stored under
their field names. Renaming the field `users` to `people` drops every
row of `users` and opens an empty `people`. (A renamed view only costs
the rebuild: it is computed again from the sources.) To make a missing source an error
instead of a deletion, open with
[`keep_unregistered`](crate::DbBuilder::keep_unregistered): a
deployment that has just renamed or lost a field then fails to start,
with [`UnknownKeyspace`](crate::Error::UnknownKeyspace), and the data
is untouched. To rename for real, add the new field, copy the rows
across in a transaction, and remove the old field in a later release.

**A type's shape is checked.** A key or value type whose fields
changed no longer decodes the rows written under it, and the open
refuses. Where the old rows do still decode (a variant appended to an
enum, a hand-written codec that reads both forms), open once with
[`adopt_layouts`](crate::DbBuilder::adopt_layouts). Otherwise write
the new shape to a new field and copy.

A rebuild runs before `build` returns, in transactions sized to fit
`tx_memory_limit`, so it needs no more memory than ordinary writes. Its
time is the time to push every source row through every view. Nothing
reads the store until it is done.

# Memory

Set one number,
[`memory_budget`](crate::StoreOptions::memory_budget), and the limits
that were left at their defaults become shares of it: the block cache,
the data held in memory before a checkpoint, the size a transaction
may reach. It is a plan, not a ceiling. Hold
[`MemoryStats::total`](crate::MemoryStats::total) against it to see
how the plan is going.

A transaction that writes more than `tx_memory_limit` fails with
[`OutOfMemory`](crate::Error::OutOfMemory) and commits nothing. What
counts is what it writes in all, views included: one source row that
becomes two hundred view rows counts two hundred and one times. Load
in batches sized by what the rows turn into, not by how many there are.

# Wide rows and values that change often

A join writes its output again whenever either side changes. Join a
value that changes every minute into a wide document, and every such
document, and every view built from them, is rewritten every minute.

Keep the fast-changing value in its own table or view and read both
at request time: two lookups in one [`read`](crate::Db::read) see the
same snapshot. Join where the joined result is what you query by, not
merely what you display.

The same goes for aggregating before joining. A count per album joined
to the album's title is one row per album when a title changes; the
titles joined to every order and then counted is one row per order.

# Seeing what reads cost

[`Store::stats`](crate::store::Shared::stats) says where memory is.
[`Store::read_stats`](crate::store::Shared::read_stats) says what reads
have done since the store opened:

- `cache_hits` and `cache_misses`: block reads served from memory, and
  from disk. Many misses with a full cache means the cache is smaller
  than what is being read.
- `cache_evictions`: blocks dropped to stay within `cache_size`.
- `table_probes` and `table_probe_misses`: point reads that searched a
  table's block, and those that found nothing there. Reads of keys that
  do not exist are the usual cause of the second.

Reach both through [`Db::store`](crate::Db::store).

# Text search

A [`SearchView`](crate::SearchView) indexes whole terms. The default
tokenizer lowercases and splits on anything that is not a letter or a
digit, so `"Hi-Fi"` is the terms `hi` and `fi`.

- [`search`](crate::search::SearchRead::search) ranks documents holding
  any term of the query.
- [`matching_all`](crate::search::SearchRead::matching_all) gives those
  holding every term.
- [`complete`](crate::search::SearchRead::complete) gives the terms
  that begin with a prefix, most common first.

Neither `search` nor `matching_all` matches part of a term: `"blu"`
does not find `"blue"`. For a search bar, complete the last word the
user is typing and search for the completions.

```rust
use bogkit::schema::{Declare, Schema, SearchView, Table};

#[derive(Schema)]
struct Library {
    titles: Table<u32, String>,
    #[view]
    search: SearchView<u32>,
}

impl Declare for Library {
    fn declare(b: &mut LibraryBuilder) {
        b.search.define(&*b.titles);
    }
}

let db = Library::memory().build()?;
db.write(|tx| {
    tx.titles.upsert(1, "Kind of Blue".into())?;
    tx.titles.upsert(2, "Blue Train".into())
})?;
db.read(|r| -> bogkit::Result<()> {
    assert_eq!(r.search.matching_all("blue train")?, [2]);
    assert_eq!(r.search.search("blue", 10)?.len(), 2);
    assert!(r.search.search("blu", 10)?.is_empty());
    // as the user types: finish the word, then search for it
    let words = r.search.complete("tra", 3)?;
    assert_eq!(words, [("train".to_string(), 1)]);
    assert_eq!(r.search.matching_all(&words[0].0)?, [2]);
    Ok(())
})?;
# Ok::<(), bogkit::Error>(())
```
