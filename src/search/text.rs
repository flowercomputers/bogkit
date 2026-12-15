//! [`TextIndex`]: full-text search over a doc space, maintained
//! incrementally with no operator state.
//!
//! Every statistic BM25 needs is additive, so the whole index is four
//! tally keyspaces, written blind by one node:
//!
//! | keyspace   | key                       | amount             |
//! |------------|---------------------------|--------------------|
//! | `postings` | `(term id, doc, length)`  | term frequency     |
//! | `terms`    | `term`                    | document frequency |
//! | `lengths`  | `doc`                     | document length    |
//! | `corpus`   | `0`, `1`                  | documents, total length |
//!
//! Terms are interned to a 64-bit hash, so a posting is a few machine
//! words rather than a heap string, and it carries its doc's length so
//! scoring never leaves the postings. Maintenance is linear in the
//! tokens of the delta per commit; retracting a doc retracts its
//! postings at negative weight and every count cancels in storage.
//!
//! Every run of the postings keyspace carries a [`PostingBlocks`] index:
//! per term, per block of postings, the largest term frequency and the
//! shortest doc. A top-k query visits doc ranges in order of their score
//! bound and stops once the bound cannot reach the k-th result, which is
//! how a common term costs a fraction of its postings. Completion and
//! inverse document frequency read the term dictionary and never touch
//! postings.
//!
//! The tokenizer is a *type*: its name is folded into the keyspace
//! names, so changing it changes the graph fingerprint and the index is
//! rebuilt rather than left stale.

use std::{
    borrow::Cow,
    cell::OnceCell,
    cmp::Reverse,
    collections::{BinaryHeap, VecDeque},
    marker::PhantomData,
    ops::{Bound, Deref},
    sync::Arc,
};

use crate::{
    dataflow::state::Declare,
    dataflow::{Bag, Buffer, Delta, Fingerprint, Nary, NodeRef, vec_scratch},
    error::Result,
    hash::SeededMap,
    schema::{
        At, Data, Grouped, KeyedFeed, Root, Rows, Shared,
        view::{SlotCore, ViewDecl},
    },
    store::Snapshot,
    store::codec::OrderedCodec,
    store::merge::Tally,
    store::txn::{KeyspaceId, WriteTx},
};

use super::{
    bitmap::{Bitmap, Dense},
    collect::Scorer,
    doc::Doc,
    docset::DocSet,
    index::{Block, PostingBlocks},
    set::scan,
    tokenize::{Simple, Tokenizer, intern},
};

/// A posting's key: `(term id, doc, doc length)`; its amount is the
/// term's frequency in the doc.
pub type Posting<S> = (u64, Doc<S>, u32);

const DOCS: u8 = 0;
const TOTAL_LEN: u8 = 1;

const FIRST: u32 = 0;
const LAST: u32 = u32::MAX;

/// A full-text index over the docs of `S`: BM25 ranking, boolean
/// matching and completion, with every match a [`Bitmap`] or a
/// [`DocSet`] so that text combines with the space's other indexes.
///
/// Defined from a numbered stream ([`Docs`](super::Docs), or anything
/// keyed by [`Doc`]) and a function giving each row's text. `Tok` splits
/// text into terms.
pub struct TextIndex<S, Tok = Simple>(PhantomData<fn() -> (S, Tok)>);

/// The keyspaces of a [`TextIndex`].
pub struct TextAt<S: 'static> {
    postings: KeyspaceId<Posting<S>, Tally>,
    terms: KeyspaceId<String, Tally>,
    lengths: KeyspaceId<Doc<S>, Tally>,
    corpus: KeyspaceId<u8, Tally>,
}

impl<S> Clone for TextAt<S> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S> Copy for TextAt<S> {}

/// Each row's text.
pub(crate) type Text<R> = Box<dyn for<'r> Fn(&'r R) -> Cow<'r, str> + Send + Sync>;

/// What the index emits beside a term for a doc's row.
pub(crate) type Emit<S, R, O> = Box<dyn Fn(Doc<S>, &R) -> O + Send + Sync>;

/// The node maintaining the index: each doc's rows, at the row's
/// multiplicity, added to the four keyspaces. Emits one `(term, out)`
/// row per distinct term of each row.
struct Index<S: 'static, R, O, Tok> {
    at: TextAt<S>,
    text: Text<R>,
    emit: Emit<S, R, O>,
    /// Scratch, reused across runs.
    tf: SeededMap<String, Delta>,
    postings: Vec<(Posting<S>, Delta)>,
    terms: Vec<(String, Delta)>,
    lengths: Vec<(Doc<S>, Delta)>,
    _t: PhantomData<fn() -> Tok>,
}

