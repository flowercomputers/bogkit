//! The schema layer: the source and view kinds, their faces, and the
//! database a schema opens as. Exported from the crate root.

#![allow(clippy::type_complexity)]

use std::{
    marker::PhantomData,
    ops::{Deref, DerefMut},
    ptr::NonNull,
};

use crate::{database::DbTx, store::Snapshot};

mod changes;
mod db;
pub(crate) mod read;
pub(crate) mod source;
pub(crate) mod subscribe;
pub(crate) mod view;

pub use changes::*;
pub use db::*;
pub use read::*;
pub use source::*;

pub use crate::rejected::Rejected;
pub use crate::stream::*;
pub use subscribe::*;
pub use view::*;

pub use crate::dataflow::Delta;
pub use crate::id::Id;
pub use crate::source::Retain;

#[cfg(feature = "derive")]
pub use bogkit_derive::{Codec, Schema};

/// A write transaction, shared by the write facades of one
/// transaction: a `RefCell` over a borrowed [`DbTx`], covariant in its
/// lifetime so a facade can name one lifetime for both.
#[doc(hidden)]
pub struct TxCell<'a> {
    tx: NonNull<DbTx<'a>>,
    /// Outstanding borrows: `-1` while mutably borrowed.
    borrows: std::cell::Cell<isize>,
    _p: PhantomData<&'a ()>,
}

impl<'a> TxCell<'a> {
    fn new<'t: 'a>(tx: &'a mut DbTx<'t>) -> Self {
        TxCell {
            tx: NonNull::from(tx),
            borrows: std::cell::Cell::new(0),
            _p: PhantomData,
        }
    }

    pub(crate) fn borrow(&self) -> TxRef<'_, 'a> {
        let n = self.borrows.get();
        assert!(n >= 0, "transaction already borrowed mutably");
        self.borrows.set(n + 1);
        TxRef { cell: self }
    }

    pub(crate) fn borrow_mut(&self) -> TxRefMut<'_, 'a> {
        assert!(self.borrows.get() == 0, "transaction already borrowed");
        self.borrows.set(-1);
        TxRefMut { cell: self }
    }

    /// The epoch the transaction commits as.
    pub fn epoch(&self) -> u64 {
        self.borrow().epoch()
    }

    /// [`DbTx::attempt`], with `f` free to borrow the transaction.
    pub fn attempt<R>(&self, f: impl FnOnce() -> crate::Result<R>) -> crate::Result<R> {
        self.borrow_mut().savepoint();
        let r = f().and_then(|r| self.borrow_mut().run().map(|()| r));
        let mut tx = self.borrow_mut();
        match r {
            Ok(r) => {
                tx.release();
                Ok(r)
            }
            Err(e) => {
                tx.rollback()?;
                Err(e)
            }
        }
    }
}

pub(crate) struct TxRef<'c, 'a> {
    cell: &'c TxCell<'a>,
}

impl<'a> Deref for TxRef<'_, 'a> {
    type Target = DbTx<'a>;
    fn deref(&self) -> &DbTx<'a> {
        // the cell was made from an exclusive borrow of the tx that
        // outlives it, and the count says nobody holds it mutably
        unsafe { self.cell.tx.as_ref() }
    }
}

impl Drop for TxRef<'_, '_> {
    fn drop(&mut self) {
        self.cell.borrows.set(self.cell.borrows.get() - 1);
    }
}

pub(crate) struct TxRefMut<'c, 'a> {
    cell: &'c TxCell<'a>,
}

impl<'a> Deref for TxRefMut<'_, 'a> {
    type Target = DbTx<'a>;
    fn deref(&self) -> &DbTx<'a> {
        unsafe { self.cell.tx.as_ref() }
    }
}

impl<'a> DerefMut for TxRefMut<'_, 'a> {
    fn deref_mut(&mut self) -> &mut DbTx<'a> {
        // as above, and the count says this is the only borrow
        unsafe { &mut *self.cell.tx.as_ptr() }
    }
}

impl Drop for TxRefMut<'_, '_> {
    fn drop(&mut self) {
        self.cell.borrows.set(0);
    }
}

/// What a read facade reads from.
#[derive(Clone, Copy)]
pub enum At<'a> {
    /// A snapshot: committed state.
    Snapshot(&'a Snapshot<'a>),
    /// The committed state a transaction started from.
    Before(&'a TxCell<'a>),
    /// A transaction, with its own writes: the graph runs before each
    /// read, so derived state reflects them.
    During(&'a TxCell<'a>),
}

/// A struct of sources, `#[view]` fields and `#[schema]` fields nesting
/// other schemas. Derived, never hand-written; the application's half is
/// [`Declare`].
pub trait Schema: Sized + 'static {
    /// Every field's handle: keyspace ids, constraints and readers.
    #[doc(hidden)]
    type Handles: Send + Sync + 'static;
    /// One stream head per source, one slot per view, one nested
    /// builder per `#[schema]` field.
    type Builder;
    /// The write side: a write facade per source, a read facade per
    /// view that sees the transaction's own writes.
    type Write<'a>;
    /// Every field's read facade, bound to one snapshot or transaction.
    type Read<'a>;
    /// One commit's changes to every source; see [`ChangeSet`].
    type Changes: ChangeSet + Clone + Send + 'static;
    #[doc(hidden)]
    type Feed: CommitFeed<Changes = Self::Changes> + Send + 'static;

    /// Open every field under `prefix` (`""` at the root, `"ledger."`
    /// for a nested schema).
    #[doc(hidden)]
    fn open(prefix: &str, build: &Shared) -> Self::Builder;

    /// Run every nested schema's [`Declare::declare`], depth first, so
    /// the root may build on nested views.
    #[doc(hidden)]
    fn declare_nested(b: &mut Self::Builder);

    /// The handles, once `declare` has run over the builder.
    #[doc(hidden)]
    fn finish(b: Self::Builder) -> Self::Handles;

    #[doc(hidden)]
    fn write<'a>(h: &'a Self::Handles, tx: &'a TxCell<'a>) -> Self::Write<'a>;

    #[doc(hidden)]
    fn read<'a>(h: &'a Self::Handles, at: At<'a>) -> Self::Read<'a>;

    /// Follow every source from the state `read` reads.
    #[doc(hidden)]
    fn feed(read: &Self::Read<'_>) -> Self::Feed;

    /// Write `changes` to the sources.
    #[doc(hidden)]
    fn apply(write: &Self::Write<'_>, changes: &Self::Changes) -> crate::Result<()>;

    /// The write facade's `attempt`, for code generic over the schema.
    fn attempt<'a, T>(
        write: &mut Self::Write<'a>,
        f: impl FnOnce(&mut Self::Write<'a>) -> crate::Result<T>,
    ) -> crate::Result<T>;
}

/// The application's half: constraints and view definitions over the
/// builder the derive generated.
pub trait Declare: Schema {
    fn declare(b: &mut Self::Builder);
}

/// Implemented by the derive to mark a schema struct's fields as used:
/// the struct is a declaration and is never instantiated, which would
/// otherwise trip `dead_code` on every field.
#[doc(hidden)]
pub trait Fields {
    fn __touch(&self);
}
