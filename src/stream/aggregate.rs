//! The `aggregate` stream methods: how a schema declares the operator.

use super::prelude::*;

impl<K, V, C> Grouped<K, V, C>
where
    K: Data,
    V: Data,
    C: Chain<Out = (K, V)>,
{
    /// One value per key from the key's whole group, which arrives
    /// sorted ascending, consolidated, each value with its multiplicity.
    /// `f` is not called for a key whose group emptied.
    pub fn aggregate<O: Data, F>(&self, f: F) -> Keyed<K, O>
    where
        F: FnMut(&K, &[(V, Delta)]) -> O + Send + 'static,
    {
        self.aggregated("aggregate", |state, id| {
            crate::ops::aggregate::aggregate(state, id, f)
        })
    }

    /// The least value of each key.
    pub fn min(&self) -> Keyed<K, V> {
        self.aggregated("min", crate::ops::aggregate::min)
    }

    /// The greatest value of each key.
    pub fn max(&self) -> Keyed<K, V> {
        self.aggregated("max", crate::ops::aggregate::max)
    }

    /// The value of each key that `f` ranks least, `f` seeing each
    /// value and its multiplicity; of several ranked alike, the least
    /// value. "Lowest rank, then most common" is
    /// `min_by_key(|v, n| (v.rank, Reverse(n)))`. Reads the whole group
    /// of a changed key, where [`min`](Self::min) reads one row.
    pub fn min_by_key<B: Ord, F>(&self, mut f: F) -> Keyed<K, V>
    where
        F: FnMut(&V, Delta) -> B + Send + 'static,
    {
        let logic = move |_: &K, vals: &[(V, Delta)]| {
            // `min_by_key` keeps the first of equals: the least value
            let best = vals.iter().min_by_key(|(v, d)| f(v, *d));
            best.expect("a group has a row").0.clone()
        };
        self.aggregated("min_by_key", |state, id| Aggregate::new(state, id, logic))
    }

    /// The value of each key that `f` ranks greatest; of several ranked
    /// alike, the greatest value. See [`min_by_key`](Self::min_by_key).
    pub fn max_by_key<B: Ord, F>(&self, mut f: F) -> Keyed<K, V>
    where
        F: FnMut(&V, Delta) -> B + Send + 'static,
    {
        let logic = move |_: &K, vals: &[(V, Delta)]| {
            // `max_by_key` keeps the last of equals: the greatest value
            let best = vals.iter().max_by_key(|(v, d)| f(v, *d));
            best.expect("a group has a row").0.clone()
        };
        self.aggregated("max_by_key", |state, id| Aggregate::new(state, id, logic))
    }

    /// The `n` distinct values of each key that `f` ranks greatest,
    /// greatest first; of several ranked alike, the greater value
    /// first. One row per key, since a group has no order but its
    /// values' own. Reads the whole group of a changed key, where
    /// [`top_k`](Self::top_k) reads `k` rows.
    pub fn top_by<B: Ord, F>(&self, n: usize, mut f: F) -> Keyed<K, Vec<V>>
    where
        F: FnMut(&V, Delta) -> B + Send + 'static,
    {
        let logic = move |_: &K, vals: &[(V, Delta)]| {
            let mut ranked: Vec<(B, &V)> = vals.iter().map(|(v, d)| (f(v, *d), v)).collect();
            ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(a.1)));
            ranked.truncate(n);
            ranked.into_iter().map(|(_, v)| v.clone()).collect()
        };
        self.aggregated("top_by", |state, id| Aggregate::new(state, id, logic))
    }

    /// One value per key, kept by the [`Aggregate`] `make` builds over
    /// this stream's arranged state.
    fn aggregated<O: Data, F>(
        &self,
        kind: &str,
        make: impl FnOnce(
            DynState<K, V>,
            KeyspaceId<K, Mergeless<O>>,
        ) -> Aggregate<DynState<K, V>, O, F>,
    ) -> Keyed<K, O>
    where
        F: FnMut(&K, &[(V, Delta)]) -> O + Send + 'static,
    {
        let name = self.flow.name(kind, None);
        let (input, state) = arranged(self, &format!("{name}.state"));
        let mut b = self.flow.build.borrow_mut();
        let id: KeyspaceId<K, Mergeless<O>> = b.id(&name);
        let node = b.graph.nary(&[input], make(state, id));
        drop(b);
        Rows::at_stored(id, node.rows(), self.flow.build.clone(), name.into())
    }

    /// Any number of outputs per key from the key's whole group: the
    /// most general reduction. The outputs are kept, so downstream
    /// always holds `f` of the current groups.
    pub fn reduce<O: Data, F>(&self, f: F) -> Grouped<K, O>
    where
        F: FnMut(&K, &[(V, Delta)], &mut Vec<(O, Delta)>) + Send + 'static,
    {
        self.reduced("reduce", |state, id| ReduceMany::new(state, id, f))
    }

    /// The `k` greatest distinct values of each key, each once.
    pub fn top_k(&self, k: usize) -> Grouped<K, V> {
        self.reduced("top_k", |state, id| {
            crate::ops::aggregate::top_k(state, id, k)
        })
    }

    /// Any number of values per key, kept by the [`ReduceMany`] `make`
    /// builds over this stream's arranged state.
    fn reduced<O: Data, F>(
        &self,
        kind: &str,
        make: impl FnOnce(DynState<K, V>, Arrangement<K, O>) -> ReduceMany<DynState<K, V>, O, F>,
    ) -> Grouped<K, O>
    where
        F: FnMut(&K, &[(V, Delta)], &mut Vec<(O, Delta)>) + Send + 'static,
    {
        let name = self.flow.name(kind, None);
        let (input, state) = arranged(self, &format!("{name}.state"));
        let mut b = self.flow.build.borrow_mut();
        let id: Arrangement<K, O> = b.id(&name);
        let node = b.graph.nary(&[input], make(state, id));
        drop(b);
        let origin = KeyedOrigin::arranged(id, None);
        Rows::rooted(
            Root::at(node.rows()),
            self.flow.build.clone(),
            name.into(),
            Some(origin),
        )
    }
}

impl<K, V, C> Keyed<K, V, C>
where
    K: Data,
    V: Data,
    C: Chain<Out = (K, V)>,
{
    /// Number of rows in the register.
    pub fn count(&self) -> Value<Delta> {
        self.unkeyed().count()
    }

    pub fn min(&self) -> Value<V> {
        self.unkeyed().min()
    }

    pub fn max(&self) -> Value<V> {
        self.unkeyed().max()
    }

    /// Total of every value in the register.
    pub fn sum(&self) -> Value<V>
    where
        V: Additive,
    {
        self.unkeyed().sum()
    }

    /// One value from every row of the register.
    pub fn aggregate<O: Data, F>(&self, mut f: F) -> Value<O>
    where
        F: FnMut(&[((K, V), Delta)]) -> O + Send + 'static,
    {
        let unit: Grouped<(), (K, V), _> =
            Rows::from_flow(self.flow.extend(KeyBy(|_: &(K, V)| ())));
        unit.aggregate(move |(), rows| f(rows))
    }
}
