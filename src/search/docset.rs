//! [`DocSet`]: a set of docs read in order, and its combinators.

use crate::error::Result;

use super::{bitmap::Bitmap, doc::Doc};

/// A set of docs of `S` read in ascending order by seeking: what a
/// filter is to a query. A [`Bitmap`] is one, so is a text index's
/// posting list, and so are their intersections, unions and
/// differences, which are taken as they are read and build nothing.
///
/// Bitmaps have their own [`and`](Bitmap::and), [`or`](Bitmap::or) and
/// [`and_not`](Bitmap::and_not) that give bitmaps, and those are faster
/// when every side is one. This is for the sides that are not, and for
/// reading a few docs of a large combination.
pub trait DocSet<S> {
    /// The first doc at or after `from`. A seek never goes back: each
    /// call's `from` is at least the last one's.
    fn seek(&mut self, from: Doc<S>) -> Result<Option<Doc<S>>>;

    /// About how many docs the set holds, and no fewer: what an
    /// intersection orders its sides by.
    fn estimate(&self) -> u64;

    /// The docs also in `other`.
    fn and<O: DocSet<S>>(self, other: O) -> And<Self, O>
    where
        Self: Sized,
    {
        And(self, other)
    }

    /// The docs in either.
    fn or<O: DocSet<S>>(self, other: O) -> Or<S, Self, O>
    where
        Self: Sized,
    {
        Or {
            a: self,
            b: other,
            heads: None,
        }
    }

    /// The docs not in `other`.
    fn and_not<O: DocSet<S>>(self, other: O) -> AndNot<Self, O>
    where
        Self: Sized,
    {
        AndNot(self, other)
    }

    /// Visit every doc, ascending.
    fn each(&mut self, mut f: impl FnMut(Doc<S>) -> Result<()>) -> Result<()>
    where
        Self: Sized,
    {
        let mut from = Doc::from_number(0);
        while let Some(doc) = self.seek(from)? {
            f(doc)?;
            match doc.number().checked_add(1) {
                Some(n) => from = Doc::from_number(n),
                None => break,
            }
        }
        Ok(())
    }

    /// The set as a bitmap.
    fn to_bitmap(&mut self) -> Result<Bitmap<S>>
    where
        Self: Sized,
    {
        let mut all = Vec::new();
        self.each(|doc| {
            all.push(doc);
            Ok(())
        })?;
        Ok(all.into_iter().collect())
    }
}

impl<S> DocSet<S> for &Bitmap<S> {
    fn seek(&mut self, from: Doc<S>) -> Result<Option<Doc<S>>> {
        Ok(self.first_at(from))
    }
    fn estimate(&self) -> u64 {
        self.len()
    }
}

/// A bitmap's docs as a [`DocSet`] to combine by method: see
/// [`Bitmap::docs`].
pub struct BitmapDocs<'a, S>(&'a Bitmap<S>);

impl<S> Bitmap<S> {
    /// The bitmap as a [`DocSet`] whose `and`, `or` and `and_not` are
    /// the lazy ones, taking any doc set, where the bitmap's own take a
    /// bitmap and give one.
    pub fn docs(&self) -> BitmapDocs<'_, S> {
        BitmapDocs(self)
    }
}

impl<S> DocSet<S> for BitmapDocs<'_, S> {
    fn seek(&mut self, from: Doc<S>) -> Result<Option<Doc<S>>> {
        Ok(self.0.first_at(from))
    }
    fn estimate(&self) -> u64 {
        self.0.len()
    }
}

impl<S, T: DocSet<S> + ?Sized> DocSet<S> for Box<T> {
    fn seek(&mut self, from: Doc<S>) -> Result<Option<Doc<S>>> {
        (**self).seek(from)
    }
    fn estimate(&self) -> u64 {
        (**self).estimate()
    }
}

/// See [`DocSet::and`].
pub struct And<A, B>(A, B);

impl<S, A: DocSet<S>, B: DocSet<S>> DocSet<S> for And<A, B> {
    fn seek(&mut self, mut from: Doc<S>) -> Result<Option<Doc<S>>> {
        loop {
            let Some(a) = self.0.seek(from)? else {
                return Ok(None);
            };
            match self.1.seek(a)? {
                None => return Ok(None),
                Some(b) if b == a => return Ok(Some(a)),
                Some(b) => from = b,
            }
        }
    }
    fn estimate(&self) -> u64 {
        self.0.estimate().min(self.1.estimate())
    }
}