impl<S: 'static, R: Data, O: Data, Tok: Tokenizer> Index<S, R, O, Tok> {
    fn run(
        &mut self,
        tx: &mut WriteTx,
        batches: &[&Bag<(Doc<S>, R)>],
        out: &mut Bag<(String, O)>,
    ) -> Result<()> {
        self.postings.clear();
        self.terms.clear();
        self.lengths.clear();
        let mut corpus = [0; 2];
        for b in batches {
            for ((doc, row), d) in b.diffs() {
                let tokens = Tok::tokenize(&(self.text)(row));
                let len = tokens.len();
                self.tf.clear();
                for t in tokens {
                    *self.tf.entry(t).or_insert(0) += 1;
                }
                for (term, n) in self.tf.drain() {
                    self.postings
                        .push(((intern(&term), *doc, len as u32), n * d));
                    self.terms.push((term.clone(), d));
                    out.push((term, (self.emit)(*doc, row)), d);
                }
                self.lengths.push((*doc, len as Delta * d));
                corpus[DOCS as usize] += d;
                corpus[TOTAL_LEN as usize] += len as Delta * d;
            }
        }
        let mut ks = tx.keyspace(self.at.postings);
        for (k, n) in self.postings.drain(..) {
            ks.add(k, n)?;
        }
        let mut ks = tx.keyspace(self.at.terms);
        for (k, n) in self.terms.drain(..) {
            ks.add(k, n)?;
        }
        let mut ks = tx.keyspace(self.at.lengths);
        for (k, n) in self.lengths.drain(..) {
            ks.add(k, n)?;
        }
        let mut ks = tx.keyspace(self.at.corpus);
        ks.add(DOCS, corpus[DOCS as usize])?;
        ks.add(TOTAL_LEN, corpus[TOTAL_LEN as usize])?;
        Ok(())
    }
}

impl<S: 'static, R: Data, O: Data, Tok: Tokenizer> Nary for Index<S, R, O, Tok> {
    type Takes = Bag<(Doc<S>, R)>;
    type Gives = Bag<(String, O)>;
    type State = ();

    fn state(&self) {}

    fn keyspaces(&self) -> Vec<Declare> {
        vec![
            Declare::derived_indexed::<Posting<S>, Tally, PostingBlocks<S>>(self.at.postings),
            Declare::derived(self.at.terms),
            Declare::derived(self.at.lengths),
            Declare::derived(self.at.corpus),
        ]
    }

    fn fingerprint(&self, fp: &mut Fingerprint) {
        fp.write_str(Tok::NAME);
        fp.write_u64(self.at.postings.raw());
    }

    fn scratch(&mut self, release: bool) -> usize {
        if release {
            self.tf = SeededMap::default();
        }
        self.tf.capacity() * size_of::<(String, Delta)>()
            + vec_scratch(&mut self.postings, release)
            + vec_scratch(&mut self.terms, release)
            + vec_scratch(&mut self.lengths, release)
    }

    fn eval(&mut self, tx: &mut WriteTx, batches: &[&Self::Takes], out: &mut Self::Gives) {
        if self.run(tx, batches, out).is_err() {
            Buffer::clear(out);
        }
    }
}

/// A text index under `name`, over the rows `inputs` give: `text` gives
/// a row's text and `emit` what stands beside each of its terms in the
/// node's rows.
pub(crate) fn build<S: 'static, R: Data, O: Data, Tok: Tokenizer>(
    build: &Shared,
    name: &str,
    inputs: &[NodeRef<Bag<(Doc<S>, R)>>],
    text: Text<R>,
    emit: Emit<S, R, O>,
) -> (TextAt<S>, NodeRef<Bag<(String, O)>>) {
    let mut b = build.borrow_mut();
    let part = |p: &str| format!("{name}.{}.{p}", Tok::NAME);
    let at = TextAt {
        postings: b.id(&part("postings")),
        terms: b.id(&part("terms")),
        lengths: b.id(&part("lengths")),
        corpus: b.id(&part("corpus")),
    };
    let node = b.graph.nary(
        inputs,
        Index::<S, R, O, Tok> {
            at,
            text,
            emit,
            tf: SeededMap::default(),
            postings: Vec::new(),
            terms: Vec::new(),
            lengths: Vec::new(),
            _t: PhantomData,
        },
    );
    (at, node)
}

/// The builder slot of a [`TextIndex`]: `define` it, then it is the
/// index as a [`Grouped`] stream of `(term, doc)` rows, one per distinct
/// term of each doc.
pub struct TextSlot<S: 'static, Tok> {
    core: SlotCore<String, Doc<S>>,
    head: OnceCell<Grouped<String, Doc<S>>>,
    at: OnceCell<TextAt<S>>,
    _t: PhantomData<fn() -> Tok>,
}

