//! Operators, one module per family:
//!
//! - [`Sum`], [`Distinct`], [`IndexBy`] and [`Check`], which need only
//!   their own keyspace.
//!
//! - [`linear`]: per-row operators over keyed rows, fused like the rest.
//! - [`Arrange`]: rows grouped by key, as a state other operators read;
//!   [`CountRows`]: just which rows are present.
//! - [`join`]: the inner join, reactive on both sides, and
//!   [`Joined`], the state of a same-key join against a
//!   register, computed on demand.
//! - [`semijoin`]: rows whose key the other side does (or does not) have.
//! - [`lookup`]: a foreign-key join that keeps the left key, storing only
//!   an index of the references, and [`SameKey`], the
//!   same on the key itself, storing nothing.
//! - [`aggregate`]: per-key reductions in data position (min, max, top-k,
//!   aggregate, and any other). Totals and counts are [`Sum`].
//! - [`foreign_key`]: references to keys the other side lacks, and
//!   [`Reject`] to refuse a tx that has any.
//! - [`DistinctRows`]: each keyed row once, its counts read by key.
//! - [`Materialize`]: a register's rows, kept as a register.
//! - [`Minus`] and [`Flatten`], small adapters.
//!
//! An operator that needs a parent's whole output reads the parent's
//! [state](crate::dataflow::state) instead of keeping a copy: a table, a register an
//! operator keeps, or an [`Arrange`] node, which several operators can
//! share. Build them with
//! [`OpDag::binary_with`](crate::dataflow::graph::OpDag::binary_with) and its
//! siblings, which hand them their parents' state handles.

pub mod aggregate;
mod arranged;
mod check;
mod concat;
pub mod distinct;
pub mod foreign_key;
mod index_by;
pub mod join;
pub mod linear;
pub mod lookup;
pub mod materialize;
pub mod semijoin;
mod sum;

pub use aggregate::{Aggregate, ReduceMany, Take};
pub use arranged::{Arrange, CountRows, Key};
pub use arranged::{Groups, arrange, dirty_keys_into, multiply, read_group};
pub use check::{Check, CheckRows, Refusal, Reject};
pub use concat::Minus;
pub use distinct::{Distinct, DistinctCounts, DistinctRows, Distinctly};
pub use foreign_key::ForeignKey;
pub use index_by::IndexBy;
pub use join::{Join, Joined};
pub use linear::{Explode, Filter, FilterMap, FlatMap, Flatten, Map, Negate};
pub use lookup::{Looked, Lookup, SameKey};
pub use materialize::Materialize;
pub use semijoin::Semijoin;
pub use sum::Sum;

#[cfg(test)]
mod node_tests;
#[cfg(test)]
mod tests;
