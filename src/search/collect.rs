//! Collectors: what a query keeps of the docs that fit, and scorers.

use std::{cmp::Reverse, collections::BinaryHeap};

use crate::{error::Result, hash::SeededMap, schema::Data};

use super::{column::ColumnCursor, doc::Doc, docset::DocSet};

/// What a query keeps of the docs that fit it: a count, the best few,
/// a facet's tallies. Several collectors run in one pass over the docs
/// as a tuple of them, whose output is the tuple of theirs.
pub trait Collector<S> {
    type Output;

    /// Take one fitting doc. Docs arrive ascending.
    fn collect(&mut self, doc: Doc<S>) -> Result<()>;

    fn finish(self) -> Result<Self::Output>;
}

/// Run `collector` over every doc of `set`.
pub fn collect<S, C: Collector<S>>(mut set: impl DocSet<S>, mut collector: C) -> Result<C::Output> {
    set.each(|doc| collector.collect(doc))?;
    collector.finish()
}

macro_rules! tuple_collector {
    ($($name:ident $at:tt),+) => {
        impl<S, $($name: Collector<S>),+> Collector<S> for ($($name,)+) {
            type Output = ($($name::Output,)+);
            fn collect(&mut self, doc: Doc<S>) -> Result<()> {
                $(self.$at.collect(doc)?;)+
                Ok(())
            }
            fn finish(self) -> Result<Self::Output> {
                Ok(($(self.$at.finish()?,)+))
            }
        }
    };
}
tuple_collector!(A 0, B 1);
tuple_collector!(A 0, B 1, C 2);
tuple_collector!(A 0, B 1, C 2, D 3);
tuple_collector!(A 0, B 1, C 2, D 3, E 4);

/// How many docs fit.
#[derive(Default)]
pub struct Count(u64);

impl Count {
    pub fn new() -> Self {
        Count(0)
    }
}

impl<S> Collector<S> for Count {
    type Output = u64;
    fn collect(&mut self, _: Doc<S>) -> Result<()> {
        self.0 += 1;
        Ok(())
    }
    fn finish(self) -> Result<u64> {
        Ok(self.0)
    }
}

/// Every doc that fits, in doc order.
pub struct All<S>(Vec<Doc<S>>);

impl<S> All<S> {
    pub fn new() -> Self {
        All(Vec::new())
    }
}

impl<S> Default for All<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> Collector<S> for All<S> {
    type Output = Vec<Doc<S>>;
    fn collect(&mut self, doc: Doc<S>) -> Result<()> {
        self.0.push(doc);
        Ok(())
    }
    fn finish(self) -> Result<Vec<Doc<S>>> {
        Ok(self.0)
    }
}

/// The few least of many: a heap of at most `keep` entries whose top
/// is the greatest kept.
struct Least<T: Ord> {
    keep: usize,
    heap: BinaryHeap<T>,
}

impl<T: Ord> Least<T> {
    fn new(keep: usize) -> Self {
        Least {
            keep,
            heap: BinaryHeap::with_capacity(keep.min(1 << 16) + 1),
        }
    }

    /// Whether an entry would be kept: saves building one that would
    /// not.
    fn takes(&self, entry: &T) -> bool {
        self.keep > 0
            && (self.heap.len() < self.keep || self.heap.peek().is_some_and(|w| entry < w))
    }

    fn push(&mut self, entry: T) {
        if self.takes(&entry) {
            if self.heap.len() == self.keep {
                self.heap.pop();
            }
            self.heap.push(entry);
        }
    }

    fn into_sorted(self) -> Vec<T> {
        self.heap.into_sorted_vec()
    }
}

/// A sort key: a doc's value, docs without one after every doc with.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Key<V> {
    Value(V),
    Missing,
}

/// The docs kept for a page, least first in the page's order: by value,
/// or by value reversed.
enum Kept<S: 'static, T: Data> {
    Asc(Least<(Key<T>, Doc<S>)>),
    Desc(Least<(Key<Reverse<T>>, Doc<S>)>),
}