impl<S: 'static, Tok: Tokenizer> TextSlot<S, Tok> {
    /// Index the text `text` gives for each doc's row.
    pub fn define<R: Data>(
        &self,
        from: &impl KeyedFeed<Doc<S>, R>,
        text: impl Fn(&R) -> String + Send + Sync + 'static,
    ) {
        self.core.defining();
        let inputs = from.inputs();
        let (at, node) = build::<S, R, Doc<S>, Tok>(
            &self.core.build,
            &self.core.name,
            &inputs,
            Box::new(move |row| Cow::Owned(text(row))),
            Box::new(|doc, _| doc),
        );
        let head = Rows::rooted(
            Root::at(node),
            self.core.build.clone(),
            self.core.name.clone(),
            None,
        );
        let _ = self.head.set(head);
        let _ = self.at.set(at);
    }
}

impl<S: 'static, Tok> Deref for TextSlot<S, Tok> {
    type Target = Grouped<String, Doc<S>>;
    fn deref(&self) -> &Grouped<String, Doc<S>> {
        self.head.get().unwrap_or_else(|| self.core.undefined())
    }
}

impl<S: 'static, Tok: Tokenizer> ViewDecl for TextIndex<S, Tok> {
    type Slot = TextSlot<S, Tok>;
    type Handle = TextAt<S>;
    type Read<'a> = TextRead<'a, S, Tok>;

    fn open(name: Arc<str>, build: &Shared) -> Self::Slot {
        TextSlot {
            core: SlotCore::new(name, build),
            head: OnceCell::new(),
            at: OnceCell::new(),
            _t: PhantomData,
        }
    }

    fn finish(slot: Self::Slot) -> Self::Handle {
        match slot.at.into_inner() {
            Some(at) => at,
            None => slot.core.undefined(),
        }
    }

    fn read<'a>(h: &'a Self::Handle, at: At<'a>) -> Self::Read<'a> {
        TextRead::new(*h, at)
    }
}

/// BM25 parameters. `k1` saturates term frequency; `b` scales length
/// normalization (0 = none, 1 = full).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bm25 {
    pub k1: f64,
    pub b: f64,
}

impl Default for Bm25 {
    fn default() -> Self {
        Bm25 { k1: 1.2, b: 0.75 }
    }
}

impl Bm25 {
    /// One term's contribution, given its inverse document frequency.
    #[inline]
    fn score(&self, idf: f64, tf: f64, dl: f64, avg: f64) -> f64 {
        let norm = self.k1 * (1.0 - self.b + self.b * dl / avg);
        idf * (tf * (self.k1 + 1.0)) / (tf + norm)
    }

    /// A term's bound over a stretch whose postings reach `max_tf` and
    /// go down to `min_dl`.
    fn bound(&self, idf: f64, max_tf: u32, min_dl: u32, avg: f64) -> f64 {
        match max_tf {
            0 => 0.0,
            tf => self.score(idf, f64::from(tf), f64::from(min_dl), avg),
        }
    }
}

/// A posting as read: `(doc, term frequency, doc length)`.
type Hit<S> = (Doc<S>, u32, u32);

/// One term's posting rows `(doc, tf, dl)`, in doc order, as hits: a
/// doc's rows fold together (a doc mid-update briefly holds rows at two
/// lengths), and a doc whose frequency nets to nothing drops.
fn fold<S>(rows: impl IntoIterator<Item = (Doc<S>, Delta, u32)>, out: &mut impl Extend<Hit<S>>) {
    let mut held: Option<(Doc<S>, Delta, u32)> = None;
    for (doc, tf, dl) in rows {
        match held {
            Some((d, t, l)) if d == doc => held = Some((d, t + tf, l.max(dl))),
            prev => {
                if let Some((d, t, l)) = prev
                    && t > 0
                {
                    out.extend([(d, t as u32, l)]);
                }
                held = Some((doc, tf, dl));
            }
        }
    }
    if let Some((d, t, l)) = held
        && t > 0
    {
        out.extend([(d, t as u32, l)]);
    }
}

/// The posting keys of `term` from doc `lo` to doc `hi`, inclusive.
fn span<S>(term: u64, lo: Doc<S>, hi: Doc<S>) -> (Bound<Posting<S>>, Bound<Posting<S>>) {
    (
        Bound::Included((term, lo, 0)),
        Bound::Included((term, hi, u32::MAX)),
    )
}

/// A query as scored: each of its terms the corpus has, as
/// `(id, idf, document frequency)` in term order.
struct Query {
    terms: Vec<(u64, f64, u64)>,
    avg: f64,
}

/// A scored doc ordered so that the *worst* is the least: lower score
/// first, then the later doc.
struct Ranked<S>(f64, Doc<S>);

impl<S> PartialEq for Ranked<S> {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}
impl<S> Eq for Ranked<S> {}
impl<S> PartialOrd for Ranked<S> {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl<S> Ord for Ranked<S> {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&o.0).then_with(|| o.1.cmp(&self.1))
    }
}

/// The `k` best scores offered, by doc among equals; with `ties`, also
/// every doc tied with the `k`th, for a caller ordering equals by
/// something other than doc.
struct Best<S> {
    k: usize,
    ties: bool,
    heap: BinaryHeap<Reverse<Ranked<S>>>,
    tied: Vec<Ranked<S>>,
}

