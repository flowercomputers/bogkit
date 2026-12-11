//! The `foreign_key` stream methods: how a schema declares the operator.

use super::prelude::*;

impl<K: Data, C: Chain<Out = K>> Stream<K, C> {
    /// The keys here that `parent` lacks, after each run, and the
    /// operator's name: the rows a foreign key refuses. The keys are
    /// counted, so the state is one count per distinct key.
    pub(crate) fn dangling<B: Data>(
        &self,
        parent: &impl GroupedFeed<K, B>,
    ) -> (NodeRef<Bag<K>>, String) {
        let name = self.flow.name("foreign_key", Some(&parent.label()));
        let inputs = self.flow.inputs();
        let counts = {
            let mut b = self.flow.build.borrow_mut();
            let id: KeyspaceId<K, Tally> = b.id(&format!("{name}.refs"));
            b.graph.nary(&inputs, crate::ops::CountRows::new(id))
        };
        let (r, rs) = arranged(parent, &format!("{name}.parents"));
        let mut b = self.flow.build.borrow_mut();
        let refs = b.graph.state(counts);
        let node = b
            .graph
            .binary(counts.rows(), r, crate::ops::ForeignKey::new(refs, rs));
        (node, name)
    }
}
