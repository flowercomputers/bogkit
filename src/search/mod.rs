//! Search over doc spaces: a [`Docs`] view numbers the keys of a keyed
//! stream, and every index over the space ([`SetIndex`], [`Column`],
//! [`Link`], [`TextIndex`]) is defined from it and read in its
//! [`Doc`] numbers, so that their sets combine as [`Bitmap`]s and
//! [`DocSet`]s. [`SearchView`](crate::SearchView) is a text index over a space of its own,
//! read by key.
//!
#![doc = include_str!("search.md")]

mod bitmap;
pub use bitmap::{Bitmap, Container, Dense};

mod collect;
pub use collect::{
    All, Collector, Count, Facet, Scorer, Span, TopBy, TopScored, collect, top_scored,
};

mod column;
pub use column::{Block as ColumnBlock, Column, ColumnCursor, ColumnRead, ColumnSlot};

mod doc;
pub use doc::Doc;

mod docset;
pub use docset::{And, AndAll, AndNot, BitmapDocs, DocSet, Or};

mod docs;
pub use docs::{Docs, DocsRead, DocsSlot};

mod link;
pub use link::{Link, LinkRead, LinkSlot};

mod index;
pub use index::{Block, PostingBlocks};

mod set;
pub use set::{
    RangeIndex, RankedSetIndex, RankedSetIndexRead, RankedSetSlot, SetIndex, SetIndexRead, SetSlot,
};

pub(crate) mod preset;

mod text;
pub use text::{Bm25, Bm25Scorer, Posting, PostingCursor, TextIndex, TextRead, TextSlot};

mod tokenize;
pub use tokenize::{Simple, Tokenizer, intern};