/// The docs in every one of some sets: [`DocSet::and`] over any
/// number, led by the smallest.
pub struct AndAll<'a, S>(Vec<Box<dyn DocSet<S> + 'a>>);

impl<'a, S> AndAll<'a, S> {
    /// # Panics
    ///
    /// If `sets` is empty: the docs in every one of no sets would be
    /// every doc there is, which this does not know.
    pub fn new(mut sets: Vec<Box<dyn DocSet<S> + 'a>>) -> Self {
        assert!(!sets.is_empty(), "an intersection of no sets");
        sets.sort_by_key(DocSet::estimate);
        AndAll(sets)
    }
}

impl<S> DocSet<S> for AndAll<'_, S> {
    fn seek(&mut self, mut from: Doc<S>) -> Result<Option<Doc<S>>> {
        'lead: loop {
            let Some(doc) = self.0[0].seek(from)? else {
                return Ok(None);
            };
            for other in &mut self.0[1..] {
                match other.seek(doc)? {
                    None => return Ok(None),
                    Some(d) if d == doc => {}
                    Some(d) => {
                        from = d;
                        continue 'lead;
                    }
                }
            }
            return Ok(Some(doc));
        }
    }
    fn estimate(&self) -> u64 {
        self.0[0].estimate()
    }
}

/// See [`DocSet::or`].
pub struct Or<S, A, B> {
    a: A,
    b: B,
    /// Where each side stood after the last seek.
    heads: Option<(Option<Doc<S>>, Option<Doc<S>>)>,
}

impl<S, A: DocSet<S>, B: DocSet<S>> DocSet<S> for Or<S, A, B> {
    fn seek(&mut self, from: Doc<S>) -> Result<Option<Doc<S>>> {
        // a side already at or past `from` need not move
        let (mut a, mut b) = (None, None);
        let (mut seek_a, mut seek_b) = (true, true);
        if let Some((ha, hb)) = self.heads {
            if ha.is_none_or(|d| d >= from) {
                (a, seek_a) = (ha, false);
            }
            if hb.is_none_or(|d| d >= from) {
                (b, seek_b) = (hb, false);
            }
        }
        if seek_a {
            a = self.a.seek(from)?;
        }
        if seek_b {
            b = self.b.seek(from)?;
        }
        self.heads = Some((a, b));
        Ok(match (a, b) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        })
    }
    fn estimate(&self) -> u64 {
        self.a.estimate().saturating_add(self.b.estimate())
    }
}

/// See [`DocSet::and_not`].
pub struct AndNot<A, B>(A, B);

impl<S, A: DocSet<S>, B: DocSet<S>> DocSet<S> for AndNot<A, B> {
    fn seek(&mut self, mut from: Doc<S>) -> Result<Option<Doc<S>>> {
        loop {
            let Some(a) = self.0.seek(from)? else {
                return Ok(None);
            };
            if self.1.seek(a)? != Some(a) {
                return Ok(Some(a));
            }
            match a.number().checked_add(1) {
                Some(n) => from = Doc::from_number(n),
                None => return Ok(None),
            }
        }
    }
    fn estimate(&self) -> u64 {
        self.0.estimate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct S;

    fn set(docs: &[u32]) -> Bitmap<S> {
        docs.iter().map(|&n| Doc::from_number(n)).collect()
    }

    fn numbers(mut s: impl DocSet<S>) -> Vec<u32> {
        s.to_bitmap().unwrap().iter().map(Doc::number).collect()
    }

    #[test]
    fn combinators_agree_with_bitmaps() {
        let a = set(&[1, 2, 3, 70_000, 70_001, 200_000]);
        let b = set(&[2, 3, 4, 70_001, 300_000]);
        let c = set(&[3, 70_001, 200_000, 300_000]);
        assert_eq!(numbers(a.docs().and(&b)), [2, 3, 70_001]);
        assert_eq!(numbers(a.docs().and(&b)), numbers(&a.and(&b)));
        assert_eq!(numbers(a.docs().or(&b)), numbers(&a.or(&b)));
        assert_eq!(numbers(a.docs().and_not(&b)), numbers(&a.and_not(&b)));
        assert_eq!(numbers(a.docs().or(&b).and_not(&c)), [1, 2, 4, 70_000]);
        let all = AndAll::new(vec![Box::new(&a), Box::new(&b), Box::new(&c)]);
        assert_eq!(numbers(all), [3, 70_001]);
        assert_eq!(a.docs().and(&c).estimate(), 4);
    }
}
