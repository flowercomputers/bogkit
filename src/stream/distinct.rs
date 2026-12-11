//! The `distinct` stream methods: how a schema declares the operator.

use super::prelude::*;

impl<T: Data, C: Chain<Out = T>> Stream<T, C> {
    /// Each row once, however many times it occurs: set semantics.
    pub fn distinct(&self) -> Stream<T> {
        let inputs = self.flow.inputs();
        let name = self.flow.name("distinct", None);
        let mut b = self.flow.build.borrow_mut();
        let id: KeyspaceId<T, Tally> = b.id(&name);
        let node = b.graph.nary(&inputs, Distinct::new(id));
        drop(b);
        Stream::rooted(Root::at(node.rows()), self.flow.build.clone(), name.into())
    }
}

impl<K, V, C> Grouped<K, V, C>
where
    K: Data,
    V: Data,
    C: Chain<Out = (K, V)>,
{
    /// Each `(key, value)` once, however many times it occurs. The rows
    /// are kept by key, so a grouped view defined from them, or a join
    /// or reduction over them, reads them in place.
    pub fn distinct(&self) -> Grouped<K, V> {
        let inputs = self.flow.inputs();
        let name = self.flow.name("distinct", None);
        let mut b = self.flow.build.borrow_mut();
        let id: DistinctCounts<K, V> = b.id(&name);
        let node = b.graph.nary(&inputs, DistinctRows::new(id));
        let origin = KeyedOrigin::distinct(b.graph.state(node));
        drop(b);
        Rows::rooted(
            Root::at(node.rows()),
            self.flow.build.clone(),
            name.into(),
            Some(origin),
        )
    }
}
