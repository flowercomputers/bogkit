//! The `concat` stream methods: how a schema declares the operator.

use super::prelude::*;

impl<T: Data, C: Chain<Out = T>> Stream<T, C> {
    /// Bag union with another stream. Costs nothing by itself: what
    /// consumes the union takes both as inputs.
    pub fn concat(&self, other: &impl StreamFeed<T>) -> Stream<T> {
        let mut inputs = self.flow.inputs();
        inputs.extend(other.inputs());
        let name = self.flow.name("concat", Some(&other.label()));
        Stream::rooted(Root::union(inputs), self.flow.build.clone(), name.into())
    }
}

impl<K, V, M, C> Rows<K, V, M, C>
where
    K: Data,
    V: Data,
    M: Kind,
    C: Chain<Out = (K, V)>,
{
    /// Union with another grouped or keyed stream on the same key. The
    /// result is grouped, even of two keyed streams: both may hold the
    /// key. Costs nothing by itself: what consumes the union takes both
    /// as inputs.
    pub fn concat(&self, other: &impl GroupedFeed<K, V>) -> Grouped<K, V> {
        let mut inputs = self.flow.inputs();
        inputs.extend(other.inputs());
        let name = self.flow.name("concat", Some(&other.label()));
        Rows::rooted(
            Root::union(inputs),
            self.flow.build.clone(),
            name.into(),
            None,
        )
    }
}
