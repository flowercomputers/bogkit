//! The `sum` stream methods: how a schema declares the operator.

use super::prelude::*;

impl<T: Data, C: Chain<Out = T>> Stream<T, C> {
    /// Total multiplicity across the whole stream.
    pub fn count(&self) -> Value<Delta> {
        self.key_by(|_| ()).count()
    }
}

/// The output of a [`Sum`] node, read through `pick`.
fn summed<K, V, W, C>(
    flow: &Flow<(K, V), C>,
    kind: &str,
    pick: impl Fn(&(Delta, V)) -> W + Send + Sync + 'static,
) -> Keyed<K, W>
where
    K: Data,
    V: Additive,
    W: Data,
    C: Chain<Out = (K, V)>,
{
    let inputs = flow.inputs();
    let name = flow.name(kind, None);
    let pick: Arc<dyn Fn(&(Delta, V)) -> W + Send + Sync> = Arc::new(pick);
    let mut b = flow.build.borrow_mut();
    let id: KeyspaceId<K, (Delta, V)> = b.id(&name);
    let node = b.graph.nary(&inputs, Sum::<K, V>::new(id));
    let p = pick.clone();
    let mapped = b.graph.map_values(node, move |v| p(v));
    let keyed = DynKeyed::new(b.graph.state(mapped));
    drop(b);
    let changes = Changes::at(mapped.rows());
    let origin = KeyedOrigin::register(
        keyed,
        changes.clone(),
        Arc::new(RegisterReader::new(id, pick)),
    );
    Rows::at_register(changes, origin, flow.build.clone(), name.into())
}

impl<K, V, C> Grouped<K, V, C>
where
    K: Data,
    V: Data,
    C: Chain<Out = (K, V)>,
{
    /// Total of the values per key. A key with values is present even
    /// when they total zero; a key whose values are all retracted is
    /// not. One accumulator per key, so a dirty key costs one lookup
    /// whatever its group size.
    pub fn sum(&self) -> Keyed<K, V>
    where
        V: Additive,
    {
        summed(&self.flow, "sum", |(_, v)| v.clone())
    }

    /// Multiplicity per key.
    pub fn count(&self) -> Keyed<K, Delta> {
        let unit: Grouped<K, (), _> = Rows::from_flow(self.flow.extend(MapVal(|_: &V| ())));
        summed(&unit.flow, "count", |(n, ())| *n)
    }
}
