//! [`SearchView`]: full-text search over a keyed stream of documents, as
//! a [`Docs`] numbering with a [`TextIndex`] over it.

use std::{borrow::Cow, cell::OnceCell, marker::PhantomData, ops::Deref, sync::Arc};

use crate::{
    error::Result,
    schema::{
        At, Data, Grouped, KeyedFeed, Root, Rows, Shared,
        view::{SlotCore, ViewDecl},
    },
};

use super::{
    doc::Doc,
    docs::{Docs, DocsAt, DocsRead, DocsSlot},
    text::{self, Bm25, TextAt, TextRead},
    tokenize::{Simple, Tokenizer},
};

/// The doc space of a [`SearchView`] over documents `D`.
struct Space<D>(PhantomData<fn() -> D>);

/// A full-text index over documents `D`, defined from a [`Keyed`]
/// stream of `(D, String)`: each document's text.
///
/// A [`TextIndex`](super::TextIndex) over a [`Docs`] space of its own,
/// read in documents rather than doc numbers. To rank under a filter or
/// combine text with other indexes, define the two over a space of
/// yours instead.
///
/// [`Keyed`]: crate::stream::Keyed
pub struct SearchView<D, Tok = Simple>(PhantomData<fn() -> (D, Tok)>);

/// The keyspaces of a [`SearchView`].
pub struct SearchHandle<D: 'static + Send + Clone> {
    docs: DocsAt<Space<D>, D>,
    text: TextAt<Space<D>>,
}

/// The builder slot of a [`SearchView`]: `define` it, then it is the
/// index as a [`Grouped`] stream of `(term, document)` rows, one per
/// distinct term of each document.
pub struct SearchSlot<D: Data, Tok> {
    core: SlotCore<String, D>,
    docs: DocsSlot<Space<D>, D, String>,
    head: OnceCell<Grouped<String, D>>,
    text: OnceCell<TextAt<Space<D>>>,
    _t: PhantomData<fn() -> Tok>,
}

impl<D: Data, Tok: Tokenizer> SearchSlot<D, Tok> {
    /// Index every document's text.
    pub fn define(&self, from: &impl KeyedFeed<D, String>) {
        self.core.defining();
        self.docs.define(from);
        self.define_text(&*self.docs);
    }

    fn define_text(&self, numbered: &impl KeyedFeed<Doc<Space<D>>, (D, String)>) {
        let inputs = numbered.inputs();
        let (at, node) = text::build::<Space<D>, (D, String), D, Tok>(
            &self.core.build,
            &self.core.name,
            &inputs,
            Box::new(|(_, text)| Cow::Borrowed(text)),
            Box::new(|_, (doc, _)| doc.clone()),
        );
        let head = Rows::rooted(
            Root::at(node),
            self.core.build.clone(),
            self.core.name.clone(),
            None,
        );
        let _ = self.head.set(head);
        let _ = self.text.set(at);
    }
}

impl<D: Data, Tok> Deref for SearchSlot<D, Tok> {
    type Target = Grouped<String, D>;
    fn deref(&self) -> &Grouped<String, D> {
        self.head.get().unwrap_or_else(|| self.core.undefined())
    }
}

impl<D: Data, Tok: Tokenizer> ViewDecl for SearchView<D, Tok> {
    type Slot = SearchSlot<D, Tok>;
    type Handle = SearchHandle<D>;
    type Read<'a> = SearchRead<'a, D, Tok>;

    fn open(name: Arc<str>, build: &Shared) -> Self::Slot {
        SearchSlot {
            docs: Docs::open(format!("{name}.docs").into(), build),
            core: SlotCore::new(name, build),
            head: OnceCell::new(),
            text: OnceCell::new(),
            _t: PhantomData,
        }
    }

    fn finish(slot: Self::Slot) -> Self::Handle {
        match slot.text.into_inner() {
            Some(text) => SearchHandle {
                docs: Docs::finish(slot.docs),
                text,
            },
            None => slot.core.undefined(),
        }
    }