impl<S> Best<S> {
    fn new(k: usize, ties: bool) -> Self {
        Best {
            k,
            ties,
            heap: BinaryHeap::with_capacity(k.min(1 << 16) + 1),
            tied: Vec::new(),
        }
    }

    /// The `k`th score so far, once there are `k`. A doc scoring below
    /// it cannot place; one scoring equal to it can.
    fn threshold(&self) -> Option<f64> {
        match self.heap.len() == self.k {
            true => self.heap.peek().map(|w| w.0.0),
            false => None,
        }
    }

    fn push(&mut self, doc: Doc<S>, score: f64) {
        let new = Ranked(score, doc);
        if self.heap.len() < self.k {
            self.heap.push(Reverse(new));
            return;
        }
        let Some(Reverse(worst)) = self.heap.peek() else {
            return;
        };
        if !self.ties {
            if new > *worst {
                self.heap.pop();
                self.heap.push(Reverse(new));
            }
            return;
        }
        match score.total_cmp(&worst.0) {
            std::cmp::Ordering::Less => {}
            std::cmp::Ordering::Equal => self.tied.push(new),
            std::cmp::Ordering::Greater => {
                self.heap.push(Reverse(new));
                let Reverse(out) = self.heap.pop().expect("full");
                let now = self.heap.peek().map(|w| w.0.0);
                match now == Some(out.0) {
                    true => self.tied.push(out),
                    false => self.tied.clear(),
                }
            }
        }
    }

    /// Best first, by doc among equals.
    fn finish(self) -> Vec<(Doc<S>, f64)> {
        let mut all: Vec<(Doc<S>, f64)> = self
            .heap
            .into_iter()
            .map(|Reverse(r)| r)
            .chain(self.tied)
            .map(|r| (r.1, r.0))
            .collect();
        all.sort_by(|(da, sa), (db, sb)| sb.total_cmp(sa).then_with(|| da.cmp(db)));
        all
    }
}

/// Sum two doc-ordered score lists.
fn merge_scores<S>(a: Vec<(Doc<S>, f64)>, b: Vec<(Doc<S>, f64)>) -> Vec<(Doc<S>, f64)> {
    if a.is_empty() {
        return b;
    }
    if b.is_empty() {
        return a;
    }
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut a, mut b) = (a.into_iter().peekable(), b.into_iter().peekable());
    while let (Some((da, _)), Some((db, _))) = (a.peek(), b.peek()) {
        match da.cmp(db) {
            std::cmp::Ordering::Less => out.extend(a.next()),
            std::cmp::Ordering::Greater => out.extend(b.next()),
            std::cmp::Ordering::Equal => {
                let (d, sa) = a.next().expect("peeked");
                let (_, sb) = b.next().expect("peeked");
                out.push((d, sa + sb));
            }
        }
    }
    out.extend(a);
    out.extend(b);
    out
}

/// The doc space in pieces on which the block indexes are constant:
/// each piece's first doc and a score no doc of it exceeds, in doc order
/// and covering every doc, with each term's best bound anywhere.
struct Segments<S> {
    starts: Vec<(Doc<S>, f64)>,
    best: Vec<f64>,
}

impl<S> Segments<S> {
    /// Piece `i` as `(first, last, bound)`.
    fn piece(&self, i: usize) -> (Doc<S>, Doc<S>, f64) {
        let (first, bound) = self.starts[i];
        let last = self.starts.get(i + 1).map_or(Doc::from_number(LAST), |n| {
            Doc::from_number(n.0.number() - 1)
        });
        (first, last, bound)
    }
}

/// The reads of a [`TextIndex`]. Docs come back in doc order and
/// rankings best first, by doc among equal scores.
pub struct TextRead<'a, S: 'static, Tok = Simple> {
    at: At<'a>,
    h: TextAt<S>,
    _t: PhantomData<fn() -> Tok>,
}

impl<S, Tok> Clone for TextRead<'_, S, Tok> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S, Tok> Copy for TextRead<'_, S, Tok> {}

