//! The engine under `bogkit`: storage, the dataflow runtime, the
//! operators, the stored base relations and the transaction loop.
//!
//! Nothing here is a stable surface. Applications use `bogkit`, which
//! builds its schema layer on this crate and exports none of it but the
//! handful of types its own API speaks in.
//!
//! Bottom up:
//!
//! - [`store`]: the storage engine. A write-ahead log, immutable layers
//!   in memory folded in the background, and checkpoint tables on disk
//!   read through a block cache, so data can outgrow memory.
//!   [`Snapshot`]s read a consistent version in either direction, and
//!   [`store::subscribe`] follows a keyspace's committed changes. Keys and
//!   values are encoded with [`store::codec`]'s traits; a keyspace's values are
//!   whole ([`Mergeless`]) or, as a [`Tally`], amounts added without
//!   reading.
//! - [`dataflow`]: the runtime. The buffers that flow along a graph's
//!   edges, what an operator is, the graph ([`raw::OpDag`]), and the
//!   [state](dataflow::state) handles through which a node's children read its whole
//!   output rather than copy it.
//! - [`ops`]: the operators. [`Sum`](ops::Sum), [`Distinct`](ops::Distinct), [`IndexBy`](ops::IndexBy),
//!   [`Check`](ops::Check), the linear stages fused by
//!   [`FusedLinears`](dataflow::FusedLinears), joins,
//!   semijoins, reductions and foreign keys.
//! - [`source`] and [`raw::Db`]: stored base relations (tables, sets, cells,
//!   multisets, event logs with minted [`Id`]s and retention) and the
//!   transaction loop: [`raw::Db::write`] runs a transaction, then the graph
//!   over what it wrote, then commits. When the graph changes, opening
//!   rebuilds derived state from the tables.

#![allow(clippy::type_complexity)]

pub mod store;
pub use store::codec;
pub use store::{
    DurabilityPolicy, KeyspaceTotals, MemoryStats, ReadStats, RunTotals, Snapshot, Store,
    StoreBuilder, StoreOptions, TableStats,
    codec::OrderedCodec,
    merge::{Merge, Mergeless, Tally},
};

pub mod dataflow;

pub mod ops;

/// Everything needed to build graphs by hand: the dataflow runtime and
/// the operators, the [`source`] handles that write base keyspaces, and
/// [`raw::Db`] to drive it all.
pub mod raw {
    pub use crate::database::{Db, DbTx, ReplayGiven};
    pub use crate::dataflow::*;
    pub use crate::ops::*;
    pub use crate::source::*;
    pub use crate::store::{
        merge::Change,
        subscribe::{Closed, Delta as Committed, Subscription},
        txn::{Keyspace, KeyspaceId, WriteTx},
    };
}

pub mod source;

pub mod database;

pub mod hash;

pub mod error;
pub use error::{Error, Result};

pub mod id;
pub use id::Id;

pub mod rejected;
