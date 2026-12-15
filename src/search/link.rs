//! [`Link`]: which docs of one space belong to which of another.

use std::{cell::OnceCell, marker::PhantomData, ops::Deref, sync::Arc};

use crate::{
    error::Result,
    ops::Distinct,
    schema::{
        At, Data, Grouped, GroupedFeed, Root, Rows, Shared,
        view::{SlotCore, ViewDecl},
    },
    store::merge::Tally,
    store::txn::KeyspaceId,
};

use super::{
    bitmap::{Bitmap, Dense},
    column::{self, ColumnAt, ColumnRead},
    doc::Doc,
    set::{self, SetAt, SetIndexRead},
};

/// A many-to-many relation between two doc spaces: each doc of `C`
/// (the children: rows, variants, chunks) belongs to some docs of `P`
/// (the parents: products, entities, files).
///
/// It takes a set of one space to the other, so a filter answered in
/// the child space can be counted, sorted and shown in the parent's:
/// [`up`](LinkRead::up) for the parents of a set of children,
/// [`down`](LinkRead::down) for the children of a set of parents.
///
/// Defined from `(child doc, parent doc)` pairs, once each however
/// often a pair is given.
pub struct Link<C, P>(PhantomData<fn() -> (C, P)>);

/// The keyspaces of a [`Link`].
pub struct LinkAt<C: 'static, P: 'static> {
    up: ColumnAt<C, Vec<Doc<P>>>,
    down: SetAt<C, Doc<P>>,
}

impl<C, P> Clone for LinkAt<C, P> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<C, P> Copy for LinkAt<C, P> {}

/// The builder slot of a [`Link`]: `define` it, then it is the pairs,
/// once each.
pub struct LinkSlot<C: 'static, P: 'static> {
    core: SlotCore<Doc<C>, Doc<P>>,
    head: OnceCell<Grouped<Doc<C>, Doc<P>>>,
    at: OnceCell<LinkAt<C, P>>,
}

impl<C: 'static, P: 'static> LinkSlot<C, P> {
    /// Link each child to its parents.
    pub fn define(&self, pairs: &impl GroupedFeed<Doc<C>, Doc<P>>) {
        self.core.defining();
        let inputs = pairs.inputs();
        let (build, name) = (&self.core.build, &self.core.name);
        let mut b = build.borrow_mut();
        let id: KeyspaceId<(Doc<C>, Doc<P>), Tally> = b.id(&format!("{name}.pairs"));
        let node = b.graph.nary(&inputs, Distinct::new(id)).rows();
        drop(b);
        let (up, _) = column::build(
            build,
            &format!("{name}.up"),
            &[node],
            Box::new(|slot: &mut Option<Vec<Doc<P>>>, parent: &Doc<P>, arrives| {
                let mut list = slot.take().unwrap_or_default();
                match (list.binary_search(parent), arrives) {
                    (Err(i), true) => list.insert(i, *parent),
                    (Ok(i), false) => {
                        list.remove(i);
                    }
                    _ => {}
                }
                *slot = (!list.is_empty()).then_some(list);
            }),
        );
        let (down, _) = set::build(
            build,
            &format!("{name}.down"),
            &[node],
            Box::new(|parent: &Doc<P>, out| out.push(*parent)),
            None,
        );
        let head = Rows::rooted(Root::at(node), build.clone(), name.clone(), None);
        let _ = self.head.set(head);
        let _ = self.at.set(LinkAt { up, down });
    }
}

impl<C: 'static, P: 'static> Deref for LinkSlot<C, P> {
    type Target = Grouped<Doc<C>, Doc<P>>;
    fn deref(&self) -> &Grouped<Doc<C>, Doc<P>> {
        self.head.get().unwrap_or_else(|| self.core.undefined())
    }
}

impl<C: 'static, P: 'static> ViewDecl for Link<C, P> {
    type Slot = LinkSlot<C, P>;
    type Handle = LinkAt<C, P>;
    type Read<'a> = LinkRead<'a, C, P>;

    fn open(name: Arc<str>, build: &Shared) -> Self::Slot {
        LinkSlot {
            core: SlotCore::new(name, build),
            head: OnceCell::new(),
            at: OnceCell::new(),
        }
    }

    fn finish(slot: Self::Slot) -> Self::Handle {
        match slot.at.into_inner() {
            Some(at) => at,
            None => slot.core.undefined(),
        }
    }

    fn read<'a>(h: &'a Self::Handle, at: At<'a>) -> Self::Read<'a> {
        LinkRead { at, h: *h }
    }
}

/// The reads of a [`Link`].
pub struct LinkRead<'a, C: 'static, P: 'static> {
    at: At<'a>,
    h: LinkAt<C, P>,
}

impl<C, P> Clone for LinkRead<'_, C, P> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<C, P> Copy for LinkRead<'_, C, P> {}

impl<'a, C: 'static, P: 'static> LinkRead<'a, C, P>
where
    Doc<C>: Data,
    Doc<P>: Data,
{
    /// Each child's parents, ascending, as a column.
    pub fn parents(&self) -> ColumnRead<'a, C, Vec<Doc<P>>> {
        ColumnRead::new(self.h.up, self.at)
    }

    /// Each parent's children, as a set index.
    pub fn children(&self) -> SetIndexRead<'a, C, Doc<P>> {
        SetIndexRead::new(self.h.down, self.at)
    }

    /// The parents of any of `children`.
    pub fn up(&self, children: &Bitmap<C>) -> Result<Bitmap<P>> {
        let mut all = Dense::new();
        self.each_up(children, |p| all.insert(p))?;
        Ok(all.finish())
    }

    /// Visit the parents of each of `children`, in child order: a
    /// parent of several of them is visited for each.
    pub fn each_up(&self, children: &Bitmap<C>, mut f: impl FnMut(Doc<P>)) -> Result<()> {
        let mut parents = self.parents().cursor();
        for child in children.iter() {
            if let Some(list) = parents.get(child)? {
                for p in list {
                    f(*p);
                }
            }
        }
        Ok(())
    }

    /// The children of any of `parents`.
    pub fn down(&self, parents: &Bitmap<P>) -> Result<Bitmap<C>> {
        let children = self.children();
        let mut all = Dense::new();
        for parent in parents.iter() {
            all.or(&children.get(&parent)?);
        }
        Ok(all.finish())
    }
}
