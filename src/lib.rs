//! An embedded, incrementally maintained database.
//!
//! Applications write base tables; a dataflow graph keeps derived state
//! (sums, joins, indexes, aggregates, constraint checks) up to date with
//! every commit, and stores it beside the tables.
//!
//! Declare sources and views as the fields of one struct, define the
//! views as dataflow over typed stream heads, and get a database whose
//! write and read sides mirror the struct.
//!
//! ```ignore
//! #[derive(Schema)]
//! struct Ledger {
//!     users: Table<Id<User>, User>,
//!     transfers: Events<Transfer>,
//!     #[view]
//!     balances: MapView<Id<User>, i64>,
//! }
//!
//! impl Declare for Ledger {
//!     fn declare(b: &mut LedgerBuilder) {
//!         b.transfers.reject(|t| t.amount == 0);
//!         b.transfers.foreign_key(&b.users, |t| t.from);
//!         let sent = b.transfers.key_by(|t| t.from).map(|t| -t.amount);
//!         let got = b.transfers.key_by(|t| t.to).map(|t| t.amount);
//!         b.balances.define(&sent.concat(&got).sum());
//!         b.balances.reject(|_, balance| *balance < 0);
//!     }
//! }
//!
//! let db = Ledger::memory().build()?;
//! db.write(|tx| tx.users.insert(User { .. }))?;
//! db.read(|r| r.balances.get(&id))?;
//! ```
//!
//! The derive is mechanical: it mirrors the struct's fields into a write
//! struct, a builder with one stream head or view slot per field, a
//! bundle of handles, and a read struct bound to one snapshot or
//! transaction. Everything with behaviour is ordinary code here: the
//! stream kinds and their combinators ([`Stream`](stream::Stream),
//! [`Keyed`](stream::Keyed), [`Grouped`](stream::Grouped)), the source kinds ([`Table`], [`Events`], [`Set`],
//! [`Cell`], [`Multiset`]), the view kinds ([`MapView`], [`GroupView`],
//! [`OrderedView`], [`ValueView`], [`SearchView`]), and the database
//! ([`Db`]).
//!
//! The combinators are listed, with recipes, in
//! [`guide::operators`].
//!
//! # How it maps onto the graph
//!
//! A source is a stored keyspace and a graph source node. A linear chain
//! of combinators (`map`, `filter`, `key_by`, ...) is one fused graph
//! node, built when something consumes it. A stateful combinator
//! (`sum`, `with`, `min`, ...) is a graph node with its own keyspaces,
//! named after the stream it was built from (`transfers.sum`), and reads
//! its inputs' state rather than copying it: a join of two tables keyed
//! alike stores nothing. A view adopts the keyspace of the operator it
//! was defined from where there is one, and otherwise keeps its own.
//!
//! Keyspaces are named by field path (`users`, `ledger.balances`) and
//! derived names; the name hashes to the keyspace id, so renaming a
//! field or a view rebuilds it and nothing else.
//!
//! # Order
//!
//! The graph is built in declaration order, so a view's head is usable
//! only after `define`: define a view before building on it. A view
//! that is never defined is an error at open.
//!
//! # Reads
//!
//! Every read returns a `Result`: tables on disk can fail to read.
//! Scans over a snapshot are lazy; inside a transaction they are
//! collected first. Combinator closures take their rows by reference,
//! since a row is borrowed from the batch it arrives in.
//!
//! # Constraints
//!
//! `reject` and `check` on a source run at write time, in the write
//! method, which returns the error. `foreign_key` and `unique` are
//! dataflow, and `reject`/`check` on a view run after the graph: a
//! violation fails the whole transaction. Every refusal arrives as
//! [`Error::Rejected`] carrying the constraint's
//! error, a [`Rejected`] for the predicate forms; recover it with
//! [`Error::rejected`](crate::Error::rejected). A write closure refuses
//! its own transaction the same way, with [`Error::reject`](crate::Error::reject).
//!
//! # Composition
//!
//! A `#[schema]` field nests another schema whole: its sources, views
//! and constraints, under its own [`Declare`] impl, with its keyspaces
//! named under the field (`ledger.users`). The nested `declare` runs
//! first, so the outer one can build on the nested views.
//!
//! # Where things are
//!
//! Everything a schema names is at the crate root: the source and view
//! kinds, their heads, slots and read and write faces, [`Db`], [`Id`],
//! [`Error`]. Beside it:
//!
//! - [`stream`]: the stream kinds views are defined over, and their
//!   combinators.
//! - [`search`]: the parts a search engine is built from.
//! - [`constraints`]: everything that can refuse a transaction.
//! - [`tick`]: writes batched into one commit per tick.
//! - [`codec`]: how keys and values are encoded, for types that do not
//!   derive it.
//! - [`guide`]: [`operators`](guide::operators) lists every combinator
//!   with what it keeps and has recipes for counts, joins and top-k;
//!   [`operating`](guide::operating) covers running a store;
//!   [`search`](guide::search) builds a search engine.
//!
//! The storage engine, the dataflow runtime and the operators are the
//! `bogkit-core` crate, which this one builds on and does not export.

#![allow(clippy::type_complexity)]

// The engine, by the names this crate's modules know it under. Private:
// nothing of `bogkit-core` is exported but what is named below.
use bogkit_core::{database, dataflow, error, hash, id, ops, rejected, source, store};

pub use bogkit_core::{
    DurabilityPolicy, Error, KeyspaceTotals, MemoryStats, ReadStats, Result, RunTotals, Snapshot,
    StoreOptions, TableStats,
};

pub mod codec {
    //! How keys and values are encoded. Derive [`Codec`](crate::Codec)
    //! where you can; implement these by hand for a type that must read
    //! more than one shape.
    pub use bogkit_core::store::codec::{
        Codec, DecodeError, Layout, LayoutHash, OrderedCodec, ResidentSize, Result, Trust,
        decode_all, decode_all_in, decode_all_ordered, decode_all_ordered_in, heap_size,
    };
}

pub mod stream;

mod schema;
pub use schema::{
    Cell, CellHead, CellRead, CellWrite, Change, ChangeSet, Closed, Commit, Db, DbBuilder, Declare,
    Delta, Events, EventsHead, EventsRead, EventsWrite, GroupRead, GroupSlot, GroupView, Id,
    MapRead, MapSlot, MapView, Multiset, MultisetHead, MultisetRead, MultisetWrite, OrderedRead,
    OrderedSlot, OrderedView, Read, Rejected, Retain, Schema, Seek, Set, SetHead, SetRead,
    SetWrite, Subscription, Table, TableHead, TableRead, TableWrite, ValueRead, ValueSlot,
    ValueView,
};

#[cfg(feature = "derive")]
pub use schema::Codec;

pub mod constraints;

/// Guides: pages of documentation with no items of their own.
pub mod guide {
    #[doc = include_str!("../docs/operators.md")]
    pub mod operators {}
    #[doc = include_str!("../docs/operating.md")]
    pub mod operating {}
    #[doc = include_str!("../docs/search.md")]
    pub mod search {}
}

pub mod search;
pub use search::preset::{SearchRead, SearchSlot, SearchView};

pub mod tick;

/// What the derives' output names and nothing else should.
#[doc(hidden)]
pub mod __private {
    pub use crate::schema::{
        At, ChangeSet, CommitFeed, DbBuilder, Declare, Fields, Invert, Schema, SourceDecl, Tap,
        TxCell, ViewDecl, first_epoch,
    };
    pub use crate::stream::build::Shared;
}