impl<'a, S: 'static, Tok: Tokenizer> TextRead<'a, S, Tok> {
    pub(crate) fn new(h: TextAt<S>, at: At<'a>) -> Self {
        TextRead {
            at,
            h,
            _t: PhantomData,
        }
    }

    /// An amount in a tally keyspace, zero when absent.
    fn amount<K: OrderedCodec + Clone + Send + Sync + 'static>(
        &self,
        id: KeyspaceId<K, Tally>,
        key: &K,
    ) -> Result<Delta> {
        self.at.with(
            |s| Ok(s.get(id, key)?.map_or(0, |n| *n)),
            |tx| Ok(tx.keyspace(id).get(key)?.map_or(0, |n| *n)),
        )
    }

    /// Docs indexed.
    pub fn len(&self) -> Result<usize> {
        Ok(self.amount(self.h.corpus, &DOCS)?.max(0) as usize)
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Mean doc length in tokens.
    pub fn avg_len(&self) -> Result<f64> {
        let n = self.len()?;
        if n == 0 {
            return Ok(0.0);
        }
        Ok(self.amount(self.h.corpus, &TOTAL_LEN)? as f64 / n as f64)
    }

    /// A doc's length in tokens; zero if it has no text.
    pub fn doc_len(&self, doc: Doc<S>) -> Result<usize> {
        Ok(self.amount(self.h.lengths, &doc)?.max(0) as usize)
    }

    /// The hits of term `id` from doc `lo` to doc `hi`.
    fn hits(&self, id: u64, lo: Doc<S>, hi: Doc<S>) -> Result<Vec<Hit<S>>> {
        let mut rows = Vec::new();
        scan(self.at, self.h.postings, span(id, lo, hi), false, |k, n| {
            rows.push((k.1, *n, k.2));
            true
        })?;
        let mut out = Vec::new();
        fold(rows, &mut out);
        Ok(out)
    }

    /// The docs containing `term` with its frequency in each.
    pub fn postings(&self, term: &str) -> Result<Vec<(Doc<S>, usize)>> {
        let hits = self.hits(
            intern(term),
            Doc::from_number(FIRST),
            Doc::from_number(LAST),
        )?;
        Ok(hits
            .into_iter()
            .map(|(d, tf, _)| (d, tf as usize))
            .collect())
    }

    /// Docs containing `term`, from the term dictionary.
    pub fn doc_frequency(&self, term: &str) -> Result<usize> {
        Ok(self.amount(self.h.terms, &term.to_string())?.max(0) as usize)
    }

    /// Terms beginning with `prefix`, in term order, with their document
    /// frequencies. The prefix is matched as the tokenizer
    /// [normalizes](Tokenizer::normalize) it, here and in
    /// [`complete`](Self::complete) and [`prefix`](Self::prefix). Linear
    /// in the matching terms: never touches the postings.
    pub fn terms_with_prefix(&self, prefix: &str) -> Result<Vec<(String, usize)>> {
        let prefix = &*Tok::normalize(prefix);
        let mut all = Vec::new();
        let from = (Bound::Included(prefix.to_string()), Bound::Unbounded);
        scan(self.at, self.h.terms, from, false, |t, df| {
            if !t.starts_with(prefix) {
                return false;
            }
            if *df > 0 {
                all.push((t.clone(), *df as usize));
            }
            true
        })?;
        Ok(all)
    }

    /// The `k` most common terms beginning with `prefix`, with their
    /// document frequencies, most common first.
    pub fn complete(&self, prefix: &str, k: usize) -> Result<Vec<(String, usize)>> {
        let mut terms = self.terms_with_prefix(prefix)?;
        terms.sort_by(|(ta, da), (tb, db)| db.cmp(da).then_with(|| ta.cmp(tb)));
        terms.truncate(k);
        Ok(terms)
    }

    /// The docs containing `term`.
    pub fn term(&self, term: &str) -> Result<Bitmap<S>> {
        let hits = self.hits(
            intern(term),
            Doc::from_number(FIRST),
            Doc::from_number(LAST),
        )?;
        Ok(hits.into_iter().map(|h| h.0).collect())
    }

    /// The docs containing a term that begins with `prefix`: a search
    /// bar's last, unfinished word.
    pub fn prefix(&self, prefix: &str) -> Result<Bitmap<S>> {
        let mut all = Dense::new();
        for (term, _) in self.terms_with_prefix(prefix)? {
            let hits = self.hits(
                intern(&term),
                Doc::from_number(FIRST),
                Doc::from_number(LAST),
            )?;
            for (doc, _, _) in hits {
                all.insert(doc);
            }
        }
        Ok(all.finish())
    }

    /// The terms of `query`, each once.
    fn terms(query: &str) -> Vec<String> {
        let mut terms = Tok::tokenize(query);
        terms.sort();
        terms.dedup();
        terms
    }

    /// The docs containing every term of `query`; none for a query of
    /// no terms.
    pub fn matching(&self, query: &str) -> Result<Bitmap<S>> {
        let mut terms = Vec::new();
        for t in Self::terms(query) {
            let df = self.doc_frequency(&t)?;
            if df == 0 {
                return Ok(Bitmap::new());
            }
            terms.push((df, t));
        }
        terms.sort();
        let mut terms = terms.into_iter();
        let Some((_, first)) = terms.next() else {
            return Ok(Bitmap::new());
        };
        let mut hits = self.term(&first)?;
        for (_, t) in terms {
            if hits.is_empty() {
                break;
            }
            hits = hits.and(&self.term(&t)?);
        }
        Ok(hits)
    }

    /// The docs containing any term of `query`.
    pub fn matching_any(&self, query: &str) -> Result<Bitmap<S>> {
        let mut all = Dense::new();
        for t in Self::terms(query) {
            all.or(&self.term(&t)?);
        }
        Ok(all.finish())
    }

    /// The docs containing `term`, read through its postings a page at
    /// a time as they are sought: a [`DocSet`] to intersect with a
    /// filter without reading the whole list.
    pub fn cursor(&self, term: &str) -> Result<PostingCursor<'a, S>> {
        Ok(PostingCursor {
            at: self.at,
            postings: self.h.postings,
            term: intern(term),
            df: self.doc_frequency(term)? as u64,
            page: VecDeque::new(),
            next: Some(Doc::from_number(FIRST)),
        })
    }

    /// The terms of `query` the corpus has, with their idf. `None` for
    /// an empty corpus or a query of no known term.
    fn query(&self, query: &str) -> Result<Option<Query>> {
        let terms = Self::terms(query);
        let n = self.len()? as f64;
        if n == 0.0 || terms.is_empty() {
            return Ok(None);
        }
        let avg = self.avg_len()?;
        let mut q = Query {
            terms: Vec::with_capacity(terms.len()),
            avg,
        };
        for t in &terms {
            let df = self.doc_frequency(t)?;
            if df > 0 {
                let idf = ((n - df as f64 + 0.5) / (df as f64 + 0.5) + 1.0).ln();
                q.terms.push((intern(t), idf, df as u64));
            }
        }
        Ok((!q.terms.is_empty()).then_some(q))
    }

    /// The BM25 scores of `query` under `p` as a [`Scorer`], for
    /// [`top_scored`](super::top_scored) over any doc set. At a snapshot
    /// it bounds stretches of docs from the block index, so docs that
    /// cannot place are passed over unscored.
    pub fn scorer(&self, query: &str, p: Bm25) -> Result<Bm25Scorer<'a, S>> {
        let q = self.query(query)?;
        let mut terms = Vec::new();
        let mut avg = 0.0;
        let mut segments = None;
        if let Some(q) = q {
            avg = q.avg;
            for &(id, idf, df) in &q.terms {
                terms.push((
                    idf,
                    PostingCursor {
                        at: self.at,
                        postings: self.h.postings,
                        term: id,
                        df,
                        page: VecDeque::new(),
                        next: Some(Doc::from_number(FIRST)),
                    },
                ));
            }
            if let At::Snapshot(snap) = self.at {
                segments = self.segments(snap, &q, p)?;
            }
        } else {
            // nothing scores: one piece, bounded by zero
            segments = Some(Segments {
                starts: vec![(Doc::from_number(FIRST), 0.0)],
                best: Vec::new(),
            });
        }
        Ok(Bm25Scorer {
            p,
            avg,
            terms,
            segments,
        })
    }

    /// The `k` best docs for `query` under default [`Bm25`]: any term
    /// may match, and the score sums over matching terms.
    pub fn search(&self, query: &str, k: usize) -> Result<Vec<(Doc<S>, f64)>> {
        self.search_with(query, k, Bm25::default())
    }

    pub fn search_with(&self, query: &str, k: usize, p: Bm25) -> Result<Vec<(Doc<S>, f64)>> {
        self.ranked(query, k, p, None, false)
    }

    /// [`search`](Self::search) among the docs of `within` only: a
    /// ranked query under a filter.
    pub fn search_in(
        &self,
        query: &str,
        k: usize,
        within: &Bitmap<S>,
    ) -> Result<Vec<(Doc<S>, f64)>> {
        self.ranked(query, k, Bm25::default(), Some(within), false)
    }

    /// The `k` best docs for `query`, in `within` if given, best first
    /// and by doc among equals; with `ties`, followed by every other doc
    /// tied with the `k`th.
    pub(crate) fn ranked(
        &self,
        query: &str,
        k: usize,
        p: Bm25,
        within: Option<&Bitmap<S>>,
        ties: bool,
    ) -> Result<Vec<(Doc<S>, f64)>> {
        if k == 0 || within.is_some_and(Bitmap::is_empty) {
            return Ok(Vec::new());
        }
        let Some(q) = self.query(query)? else {
            return Ok(Vec::new());
        };
        let mut best = Best::new(k, ties);
        let walked = match self.at {
            At::Snapshot(snap) => self.top_k(snap, &q, p, within, &mut best)?,
            _ => false,
        };
        if !walked {
            // some run lacks its block index, or this is a transaction:
            // score everything. Each term's postings arrive in doc
            // order, so a term merges in linearly.
            let mut scores: Vec<(Doc<S>, f64)> = Vec::new();
            for &(id, idf, _) in &q.terms {
                let these = self
                    .hits(id, Doc::from_number(FIRST), Doc::from_number(LAST))?
                    .into_iter()
                    .filter(|h| within.is_none_or(|w| w.contains(h.0)))
                    .map(|(doc, tf, dl)| (doc, p.score(idf, f64::from(tf), f64::from(dl), q.avg)))
                    .collect();
                scores = merge_scores(scores, these);
            }
            for (doc, s) in scores {
                best.push(doc, s);
            }
        }
        Ok(best.finish())
    }

    /// The block bounds of `query` at `snap`; `None` if some run lacks
    /// its block index.
    ///
    /// A doc's score sums over query terms, and its frequency for a
    /// term sums over runs, so the bound over a doc range is the sum,
    /// over terms, of the score at the summed block maxima of that
    /// term's runs. Sweeping the block boundaries of every term gives
    /// the pieces on which that set of blocks is fixed.
    fn segments(&self, snap: &Snapshot<'_>, q: &Query, p: Bm25) -> Result<Option<Segments<S>>> {
        let runs = snap.runs_indexed::<Posting<S>, Tally, PostingBlocks<S>>(self.h.postings)?;
        let mut blocks: Vec<(usize, Block<S>)> = Vec::new();
        for run in &runs {
            let Some(index) = run.index() else {
                return Ok(None);
            };
            for (t, &(id, _, _)) in q.terms.iter().enumerate() {
                blocks.extend(index.blocks_for(id).iter().map(|b| (t, *b)));
            }
        }
        blocks.sort_by_key(|b| b.1.first);
        let mut points: Vec<Doc<S>> = blocks.iter().flat_map(|(_, b)| [b.first, b.last]).collect();
        points.sort();
        points.dedup();

        let mut starts = Vec::with_capacity(points.len() + 2);
        if points.first().is_none_or(|d| d.number() > FIRST) {
            starts.push((Doc::from_number(FIRST), 0.0));
        }
        let mut active: Vec<(usize, Block<S>)> = Vec::new();
        let mut per_term: Vec<(u32, u32)> = vec![(0, u32::MAX); q.terms.len()];
        let mut best: Vec<f64> = vec![0.0; q.terms.len()];
        let mut next = 0;
        // a block covering any doc between two points covers the first
        // of them, since its ends are points too
        for &pt in &points {
            while next < blocks.len() && blocks[next].1.first <= pt {
                active.push(blocks[next]);
                next += 1;
            }
            active.retain(|(_, b)| b.last >= pt);
            per_term.iter_mut().for_each(|e| *e = (0, u32::MAX));
            for (t, b) in &active {
                let e = &mut per_term[*t];
                e.0 += b.max_tf;
                e.1 = e.1.min(b.min_dl);
            }
            let mut ub = 0.0;
            for (t, &(tf, dl)) in per_term.iter().enumerate() {
                let b = p.bound(q.terms[t].1, tf, dl, q.avg);
                best[t] = best[t].max(b);
                ub += b;
            }
            starts.push((pt, ub));
        }
        if let Some(last) = points.last()
            && last.number() < LAST
        {
            // the last point's piece is that doc alone
            starts.push((Doc::from_number(last.number() + 1), 0.0));
        }
        Ok(Some(Segments { starts, best }))
    }

    /// Top-k by block maxima, offering `best` every doc that can place.
    /// Pieces of the doc space are visited best bound first and the
    /// walk stops once no remaining piece can reach the k-th score.
    /// `false` if some run lacks the index.
    fn top_k(
        &self,
        snap: &Snapshot<'_>,
        q: &Query,
        p: Bm25,
        within: Option<&Bitmap<S>>,
        best: &mut Best<S>,
    ) -> Result<bool> {
        let Some(segments) = self.segments(snap, q, p)? else {
            return Ok(false);
        };
        let mut pieces: Vec<(Doc<S>, Doc<S>, f64)> = (0..segments.starts.len())
            .map(|i| segments.piece(i))
            .filter(|p| p.2 > 0.0)
            .collect();
        pieces.sort_by(|a, b| b.2.total_cmp(&a.2));

        // MaxScore: terms in ascending order of best contribution. Once
        // the k-th score exceeds the summed bests of a prefix, a doc
        // holding only those terms cannot place, so they stop being
        // scanned and are merely probed for candidates the rest produce.
        let mut order: Vec<usize> = (0..q.terms.len()).collect();
        order.sort_by(|&a, &b| segments.best[a].total_cmp(&segments.best[b]));

        for (from, to, ub) in pieces {
            let threshold = best.threshold();
            // a hair over, against rounding: a score is summed in another
            // order than its bound
            if threshold.is_some_and(|t| ub * (1.0 + 1e-9) < t) {
                break;
            }
            if let Some(w) = within
                && w.first_at(from).is_none_or(|d| d > to)
            {
                continue;
            }
            let mut essential: Vec<bool> = vec![true; q.terms.len()];
            let mut acc = 0.0;
            for &t in &order {
                acc += segments.best[t];
                match threshold {
                    Some(th) if acc * (1.0 + 1e-9) < th => essential[t] = false,
                    _ => break,
                }
            }
            let mut scores: Vec<(Doc<S>, f64)> = Vec::new();
            for (t, &(id, idf, _)) in q.terms.iter().enumerate() {
                if !essential[t] {
                    continue;
                }
                let these = self
                    .hits(id, from, to)?
                    .into_iter()
                    .filter(|h| within.is_none_or(|w| w.contains(h.0)))
                    .map(|(doc, tf, dl)| (doc, p.score(idf, f64::from(tf), f64::from(dl), q.avg)))
                    .collect();
                scores = merge_scores(scores, these);
            }
            // complete each candidate with the terms not scanned
            for (t, &(id, idf, _)) in q.terms.iter().enumerate() {
                if essential[t] {
                    continue;
                }
                for (doc, s) in &mut scores {
                    if let Some(&(_, tf, dl)) = self.hits(id, *doc, *doc)?.first() {
                        *s += p.score(idf, f64::from(tf), f64::from(dl), q.avg);
                    }
                }
            }
            for (doc, s) in scores {
                best.push(doc, s);
            }
        }
        Ok(true)
    }
}

