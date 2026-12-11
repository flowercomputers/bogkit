//! The `semijoin` stream methods: how a schema declares the operator.

use super::prelude::*;

impl<K, V, M, C> Rows<K, V, M, C>
where
    K: Data,
    V: Data,
    M: Kind,
    C: Chain<Out = (K, V)>,
{
    /// The rows whose key the other side has: SQL's `EXISTS`.
    pub fn matching<B: Data>(&self, other: &impl GroupedFeed<K, B>) -> Rows<K, V, M> {
        self.semijoin(other, false)
    }

    /// The rows whose key the other side lacks: `NOT EXISTS`.
    pub fn without<B: Data>(&self, other: &impl GroupedFeed<K, B>) -> Rows<K, V, M> {
        self.semijoin(other, true)
    }

    pub(crate) fn semijoin<B: Data>(
        &self,
        other: &impl GroupedFeed<K, B>,
        anti: bool,
    ) -> Rows<K, V, M> {
        let kind = if anti { "without" } else { "matching" };
        let name = self.flow.name(kind, Some(&other.label()));
        let (l, ls) = arranged(self, &format!("{name}.left"));
        let (r, rs) = arranged(other, &format!("{name}.right"));
        let op = if anti {
            Semijoin::without(ls, rs)
        } else {
            Semijoin::matching(ls, rs)
        };
        let node = self.flow.build.borrow_mut().graph.binary(l, r, op);
        Rows::rooted(Root::at(node), self.flow.build.clone(), name.into(), None)
    }
}
