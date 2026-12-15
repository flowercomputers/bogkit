//! [`DynState`]: a node's state with its type erased, so the schema
//! layer's operators can read any parent through one type.

use std::sync::Arc;

use crate::{
    dataflow::state::{KeyedState, State, When, register_changes, register_rows},
    dataflow::{Bag, Delta, Register},
    error::Result,
    store::merge::Mergeless,
    store::txn::WriteTx,
};

use super::Data;

/// The object-safe part of [`State`].
pub(crate) trait StateObj<K, V>: Send + Sync {
    fn group(
        &self,
        tx: &mut WriteTx,
        key: &K,
        when: When,
        f: &mut dyn FnMut(&V, Delta) -> bool,
    ) -> Result<()>;
    fn group_rev(
        &self,
        tx: &mut WriteTx,
        key: &K,
        when: When,
        f: &mut dyn FnMut(&V, Delta) -> bool,
    ) -> Result<()>;
    fn groups(
        &self,
        tx: &mut WriteTx,
        keys: &[K],
        when: When,
        f: &mut dyn FnMut(&K, &V, Delta),
    ) -> Result<()>;
    fn total(&self, tx: &mut WriteTx, key: &K, when: When) -> Result<Delta>;
    fn exists(&self, tx: &mut WriteTx, key: &K, when: When) -> Result<bool>;
}

impl<S: State + Sync> StateObj<S::Key, S::Value> for S {
    fn group(
        &self,
        tx: &mut WriteTx,
        key: &S::Key,
        when: When,
        f: &mut dyn FnMut(&S::Value, Delta) -> bool,
    ) -> Result<()> {
        State::group(self, tx, key, when, f)
    }
    fn group_rev(
        &self,
        tx: &mut WriteTx,
        key: &S::Key,
        when: When,
        f: &mut dyn FnMut(&S::Value, Delta) -> bool,
    ) -> Result<()> {
        State::group_rev(self, tx, key, when, f)
    }
    fn groups(
        &self,
        tx: &mut WriteTx,
        keys: &[S::Key],
        when: When,
        f: &mut dyn FnMut(&S::Key, &S::Value, Delta),
    ) -> Result<()> {
        State::groups(self, tx, keys, when, f)
    }
    fn total(&self, tx: &mut WriteTx, key: &S::Key, when: When) -> Result<Delta> {
        State::total(self, tx, key, when)
    }
    fn exists(&self, tx: &mut WriteTx, key: &S::Key, when: When) -> Result<bool> {
        State::exists(self, tx, key, when)
    }
}

/// Any grouped state, read through a bag of `(K, V)` rows as its delta.
pub struct DynState<K, V>(Arc<dyn StateObj<K, V>>);

impl<K, V> Clone for DynState<K, V> {
    fn clone(&self) -> Self {
        DynState(self.0.clone())
    }
}

impl<K, V> DynState<K, V> {
    pub(crate) fn new(state: impl StateObj<K, V> + 'static) -> Self {
        DynState(Arc::new(state))
    }
}

impl<K, V> State for DynState<K, V>
where
    K: Ord + Clone + Send + Sync + 'static,
    V: Ord + Clone + Send + Sync + 'static,
{
    type Key = K;
    type Value = V;
    type Delta = Bag<(K, V)>;

    fn rows(delta: &Bag<(K, V)>, f: &mut dyn FnMut(&K, &V, Delta)) {
        for ((k, v), d) in delta.diffs() {
            f(k, v, d);
        }
    }

    fn group(
        &self,
        tx: &mut WriteTx,
        key: &K,
        when: When,
        f: &mut dyn FnMut(&V, Delta) -> bool,
    ) -> Result<()> {
        self.0.group(tx, key, when, f)
    }

    fn group_rev(
        &self,
        tx: &mut WriteTx,
        key: &K,
        when: When,
        f: &mut dyn FnMut(&V, Delta) -> bool,
    ) -> Result<()> {
        self.0.group_rev(tx, key, when, f)
    }

    fn groups(
        &self,
        tx: &mut WriteTx,
        keys: &[K],
        when: When,
        f: &mut dyn FnMut(&K, &V, Delta),
    ) -> Result<()> {
        self.0.groups(tx, keys, when, f)
    }

    fn total(&self, tx: &mut WriteTx, key: &K, when: When) -> Result<Delta> {
        self.0.total(tx, key, when)
    }

    fn exists(&self, tx: &mut WriteTx, key: &K, when: When) -> Result<bool> {
        self.0.exists(tx, key, when)
    }
}

/// The object-safe part of [`KeyedState`].
pub(crate) trait KeyedObj<K, V>: StateObj<K, V> {
    fn get(&self, tx: &mut WriteTx, key: &K, when: When) -> Result<Option<V>>;
}

impl<S: KeyedState + Sync> KeyedObj<S::Key, S::Value> for S {
    fn get(&self, tx: &mut WriteTx, key: &S::Key, when: When) -> Result<Option<S::Value>> {
        KeyedState::get(self, tx, key, when)
    }
}

/// Any register state, read through a register of its changes as its
/// delta.
pub struct DynKeyed<K, V>(Arc<dyn KeyedObj<K, V>>);

impl<K, V> Clone for DynKeyed<K, V> {
    fn clone(&self) -> Self {
        DynKeyed(self.0.clone())
    }
}

impl<K, V> DynKeyed<K, V> {
    pub(crate) fn new(state: impl KeyedObj<K, V> + 'static) -> Self {
        DynKeyed(Arc::new(state))
    }
}

impl<K: Data, V: Data> State for DynKeyed<K, V> {
    type Key = K;
    type Value = V;
    type Delta = Register<K, Mergeless<V>>;

    fn rows(delta: &Self::Delta, f: &mut dyn FnMut(&K, &V, Delta)) {
        register_rows(delta, f);
    }

    fn group(
        &self,
        tx: &mut WriteTx,
        key: &K,
        when: When,
        f: &mut dyn FnMut(&V, Delta) -> bool,
    ) -> Result<()> {
        if let Some(v) = self.0.get(tx, key, when)? {
            f(&v, 1);
        }
        Ok(())
    }

    fn total(&self, tx: &mut WriteTx, key: &K, when: When) -> Result<Delta> {
        Ok(Delta::from(self.0.get(tx, key, when)?.is_some()))
    }
}

impl<K: Data, V: Data> KeyedState for DynKeyed<K, V> {
    fn get(&self, tx: &mut WriteTx, key: &K, when: When) -> Result<Option<V>> {
        self.0.get(tx, key, when)
    }

    fn changes(delta: &Self::Delta, f: &mut dyn FnMut(&K, Option<&V>, Option<&V>)) {
        register_changes(delta, f);
    }
}