/// Postings per page a [`PostingCursor`] reads.
const PAGE: usize = 256;

/// One term's docs as a [`DocSet`]: see [`TextRead::cursor`].
pub struct PostingCursor<'a, S: 'static> {
    at: At<'a>,
    postings: KeyspaceId<Posting<S>, Tally>,
    term: u64,
    df: u64,
    /// Hits read and not yet passed.
    page: VecDeque<Hit<S>>,
    /// Where the page after this one starts; `None` past the last.
    next: Option<Doc<S>>,
}

impl<S: 'static> PostingCursor<'_, S> {
    /// The first hit at or after `from`.
    fn head(&mut self, from: Doc<S>) -> Result<Option<Hit<S>>> {
        loop {
            while let Some(&h) = self.page.front() {
                if h.0 >= from {
                    return Ok(Some(h));
                }
                self.page.pop_front();
            }
            let Some(next) = self.next else {
                return Ok(None);
            };
            self.read(next.max(from))?;
        }
    }

    /// The page of postings from doc `start`. A doc's rows are never
    /// split between pages: a full page leaves its last doc to the next.
    fn read(&mut self, start: Doc<S>) -> Result<()> {
        let mut rows: Vec<(Doc<S>, Delta, u32)> = Vec::with_capacity(PAGE);
        let range = span(self.term, start, Doc::from_number(LAST));
        scan(self.at, self.postings, range, false, |k, n| {
            rows.push((k.1, *n, k.2));
            rows.len() < PAGE
        })?;
        self.next = None;
        if rows.len() == PAGE {
            let last = rows[PAGE - 1].0;
            if rows[0].0 == last {
                // a page of one doc's rows: read the doc whole
                rows.clear();
                scan(
                    self.at,
                    self.postings,
                    span(self.term, last, last),
                    false,
                    |k, n| {
                        rows.push((k.1, *n, k.2));
                        true
                    },
                )?;
                self.next = last.number().checked_add(1).map(Doc::from_number);
            } else {
                rows.retain(|r| r.0 != last);
                self.next = Some(last);
            }
        }
        fold(rows, &mut self.page);
        Ok(())
    }
}