    fn read<'a>(h: &'a Self::Handle, at: At<'a>) -> Self::Read<'a> {
        SearchRead {
            docs: Docs::<Space<D>, D, String>::read(&h.docs, at),
            text: TextRead::new(h.text, at),
        }
    }
}

/// The read facade of a [`SearchView`]. Rankings are best first and by
/// document among equal scores; lists of documents are in document
/// order.
pub struct SearchRead<'a, D: 'static + Send + Clone, Tok> {
    docs: DocsRead<'a, Space<D>, D>,
    text: TextRead<'a, Space<D>, Tok>,
}

impl<D: Send + Clone, Tok> Clone for SearchRead<'_, D, Tok> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<D: Send + Clone, Tok> Copy for SearchRead<'_, D, Tok> {}

impl<'a, D: Data, Tok: Tokenizer> SearchRead<'a, D, Tok> {
    /// The documents of `hits`, in document order.
    fn documents<T>(&self, mut hits: Vec<(Doc<Space<D>>, T)>) -> Result<Vec<(D, T)>> {
        hits.sort_by_key(|h| h.0);
        let mut keys = self.docs.keys().cursor();
        let mut out = Vec::with_capacity(hits.len());
        for (doc, t) in hits {
            if let Some(key) = keys.get(doc)? {
                out.push((key.clone(), t));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Documents indexed.
    pub fn len(&self) -> Result<usize> {
        self.text.len()
    }

    pub fn is_empty(&self) -> Result<bool> {
        self.text.is_empty()
    }

    /// Mean document length in tokens.
    pub fn avg_len(&self) -> Result<f64> {
        self.text.avg_len()
    }

    /// A document's length in tokens; zero if unknown.
    pub fn doc_len(&self, doc: &D) -> Result<usize> {
        match self.docs.doc(doc)? {
            Some(doc) => self.text.doc_len(doc),
            None => Ok(0),
        }
    }

    /// The documents containing `term` with its frequency in each.
    pub fn postings(&self, term: &str) -> Result<Vec<(D, usize)>> {
        self.documents(self.text.postings(term)?)
    }

    /// Documents containing `term`, from the term dictionary.
    pub fn doc_frequency(&self, term: &str) -> Result<usize> {
        self.text.doc_frequency(term)
    }

    /// Terms beginning with `prefix`, in term order, with their document
    /// frequencies. The prefix is matched as the tokenizer
    /// [normalizes](Tokenizer::normalize) it. Linear in the matching
    /// terms: never touches the postings.
    pub fn terms_with_prefix(&self, prefix: &str) -> Result<Vec<(String, usize)>> {
        self.text.terms_with_prefix(prefix)
    }

    /// The `k` most common terms beginning with `prefix`, with their
    /// document frequencies, most common first.
    pub fn complete(&self, prefix: &str, k: usize) -> Result<Vec<(String, usize)>> {
        self.text.complete(prefix, k)
    }

    /// Documents containing every term of `query`.
    pub fn matching_all(&self, query: &str) -> Result<Vec<D>> {
        let hits = self.text.matching(query)?.iter().map(|d| (d, ())).collect();
        Ok(self.documents(hits)?.into_iter().map(|(d, _)| d).collect())
    }

    /// The `k` best documents for `query` under default [`Bm25`]: any
    /// term may match, and the score sums over matching terms.
    pub fn search(&self, query: &str, k: usize) -> Result<Vec<(D, f64)>> {
        self.search_with(query, k, Bm25::default())
    }

    pub fn search_with(&self, query: &str, k: usize, p: Bm25) -> Result<Vec<(D, f64)>> {
        // every doc tied with the k-th, since doc order is not document
        // order
        let hits = self.text.ranked(query, k, p, None, true)?;
        let mut ranked = self.documents(hits)?;
        ranked.sort_by(|(da, sa), (db, sb)| sb.total_cmp(sa).then_with(|| da.cmp(db)));
        ranked.truncate(k);
        Ok(ranked)
    }
}