/// A page of the docs that fit, ordered by a [`Column`]'s value: the
/// `limit` docs after the first `offset`, ascending or descending,
/// docs without a value last and ties in doc order. Keeps
/// `offset + limit` docs however many fit.
///
/// [`Column`]: super::Column
pub struct TopBy<'a, S: 'static, T: Data> {
    column: ColumnCursor<'a, S, T>,
    offset: usize,
    kept: Kept<S, T>,
}

impl<'a, S: 'static, T: Data> TopBy<'a, S, T> {
    /// The `limit` docs of least value.
    pub fn asc(column: ColumnCursor<'a, S, T>, limit: usize) -> Self {
        TopBy {
            column,
            offset: 0,
            kept: Kept::Asc(Least::new(limit)),
        }
    }

    /// The `limit` docs of greatest value.
    pub fn desc(column: ColumnCursor<'a, S, T>, limit: usize) -> Self {
        TopBy {
            column,
            offset: 0,
            kept: Kept::Desc(Least::new(limit)),
        }
    }

    /// Skip the first `offset` docs of the order.
    #[must_use]
    pub fn offset(mut self, offset: usize) -> Self {
        let keep = match &mut self.kept {
            Kept::Asc(least) => &mut least.keep,
            Kept::Desc(least) => &mut least.keep,
        };
        *keep = *keep - self.offset + offset;
        self.offset = offset;
        self
    }
}

/// Keep `doc` under `value` if it is among the least, cloning the value
/// only then: most docs of a long list are not kept. `beats` says
/// whether a value comes before the worst one kept.
fn keep<S, T: Clone, V: Ord>(
    least: &mut Least<(Key<V>, Doc<S>)>,
    doc: Doc<S>,
    value: Option<&T>,
    beats: impl Fn(&T, &V) -> bool,
    key: impl Fn(T) -> V,
) {
    if let (Some(v), Some((Key::Value(worst), _))) = (value, least.heap.peek())
        && least.heap.len() == least.keep
        && !beats(v, worst)
    {
        return;
    }
    let value = value.map_or(Key::Missing, |v| Key::Value(key(v.clone())));
    least.push((value, doc));
}

fn page<S, V: Ord, T>(
    least: Least<(Key<V>, Doc<S>)>,
    offset: usize,
    value: impl Fn(V) -> T,
) -> Vec<(Doc<S>, Option<T>)> {
    let page = least.into_sorted().into_iter().skip(offset);
    page.map(|(key, doc)| match key {
        Key::Value(v) => (doc, Some(value(v))),
        Key::Missing => (doc, None),
    })
    .collect()
}

impl<S: 'static, T: Data> Collector<S> for TopBy<'_, S, T> {
    type Output = Vec<(Doc<S>, Option<T>)>;

    fn collect(&mut self, doc: Doc<S>) -> Result<()> {
        let value = self.column.get(doc)?;
        match &mut self.kept {
            Kept::Asc(least) => keep(least, doc, value, |v, worst| v < worst, |v| v),
            Kept::Desc(least) => keep(least, doc, value, |v, worst| *v > worst.0, Reverse),
        }
        Ok(())
    }

    fn finish(self) -> Result<Self::Output> {
        Ok(match self.kept {
            Kept::Asc(least) => page(least, self.offset, |v| v),
            Kept::Desc(least) => page(least, self.offset, |Reverse(v)| v),
        })
    }
}

/// How many of the docs that fit have each value of a [`Column`]: a
/// facet counted doc by doc, for a result small beside the index. (A
/// facet over a [`SetIndex`] is counted set by set instead, by
/// [`counts_in`] and [`top_in`], which suits a large result.)
///
/// Gives the values with their counts, most common first and by value
/// among equals; all of them, or the first `n` with [`top`](Self::top).
///
/// [`Column`]: super::Column
/// [`SetIndex`]: super::SetIndex
/// [`counts_in`]: super::SetIndexRead::counts_in
/// [`top_in`]: super::RankedSetIndexRead::top_in
pub struct Facet<'a, S: 'static, T: Data> {
    column: ColumnCursor<'a, S, T>,
    counts: SeededMap<T, u64>,
    top: Option<usize>,
}

