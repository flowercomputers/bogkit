//! Constraints as operators: [`Check`] over a register's changes,
//! [`CheckRows`] and [`Reject`] over rows. A violation fails the
//! transaction.

use std::{error::Error as StdError, marker::PhantomData, sync::Arc};

use crate::{
    dataflow::{Bag, Nary, Register},
    store::merge::Merge,
    store::txn::WriteTx,
};

/// The error a constraint refuses a transaction with, shared.
pub type Refusal = Arc<dyn StdError + Send + Sync>;

/// Rejects the tx when a value its input view is left holding fails
/// `check`. Only the values an epoch ends with are checked, so a tx that
/// passes through a bad state and recovers within itself is accepted.
///
/// A rebuild of derived state is not checked: it replays rows that were
/// accepted when written, in chunks whose intermediate states they may
/// never have passed through.
pub struct Check<K, M: Merge>(Box<dyn Fn(&K, &M::Value) -> Result<(), Refusal> + Send>);

impl<K, M: Merge> Check<K, M> {
    pub fn new<E>(check: impl Fn(&K, &M::Value) -> Result<(), E> + Send + 'static) -> Self
    where
        E: StdError + Send + Sync + 'static,
    {
        Self::shared(move |k, v| check(k, v).map_err(|e| Arc::new(e) as Refusal))
    }

    /// [`new`](Self::new), with `check`'s error already shared: it
    /// refuses the transaction as it is, not wrapped again.
    pub fn shared(check: impl Fn(&K, &M::Value) -> Result<(), Refusal> + Send + 'static) -> Self {
        Check(Box::new(check))
    }
}

impl<K, M> Nary for Check<K, M>
where
    K: Ord + Send + 'static,
    M: Merge + Send,
    M::Value: Send,
    M::Diff: Send,
{
    type Takes = Register<K, M>;
    type Gives = Bag<()>;
    type State = ();

    fn state(&self) {}

    fn eval(&mut self, tx: &mut WriteTx, batches: &[&Register<K, M>], _out: &mut Bag<()>) {
        if tx.rebuilding() {
            return;
        }
        for b in batches {
            for (k, change) in b.iter() {
                if let Some(v) = change.new_value()
                    && let Err(e) = (self.0)(k, v)
                {
                    tx.reject_with(e);
                    return;
                }
            }
        }
    }
}

/// [`Check`] over rows: rejects the tx when a row that arrives, at a
/// positive multiplicity, fails `check`. A rebuild is not checked.
pub struct CheckRows<T>(Box<dyn Fn(&T) -> Result<(), Refusal> + Send>);

impl<T> CheckRows<T> {
    pub fn new<E>(check: impl Fn(&T) -> Result<(), E> + Send + 'static) -> Self
    where
        E: StdError + Send + Sync + 'static,
    {
        Self::shared(move |t| check(t).map_err(|e| Arc::new(e) as Refusal))
    }

    /// [`new`](Self::new), with `check`'s error already shared.
    pub fn shared(check: impl Fn(&T) -> Result<(), Refusal> + Send + 'static) -> Self {
        CheckRows(Box::new(check))
    }
}

impl<T: Ord + Send + 'static> Nary for CheckRows<T> {
    type Takes = Bag<T>;
    type Gives = Bag<()>;
    type State = ();

    fn state(&self) {}

    fn eval(&mut self, tx: &mut WriteTx, batches: &[&Bag<T>], _: &mut Bag<()>) {
        if tx.rebuilding() {
            return;
        }
        for b in batches {
            for (t, d) in b.diffs() {
                if d > 0
                    && let Err(e) = (self.0)(t)
                {
                    tx.reject_with(e);
                    return;
                }
            }
        }
    }
}

/// Rejects the tx when a row reaches it at a positive multiplicity, with
/// the error `error` makes of the row. Put it after an operator whose
/// output is violations, such as [`ForeignKey`](super::ForeignKey).
///
/// A rebuild of derived state is not rejected: its chunks can hold
/// states the rows never passed through, such as a child before its
/// parent.
pub struct Reject<T, F>(F, PhantomData<fn() -> T>);

impl<T, F> Reject<T, F> {
    pub fn new(error: F) -> Self {
        Reject(error, PhantomData)
    }
}

impl<T, F, E> Nary for Reject<T, F>
where
    T: Ord + Send + 'static,
    F: Fn(&T) -> E + Send,
    E: StdError + Send + Sync + 'static,
{
    type Takes = Bag<T>;
    type Gives = Bag<()>;
    type State = ();
    fn state(&self) {}
    fn eval(&mut self, tx: &mut WriteTx, batches: &[&Bag<T>], _: &mut Bag<()>) {
        if tx.rebuilding() {
            return;
        }
        for b in batches {
            if let Some((t, _)) = b.diffs().find(|(_, d)| *d > 0) {
                tx.reject((self.0)(t));
                return;
            }
        }
    }
}
