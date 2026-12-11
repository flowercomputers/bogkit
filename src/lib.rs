//! An embedded, incrementally maintained database.
//!
//! Applications write base tables; a dataflow graph keeps derived state
//! (sums, joins, indexes, aggregates, constraint checks) up to date with
//! every commit, and stores it beside the tables.
//!
//! The [`schema`] module is the front door: declare sources and views as
//! the fields of one struct, define the views as dataflow over typed
//! streams, and write and read through the struct's generated faces.
//! [`guide::operators`] lists every combinator with what it keeps and
//! has recipes for counts, joins and top-k; [`guide::operating`] covers
//! running a store: schema changes, memory, checkpoints, async;
//! [`guide::search`] builds a search engine from the parts in [`search`].
//!
//! - [`schema`]: sources and views as one struct, with the write and
//!   read sides derived, and the database ([`Db`]) it opens as.
//! - [`stream`]: the typed stream kinds views are declared over, and
//!   their combinators.
//! - [`constraints`] and [`search`]: domains built on the two.
//! - [`tick`]: writes batched into one commit per tick.
//! - [`codec`]: how keys and values are encoded, for types that do not
//!   derive it.
//!
//! The storage engine, the dataflow runtime and the operators are the
//! `bogkit-core` crate, which this one builds on and does not export.

#![allow(clippy::type_complexity)]

// The engine, by the names this crate's modules know it under. Private:
// nothing of `bogkit-core` is exported but what is named below.
use bogkit_core::{database, dataflow, hash, id, ops, rejected, source, store};

pub use bogkit_core::{
    DurabilityPolicy, KeyspaceTotals, MemoryStats, ReadStats, RunTotals, Snapshot, StoreOptions,
    TableStats,
};

pub mod error {
    //! [`Error`], and the [`Result`] every fallible call returns.
    pub use bogkit_core::error::{Error, Result};
}
pub use error::{Error, Result};

pub mod codec {
    //! How keys and values are encoded. Derive [`Codec`](crate::schema::Codec)
    //! where you can; implement these by hand for a type that must read
    //! more than one shape.
    pub use bogkit_core::store::codec::{
        Codec, DecodeError, Layout, LayoutHash, OrderedCodec, ResidentSize, Result, Trust,
        decode_all, decode_all_in, decode_all_ordered, decode_all_ordered_in, heap_size,
    };
}

pub mod stream;

pub mod schema;
pub use schema::*;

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

pub mod tick;