impl<'a, S: 'static, T: Data + std::hash::Hash> Facet<'a, S, T> {
    pub fn new(column: ColumnCursor<'a, S, T>) -> Self {
        Facet {
            column,
            counts: SeededMap::default(),
            top: None,
        }
    }

    /// Only the `n` most common values.
    #[must_use]
    pub fn top(mut self, n: usize) -> Self {
        self.top = Some(n);
        self
    }
}

impl<S: 'static, T: Data + std::hash::Hash> Collector<S> for Facet<'_, S, T> {
    type Output = Vec<(T, u64)>;

    fn collect(&mut self, doc: Doc<S>) -> Result<()> {
        if let Some(v) = self.column.get(doc)? {
            match self.counts.get_mut(v) {
                Some(n) => *n += 1,
                None => {
                    self.counts.insert(v.clone(), 1);
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Self::Output> {
        let mut all: Vec<(T, u64)> = self.counts.into_iter().collect();
        all.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        all.truncate(self.top.unwrap_or(usize::MAX));
        Ok(all)
    }
}

/// The least and greatest value of a [`Column`] among the docs that
/// fit: a slider's ends. `None` when none of them has a value.
///
/// [`Column`]: super::Column
pub struct Span<'a, S: 'static, T: Data> {
    column: ColumnCursor<'a, S, T>,
    span: Option<(T, T)>,
}

impl<'a, S: 'static, T: Data> Span<'a, S, T> {
    pub fn new(column: ColumnCursor<'a, S, T>) -> Self {
        Span { column, span: None }
    }
}

impl<S: 'static, T: Data> Collector<S> for Span<'_, S, T> {
    type Output = Option<(T, T)>;

    fn collect(&mut self, doc: Doc<S>) -> Result<()> {
        let Some(v) = self.column.get(doc)? else {
            return Ok(());
        };
        match &mut self.span {
            None => self.span = Some((v.clone(), v.clone())),
            Some((lo, hi)) => {
                if v < lo {
                    *lo = v.clone();
                } else if v > hi {
                    *hi = v.clone();
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Self::Output> {
        Ok(self.span)
    }
}

/// A score per doc: what a ranked query orders by. BM25 over a text
/// index is one; so is anything computed from columns.
pub trait Scorer<S> {
    /// `doc`'s score. Docs are asked for ascending.
    fn score(&mut self, doc: Doc<S>) -> Result<f32>;

    /// The last doc of a stretch starting at `from`, and a score no
    /// doc of the stretch exceeds: what lets [`top_scored`] pass over
    /// docs that cannot place. The default knows no bound.
    fn bound(&mut self, _from: Doc<S>) -> Result<(Doc<S>, f32)> {
        Ok((Doc::from_number(u32::MAX), f32::INFINITY))
    }
}

impl<S, T: Scorer<S> + ?Sized> Scorer<S> for &mut T {
    fn score(&mut self, doc: Doc<S>) -> Result<f32> {
        (**self).score(doc)
    }
    fn bound(&mut self, from: Doc<S>) -> Result<(Doc<S>, f32)> {
        (**self).bound(from)
    }
}

impl<S, T: Scorer<S> + ?Sized> Scorer<S> for Box<T> {
    fn score(&mut self, doc: Doc<S>) -> Result<f32> {
        (**self).score(doc)
    }
    fn bound(&mut self, from: Doc<S>) -> Result<(Doc<S>, f32)> {
        (**self).bound(from)
    }
}

/// A score with its doc, ordered best first: by score descending, then
/// by doc.
struct Scored<S>(f32, Doc<S>);

impl<S> PartialEq for Scored<S> {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}
impl<S> Eq for Scored<S> {}
impl<S> PartialOrd for Scored<S> {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl<S> Ord for Scored<S> {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        o.0.total_cmp(&self.0).then_with(|| self.1.cmp(&o.1))
    }
}

/// The `k` best-scoring docs of `set`, best first and in doc order
/// among equals. Where the scorer gives [bounds](Scorer::bound), a
/// stretch of docs that cannot reach the `k`th best score so far is
/// skipped without scoring any of it.
pub fn top_scored<S>(
    mut set: impl DocSet<S>,
    mut scorer: impl Scorer<S>,
    k: usize,
) -> Result<Vec<(Doc<S>, f32)>> {
    let mut best: Least<Scored<S>> = Least::new(k);
    if k == 0 {
        return Ok(Vec::new());
    }
    let mut from = Doc::from_number(0);
    // the stretch the last bound covers
    let mut stretch: Option<(Doc<S>, f32)> = None;
    while let Some(doc) = set.seek(from)? {
        let next = |d: Doc<S>| d.number().checked_add(1).map(Doc::from_number);
        let full = best.heap.len() == k;
        if full {
            let (end, bound) = match stretch {
                Some(s) if doc <= s.0 => s,
                _ => {
                    let s = scorer.bound(doc)?;
                    stretch = Some(s);
                    s
                }
            };
            // a tie with the worst kept loses to it on doc order
            if best.heap.peek().is_some_and(|w| bound <= w.0) {
                match next(end.max(doc)) {
                    Some(n) => from = n,
                    None => break,
                }
                continue;
            }
        }
        best.push(Scored(scorer.score(doc)?, doc));
        match next(doc) {
            Some(n) => from = n,
            None => break,
        }
    }
    Ok(best.into_sorted().into_iter().map(|s| (s.1, s.0)).collect())
}

/// The `k` best-scoring docs that fit, as a [`Collector`]: scores
/// every one of them, where [`top_scored`] can skip.
pub struct TopScored<S, Sc> {
    scorer: Sc,
    best: Least<Scored<S>>,
}

impl<S, Sc: Scorer<S>> TopScored<S, Sc> {
    pub fn new(scorer: Sc, k: usize) -> Self {
        TopScored {
            scorer,
            best: Least::new(k),
        }
    }
}

impl<S, Sc: Scorer<S>> Collector<S> for TopScored<S, Sc> {
    type Output = Vec<(Doc<S>, f32)>;

    fn collect(&mut self, doc: Doc<S>) -> Result<()> {
        self.best.push(Scored(self.scorer.score(doc)?, doc));
        Ok(())
    }

    fn finish(self) -> Result<Self::Output> {
        Ok(self
            .best
            .into_sorted()
            .into_iter()
            .map(|s| (s.1, s.0))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::Bitmap;

    struct S;

    /// Scores a doc by its number's low digits, in stretches of 100
    /// docs with exact bounds.
    struct Digits {
        scored: usize,
    }

    fn digits(n: u32) -> f32 {
        ((n * 7919) % 1000) as f32
    }

    impl Scorer<S> for Digits {
        fn score(&mut self, doc: Doc<S>) -> Result<f32> {
            self.scored += 1;
            Ok(digits(doc.number()))
        }
        fn bound(&mut self, from: Doc<S>) -> Result<(Doc<S>, f32)> {
            let start = from.number() / 100 * 100;
            let max = (start..start + 100).map(digits).fold(0.0, f32::max);
            Ok((Doc::from_number(start + 99), max))
        }
    }

    #[test]
    fn top_scored_agrees_with_scoring_everything() {
        let set: Bitmap<S> = (0..50_000).step_by(3).map(Doc::from_number).collect();
        let mut all: Vec<(Doc<S>, f32)> = set.iter().map(|d| (d, digits(d.number()))).collect();
        all.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for k in [0, 1, 10, 100] {
            let mut scorer = Digits { scored: 0 };
            let got = top_scored(&set, &mut scorer, k).unwrap();
            assert_eq!(got, all[..k]);
            let exhaustive = collect(&set, TopScored::new(Digits { scored: 0 }, k)).unwrap();
            assert_eq!(exhaustive, all[..k]);
        }
        let mut scorer = Digits { scored: 0 };
        top_scored(&set, &mut scorer, 10).unwrap();
        assert!(scorer.scored < set.len() as usize);
    }

    #[test]
    fn collectors_run_together() {
        let set: Bitmap<S> = [5, 1, 9].into_iter().map(Doc::from_number).collect();
        let (n, all) = collect(&set, (Count::new(), All::new())).unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            all.iter().map(|d| d.number()).collect::<Vec<_>>(),
            [1, 5, 9]
        );
    }
}