impl<S: 'static> DocSet<S> for PostingCursor<'_, S> {
    fn seek(&mut self, from: Doc<S>) -> Result<Option<Doc<S>>> {
        Ok(self.head(from)?.map(|h| h.0))
    }

    fn estimate(&self) -> u64 {
        self.df
    }
}

/// The BM25 scores of a query: see [`TextRead::scorer`].
pub struct Bm25Scorer<'a, S: 'static> {
    p: Bm25,
    avg: f64,
    terms: Vec<(f64, PostingCursor<'a, S>)>,
    segments: Option<Segments<S>>,
}

impl<S: 'static> Scorer<S> for Bm25Scorer<'_, S> {
    fn score(&mut self, doc: Doc<S>) -> Result<f32> {
        let mut s = 0.0;
        for (idf, postings) in &mut self.terms {
            if let Some((d, tf, dl)) = postings.head(doc)?
                && d == doc
            {
                s += self.p.score(*idf, f64::from(tf), f64::from(dl), self.avg);
            }
        }
        Ok(s as f32)
    }

    fn bound(&mut self, from: Doc<S>) -> Result<(Doc<S>, f32)> {
        let Some(segments) = &self.segments else {
            return Ok((Doc::from_number(LAST), f32::INFINITY));
        };
        let i = segments.starts.partition_point(|s| s.0 <= from) - 1;
        let (_, last, ub) = segments.piece(i);
        // a hair over, against rounding in the sums
        Ok((last, (ub * (1.0 + 1e-9)) as f32))
    }
}
