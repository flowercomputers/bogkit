//! Sets of doc numbers: [`Bitmap`], and the [`Container`]s it is kept
//! in.
//!
//! A doc number is 32 bits. Its high 16 pick a container and its low 16
//! are a member of it, as in a roaring bitmap: a container with few
//! members is a sorted array of them, one with many is 65536 bits. A set
//! is stored a container to a key, `(owner, high 16 bits) -> container`,
//! so a change rewrites one container and two sets intersect a container
//! at a time. A [`Bitmap`] holds its containers behind `Arc`s: one read
//! from a table is the store's own decoded copy, shared with every other
//! reader, until something changes it.

use std::{marker::PhantomData, sync::Arc};

use super::doc::Doc;
use crate::store::codec::{Codec, DecodeError, Layout, LayoutHash, ResidentSize};

/// The most members a container keeps as an array; more are kept as bits,
/// which cost the same from here up.
const ARRAY_MAX: usize = 4096;
const WORDS: usize = 1024;

/// The members of a set that share their high 16 bits, as their low 16.
///
/// The forms can be read but are made only here, which keeps an array
/// ascending and a `len` equal to its words' count. Two containers are
/// equal when they have the same members, whatever their forms: between
/// 2048 and 4096 members a container may be in either.
#[must_use]
#[derive(Clone, Debug)]
pub enum Container {
    /// Strictly ascending, at most 4096 of them.
    #[non_exhaustive]
    Array(Vec<u16>),
    #[non_exhaustive]
    Bits { len: u32, words: Box<[u64; WORDS]> },
}

impl PartialEq for Container {
    fn eq(&self, other: &Self) -> bool {
        use Container::{Array, Bits};
        match (self, other) {
            (Array(a), Array(b)) => a == b,
            (Bits { len: a, words: x }, Bits { len: b, words: y }) => a == b && x == y,
            (Array(a), bits @ Bits { len, .. }) | (bits @ Bits { len, .. }, Array(a)) => {
                a.len() == *len as usize && a.iter().all(|&x| bits.contains(x))
            }
        }
    }
}

impl Eq for Container {}

impl Default for Container {
    fn default() -> Self {
        Container::Array(Vec::new())
    }
}

fn zeroed() -> Box<[u64; WORDS]> {
    vec![0u64; WORDS]
        .into_boxed_slice()
        .try_into()
        .expect("WORDS long")
}

/// A container of `words`, as an array if it has few members.
fn settle(words: Box<[u64; WORDS]>) -> Container {
    let len: u32 = words.iter().map(|w| w.count_ones()).sum();
    if len as usize > ARRAY_MAX {
        return Container::Bits { len, words };
    }
    let mut out = Vec::with_capacity(len as usize);
    each_bit(&words[..], |x| out.push(x));
    Container::Array(out)
}

#[inline]
fn each_bit(words: &[u64], mut f: impl FnMut(u16)) {
    for (i, &w) in words.iter().enumerate() {
        let mut w = w;
        while w != 0 {
            f((i as u32 * 64 + w.trailing_zeros()) as u16);
            w &= w - 1;
        }
    }
}

impl Container {
    pub fn len(&self) -> usize {
        match self {
            Container::Array(a) => a.len(),
            Container::Bits { len, .. } => *len as usize,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn contains(&self, x: u16) -> bool {
        match self {
            Container::Array(a) => a.binary_search(&x).is_ok(),
            Container::Bits { words, .. } => words[x as usize >> 6] >> (x & 63) & 1 == 1,
        }
    }

    /// Add `x`; whether it was new.
    pub fn insert(&mut self, x: u16) -> bool {
        match self {
            Container::Array(a) => {
                let Err(at) = a.binary_search(&x) else {
                    return false;
                };
                if a.len() < ARRAY_MAX {
                    a.insert(at, x);
                    return true;
                }
                let mut words = zeroed();
                for &m in a.iter() {
                    words[m as usize >> 6] |= 1 << (m & 63);
                }
                words[x as usize >> 6] |= 1 << (x & 63);
                *self = Container::Bits {
                    len: ARRAY_MAX as u32 + 1,
                    words,
                };
                true
            }
            Container::Bits { len, words } => {
                let (w, bit) = (&mut words[x as usize >> 6], 1u64 << (x & 63));
                let new = *w & bit == 0;
                *w |= bit;
                *len += u32::from(new);
                new
            }
        }
    }

    /// Take `x` out; whether it was there.
    pub fn remove(&mut self, x: u16) -> bool {
        match self {
            Container::Array(a) => match a.binary_search(&x) {
                Ok(at) => {
                    a.remove(at);
                    true
                }
                Err(_) => false,
            },
            Container::Bits { len, words } => {
                let (w, bit) = (&mut words[x as usize >> 6], 1u64 << (x & 63));
                let was = *w & bit != 0;
                *w &= !bit;
                *len -= u32::from(was);
                // well under the line, so a set that hovers at it does
                // not change form with every write
                if was && (*len as usize) < ARRAY_MAX / 2 {
                    let mut out = Vec::with_capacity(*len as usize);
                    each_bit(&words[..], |x| out.push(x));
                    *self = Container::Array(out);
                }
                was
            }
        }
    }

    /// The least member at or after `from`.
    pub fn first_at(&self, from: u16) -> Option<u16> {
        match self {
            Container::Array(a) => {
                let at = a.partition_point(|&m| m < from);
                a.get(at).copied()
            }
            Container::Bits { words, .. } => {
                let mut i = from as usize >> 6;
                let mut w = words[i] & (!0u64 << (from & 63));
                loop {
                    if w != 0 {
                        return Some((i as u32 * 64 + w.trailing_zeros()) as u16);
                    }
                    i += 1;
                    if i == WORDS {
                        return None;
                    }
                    w = words[i];
                }
            }
        }
    }

    /// Every member, ascending.
    #[inline]
    pub fn for_each(&self, mut f: impl FnMut(u16)) {
        match self {
            Container::Array(a) => a.iter().for_each(|&x| f(x)),
            Container::Bits { words, .. } => each_bit(&words[..], f),
        }
    }

    /// Every member, ascending.
    pub fn to_vec(&self) -> Vec<u16> {
        let mut out = Vec::with_capacity(self.len());
        self.for_each(|x| out.push(x));
        out
    }

    fn words(&self) -> Box<[u64; WORDS]> {
        match self {
            Container::Array(a) => {
                let mut words = zeroed();
                for &m in a {
                    words[m as usize >> 6] |= 1 << (m & 63);
                }
                words
            }
            Container::Bits { words, .. } => words.clone(),
        }
    }

    /// The members of both.
    pub fn and(&self, other: &Container) -> Container {
        use Container::{Array, Bits};
        match (self, other) {
            (Array(a), Array(b)) => {
                let mut out = Vec::with_capacity(a.len().min(b.len()));
                intersect(a, b, |x| out.push(x));
                Array(out)
            }
            (Array(a), bits @ Bits { .. }) | (bits @ Bits { .. }, Array(a)) => {
                Array(a.iter().copied().filter(|&x| bits.contains(x)).collect())
            }
            (Bits { words: a, .. }, Bits { words: b, .. }) => {
                let mut words = zeroed();
                for i in 0..WORDS {
                    words[i] = a[i] & b[i];
                }
                settle(words)
            }
        }
    }

    /// How many members both have, without making the set of them.
    pub fn and_len(&self, other: &Container) -> usize {
        use Container::{Array, Bits};
        match (self, other) {
            (Array(a), Array(b)) => {
                let mut n = 0;
                intersect(a, b, |_| n += 1);
                n
            }
            (Array(a), bits @ Bits { .. }) | (bits @ Bits { .. }, Array(a)) => {
                a.iter().filter(|&&x| bits.contains(x)).count()
            }
            (Bits { words: a, .. }, Bits { words: b, .. }) => (0..WORDS)
                .map(|i| (a[i] & b[i]).count_ones() as usize)
                .sum(),
        }
    }

    /// The members of either.
    pub fn or(&self, other: &Container) -> Container {
        use Container::Array;
        match (self, other) {
            (Array(a), Array(b)) if a.len() + b.len() <= ARRAY_MAX => {
                let mut out = Vec::with_capacity(a.len() + b.len());
                let (mut i, mut j) = (0, 0);
                while i < a.len() && j < b.len() {
                    match a[i].cmp(&b[j]) {
                        std::cmp::Ordering::Less => {
                            out.push(a[i]);
                            i += 1;
                        }
                        std::cmp::Ordering::Greater => {
                            out.push(b[j]);
                            j += 1;
                        }
                        std::cmp::Ordering::Equal => {
                            out.push(a[i]);
                            i += 1;
                            j += 1;
                        }
                    }
                }
                out.extend_from_slice(&a[i..]);
                out.extend_from_slice(&b[j..]);
                Array(out)
            }
            (a, b) => {
                let mut words = a.words();
                b.or_into(&mut words);
                settle(words)
            }
        }
    }

    /// Set this container's members in `words`.
    pub(crate) fn or_into(&self, words: &mut [u64; WORDS]) {
        match self {
            Container::Array(a) => {
                for &m in a {
                    words[m as usize >> 6] |= 1 << (m & 63);
                }
            }
            Container::Bits { words: b, .. } => {
                for i in 0..WORDS {
                    words[i] |= b[i];
                }
            }
        }
    }

    /// This container's members that `other` lacks.
    pub fn and_not(&self, other: &Container) -> Container {
        use Container::{Array, Bits};
        match (self, other) {
            (Array(a), _) => Array(a.iter().copied().filter(|&x| !other.contains(x)).collect()),
            (Bits { words: a, .. }, Array(b)) => {
                let mut words = a.clone();
                for &m in b {
                    words[m as usize >> 6] &= !(1 << (m & 63));
                }
                settle(words)
            }
            (Bits { words: a, .. }, Bits { words: b, .. }) => {
                let mut words = zeroed();
                for i in 0..WORDS {
                    words[i] = a[i] & !b[i];
                }
                settle(words)
            }
        }
    }
}

/// The members of two ascending arrays that both hold. Where one is far
/// the shorter, each of its members is searched for in the other.
#[inline]
fn intersect(a: &[u16], b: &[u16], mut f: impl FnMut(u16)) {
    let (a, b) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if a.len() * 16 < b.len() {
        let mut rest = b;
        for &x in a {
            let at = rest.partition_point(|&m| m < x);
            rest = &rest[at..];
            if rest.first() == Some(&x) {
                f(x);
            }
        }
        return;
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                f(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
}

impl ResidentSize for Container {
    fn resident_size(&self) -> usize {
        size_of::<Self>()
            + match self {
                Container::Array(a) => a.capacity() * 2,
                Container::Bits { .. } => WORDS * 8,
            }
    }
}

impl Layout for Container {
    fn layout(l: &mut LayoutHash) {
        l.atom("container");
    }
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8], DecodeError> {
    if b.len() < n {
        return Err(DecodeError::UnexpectedEof);
    }
    let (head, rest) = b.split_at(n);
    *b = rest;
    Ok(head)
}

/// An array is a `0`, its length and its members; bits are a `1` and
/// the words. All little-endian: a container is never a key.
impl Codec for Container {
    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Container::Array(a) => {
                out.push(0);
                out.extend_from_slice(&(a.len() as u16).to_le_bytes());
                for x in a {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
            Container::Bits { words, .. } => {
                out.push(1);
                for w in words {
                    out.extend_from_slice(&w.to_le_bytes());
                }
            }
        }
    }

    fn decode(b: &mut &[u8]) -> Result<Self, DecodeError> {
        match take(b, 1)?[0] {
            0 => {
                let n = u16::from_le_bytes(take(b, 2)?.try_into().expect("two")) as usize;
                let bytes = take(b, n * 2)?;
                let (members, _) = bytes.as_chunks::<2>();
                let members: Vec<u16> = members.iter().map(|c| u16::from_le_bytes(*c)).collect();
                // lookups search the array, so one out of order would
                // silently lose members
                if n > ARRAY_MAX || !members.is_sorted_by(|a, b| a < b) {
                    return Err(DecodeError::Malformed("container array"));
                }
                Ok(Container::Array(members))
            }
            1 => {
                let bytes = take(b, WORDS * 8)?;
                let mut words = zeroed();
                for (w, c) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
                    *w = u64::from_le_bytes(*c);
                }
                let len = words.iter().map(|w| w.count_ones()).sum();
                Ok(Container::Bits { len, words })
            }
            tag => Err(DecodeError::InvalidTag {
                what: "container",
                tag,
            }),
        }
    }

    fn encode_size(&self) -> usize {
        match self {
            Container::Array(a) => 3 + a.len() * 2,
            Container::Bits { .. } => 1 + WORDS * 8,
        }
    }
}

/// A set of docs of the space `S`.
///
/// Sets of one space combine with [`and`](Self::and), [`or`](Self::or)
/// and [`and_not`](Self::and_not), a container at a time; sets of
/// different spaces do not combine, since a number means a different
/// doc in each.
#[must_use]
pub struct Bitmap<S> {
    /// By high bits, ascending; none empty.
    chunks: Vec<(u16, Arc<Container>)>,
    _s: PhantomData<fn() -> S>,
}

impl<S> Clone for Bitmap<S> {
    fn clone(&self) -> Self {
        Bitmap {
            chunks: self.chunks.clone(),
            _s: PhantomData,
        }
    }
}

impl<S> Default for Bitmap<S> {
    fn default() -> Self {
        Bitmap::new()
    }
}

impl<S> PartialEq for Bitmap<S> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.and_len(other) == self.len()
    }
}

impl<S> std::fmt::Debug for Bitmap<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.iter().map(Doc::number)).finish()
    }
}

impl<S> Bitmap<S> {
    pub fn new() -> Self {
        Bitmap {
            chunks: Vec::new(),
            _s: PhantomData,
        }
    }

    /// The set of containers `chunks`, which ascend by their high bits.
    pub(crate) fn from_chunks(chunks: Vec<(u16, Arc<Container>)>) -> Self {
        debug_assert!(chunks.windows(2).all(|w| w[0].0 < w[1].0));
        Bitmap {
            chunks: chunks.into_iter().filter(|(_, c)| !c.is_empty()).collect(),
            _s: PhantomData,
        }
    }

    pub(crate) fn chunks(&self) -> &[(u16, Arc<Container>)] {
        &self.chunks
    }

    /// How many containers hold the set: what reading it cost, where
    /// its docs are not walked.
    pub fn containers(&self) -> usize {
        self.chunks.len()
    }

    /// The members of chunk `hi`, the docs numbered `hi << 16` on, if
    /// the set has any there: for taking a set apart against another a
    /// container at a time (see [`SetIndexRead::each_chunk`]).
    ///
    /// [`SetIndexRead::each_chunk`]: super::SetIndexRead::each_chunk
    pub fn chunk(&self, hi: u16) -> Option<&Container> {
        let at = self.chunks.binary_search_by_key(&hi, |(h, _)| *h).ok()?;
        Some(&self.chunks[at].1)
    }

    /// How many docs.
    pub fn len(&self) -> u64 {
        self.chunks.iter().map(|(_, c)| c.len() as u64).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn contains(&self, doc: Doc<S>) -> bool {
        let (hi, lo) = split(doc.number());
        match self.chunks.binary_search_by_key(&hi, |(h, _)| *h) {
            Ok(at) => self.chunks[at].1.contains(lo),
            Err(_) => false,
        }
    }

    /// Add `doc`; whether it was new. Adding many in no order is what a
    /// [`Dense`] is for.
    pub fn insert(&mut self, doc: Doc<S>) -> bool {
        let (hi, lo) = split(doc.number());
        match self.chunks.binary_search_by_key(&hi, |(h, _)| *h) {
            Ok(at) => Arc::make_mut(&mut self.chunks[at].1).insert(lo),
            Err(at) => {
                self.chunks
                    .insert(at, (hi, Arc::new(Container::Array(vec![lo]))));
                true
            }
        }
    }

    /// Take `doc` out; whether it was there.
    pub fn remove(&mut self, doc: Doc<S>) -> bool {
        let (hi, lo) = split(doc.number());
        let Ok(at) = self.chunks.binary_search_by_key(&hi, |(h, _)| *h) else {
            return false;
        };
        if !self.chunks[at].1.contains(lo) {
            return false;
        }
        Arc::make_mut(&mut self.chunks[at].1).remove(lo);
        if self.chunks[at].1.is_empty() {
            self.chunks.remove(at);
        }
        true
    }

    /// The least doc at or after `from`.
    pub fn first_at(&self, from: Doc<S>) -> Option<Doc<S>> {
        let (hi, lo) = split(from.number());
        let at = self.chunks.partition_point(|(h, _)| *h < hi);
        let (h, c) = self.chunks.get(at)?;
        if *h == hi {
            if let Some(x) = c.first_at(lo) {
                return Some(join(hi, x));
            }
            let (h, c) = self.chunks.get(at + 1)?;
            return c.first_at(0).map(|x| join(*h, x));
        }
        c.first_at(0).map(|x| join(*h, x))
    }

    /// The least doc.
    pub fn first(&self) -> Option<Doc<S>> {
        self.first_at(Doc::from_number(0))
    }

    /// Every doc, ascending.
    pub fn iter(&self) -> impl Iterator<Item = Doc<S>> + '_ {
        self.chunks.iter().flat_map(|(hi, c)| {
            let members: Box<dyn Iterator<Item = u16> + '_> = match &**c {
                Container::Array(a) => Box::new(a.iter().copied()),
                bits @ Container::Bits { .. } => {
                    let mut next = bits.first_at(0);
                    Box::new(std::iter::from_fn(move || {
                        let x = next?;
                        next = x.checked_add(1).and_then(|n| bits.first_at(n));
                        Some(x)
                    }))
                }
            };
            members.map(move |lo| join(*hi, lo))
        })
    }

    /// Every doc, ascending, without an iterator between: the fastest
    /// way over a large set.
    #[inline]
    pub fn for_each(&self, mut f: impl FnMut(Doc<S>)) {
        for (hi, c) in &self.chunks {
            c.for_each(|lo| f(join(*hi, lo)));
        }
    }

    /// Every doc as its number, ascending.
    pub fn to_vec(&self) -> Vec<Doc<S>> {
        let mut out = Vec::with_capacity(self.len() as usize);
        self.for_each(|d| out.push(d));
        out
    }

    /// The docs in both.
    pub fn and(&self, other: &Bitmap<S>) -> Bitmap<S> {
        let mut out = Vec::new();
        both(&self.chunks, &other.chunks, |hi, a, b| {
            // a set intersected with itself, or with what it was read
            // from, is that container
            let c = if Arc::ptr_eq(a, b) {
                a.clone()
            } else {
                Arc::new(a.and(b))
            };
            if !c.is_empty() {
                out.push((hi, c));
            }
        });
        Bitmap {
            chunks: out,
            _s: PhantomData,
        }
    }

    /// How many docs are in both, without making the set of them.
    pub fn and_len(&self, other: &Bitmap<S>) -> u64 {
        let mut n = 0;
        both(&self.chunks, &other.chunks, |_, a, b| {
            n += if Arc::ptr_eq(a, b) {
                a.len()
            } else {
                a.and_len(b)
            } as u64;
        });
        n
    }

    /// Whether any doc is in both.
    pub fn intersects(&self, other: &Bitmap<S>) -> bool {
        self.and_len(other) > 0
    }

    /// The docs in either.
    pub fn or(&self, other: &Bitmap<S>) -> Bitmap<S> {
        let (a, b) = (&self.chunks, &other.chunks);
        let mut out = Vec::with_capacity(a.len().max(b.len()));
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            match a[i].0.cmp(&b[j].0) {
                std::cmp::Ordering::Less => {
                    out.push(a[i].clone());
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    out.push(b[j].clone());
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    let c = if Arc::ptr_eq(&a[i].1, &b[j].1) {
                        a[i].1.clone()
                    } else {
                        Arc::new(a[i].1.or(&b[j].1))
                    };
                    out.push((a[i].0, c));
                    i += 1;
                    j += 1;
                }
            }
        }
        out.extend_from_slice(&a[i..]);
        out.extend_from_slice(&b[j..]);
        Bitmap {
            chunks: out,
            _s: PhantomData,
        }
    }

    /// The docs in any of `sets`: one pass, however many there are.
    pub fn union<'a>(sets: impl IntoIterator<Item = &'a Bitmap<S>>) -> Bitmap<S>
    where
        S: 'a,
    {
        let mut dense = Dense::new();
        let mut sets = sets.into_iter();
        let Some(first) = sets.next() else {
            return Bitmap::new();
        };
        let Some(second) = sets.next() else {
            return first.clone();
        };
        dense.or(first);
        dense.or(second);
        for s in sets {
            dense.or(s);
        }
        dense.finish()
    }

    /// This set's docs that are not in `other`.
    pub fn and_not(&self, other: &Bitmap<S>) -> Bitmap<S> {
        let b = &other.chunks;
        let mut out = Vec::with_capacity(self.chunks.len());
        let mut j = 0;
        for (hi, c) in &self.chunks {
            while j < b.len() && b[j].0 < *hi {
                j += 1;
            }
            if j < b.len() && b[j].0 == *hi {
                if Arc::ptr_eq(c, &b[j].1) {
                    continue;
                }
                let left = c.and_not(&b[j].1);
                if !left.is_empty() {
                    out.push((*hi, Arc::new(left)));
                }
            } else {
                out.push((*hi, c.clone()));
            }
        }
        Bitmap {
            chunks: out,
            _s: PhantomData,
        }
    }
}

impl<S> FromIterator<Doc<S>> for Bitmap<S> {
    fn from_iter<I: IntoIterator<Item = Doc<S>>>(docs: I) -> Self {
        let mut dense = Dense::new();
        for d in docs {
            dense.insert(d);
        }
        dense.finish()
    }
}

impl<S> Extend<Doc<S>> for Bitmap<S> {
    fn extend<I: IntoIterator<Item = Doc<S>>>(&mut self, docs: I) {
        let mut dense = Dense::new();
        dense.or(self);
        for d in docs {
            dense.insert(d);
        }
        *self = dense.finish();
    }
}

#[inline]
fn split(n: u32) -> (u16, u16) {
    ((n >> 16) as u16, n as u16)
}

#[inline]
fn join<S>(hi: u16, lo: u16) -> Doc<S> {
    Doc::from_number(u32::from(hi) << 16 | u32::from(lo))
}

/// Visit the containers two sets both have, by high bits.
fn both(
    a: &[(u16, Arc<Container>)],
    b: &[(u16, Arc<Container>)],
    mut f: impl FnMut(u16, &Arc<Container>, &Arc<Container>),
) {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                f(a[i].0, &a[i].1, &b[j].1);
                i += 1;
                j += 1;
            }
        }
    }
}

/// A set being made: docs added in any order, each in constant time,
/// then [finished](Self::finish) into a [`Bitmap`]. What a set is built
/// in when it is not read from an index: mapped through a
/// [`Link`](super::Link), gathered by a scan, or the union of many.
pub struct Dense<S> {
    /// One slot per high 16 bits met so far.
    chunks: Vec<Option<Box<[u64; WORDS]>>>,
    _s: PhantomData<fn() -> S>,
}

impl<S> Default for Dense<S> {
    fn default() -> Self {
        Dense::new()
    }
}

impl<S> Dense<S> {
    pub fn new() -> Self {
        Dense {
            chunks: Vec::new(),
            _s: PhantomData,
        }
    }

    fn words(&mut self, hi: u16) -> &mut [u64; WORDS] {
        let hi = hi as usize;
        if self.chunks.len() <= hi {
            self.chunks.resize_with(hi + 1, || None);
        }
        self.chunks[hi].get_or_insert_with(zeroed)
    }

    #[inline]
    pub fn insert(&mut self, doc: Doc<S>) {
        let (hi, lo) = split(doc.number());
        if let Some(Some(words)) = self.chunks.get_mut(hi as usize) {
            words[lo as usize >> 6] |= 1 << (lo & 63);
            return;
        }
        self.words(hi)[lo as usize >> 6] |= 1 << (lo & 63);
    }

    #[inline]
    pub fn contains(&self, doc: Doc<S>) -> bool {
        let (hi, lo) = split(doc.number());
        match self.chunks.get(hi as usize) {
            Some(Some(words)) => words[lo as usize >> 6] >> (lo & 63) & 1 == 1,
            _ => false,
        }
    }

    /// Add every doc of `set`.
    pub fn or(&mut self, set: &Bitmap<S>) {
        for (hi, c) in set.chunks() {
            c.or_into(self.words(*hi));
        }
    }

    /// Add the members of one container, the docs of chunk `hi`: for
    /// gathering the containers [`SetIndexRead::each_chunk`] visits.
    ///
    /// [`SetIndexRead::each_chunk`]: super::SetIndexRead::each_chunk
    pub fn or_chunk(&mut self, hi: u16, c: &Container) {
        c.or_into(self.words(hi));
    }

    pub fn finish(self) -> Bitmap<S> {
        let mut out = Vec::new();
        for (hi, words) in self.chunks.into_iter().enumerate() {
            let Some(words) = words else { continue };
            let c = settle(words);
            if !c.is_empty() {
                out.push((hi as u16, Arc::new(c)));
            }
        }
        Bitmap {
            chunks: out,
            _s: PhantomData,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::store::codec::decode_all;

    enum S {}

    /// A fixed scramble: tests need spread, not chance.
    fn numbers(seed: u64, n: usize, below: u32) -> BTreeSet<u32> {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x % u64::from(below)) as u32
            })
            .collect()
    }

    fn bitmap(of: &BTreeSet<u32>) -> Bitmap<S> {
        of.iter().map(|&n| Doc::from_number(n)).collect()
    }

    fn plain(b: &Bitmap<S>) -> BTreeSet<u32> {
        b.iter().map(Doc::number).collect()
    }

    #[test]
    fn containers_are_equal_by_members_and_decode_only_what_is_encoded() {
        // 3000 members: bits once grown past the line and cut back, an
        // array when built up
        let mut cut = Container::default();
        for x in 0..5000u16 {
            cut.insert(x);
        }
        for x in 3000..5000u16 {
            cut.remove(x);
        }
        let mut built = Container::default();
        for x in 0..3000u16 {
            built.insert(x);
        }
        assert!(matches!(cut, Container::Bits { .. }));
        assert!(matches!(built, Container::Array(..)));
        assert_eq!(cut, built);
        assert_eq!(built, cut);
        built.remove(7);
        assert_ne!(cut, built);
        built.insert(4000);
        assert_ne!(cut, built, "as many members, not the same ones");

        let bytes = |members: &[u16]| {
            let mut out = vec![0];
            out.extend_from_slice(&(members.len() as u16).to_le_bytes());
            for x in members {
                out.extend_from_slice(&x.to_le_bytes());
            }
            out
        };
        let decode = |b: Vec<u8>| Container::decode(&mut &b[..]);
        assert_eq!(decode(bytes(&[1, 5, 9])).unwrap().to_vec(), [1, 5, 9]);
        for bad in [&[5u16, 1][..], &[1, 1], &(0..=4096).collect::<Vec<u16>>()] {
            assert!(matches!(
                decode(bytes(bad)),
                Err(DecodeError::Malformed("container array"))
            ));
        }
    }

    #[test]
    fn chunks_and_containers() {
        let set = bitmap(&BTreeSet::from([3, 70_000, 70_001, 200_000]));
        assert_eq!(set.containers(), 3);
        assert_eq!(set.chunk(1).map(Container::to_vec), Some(vec![4464, 4465]));
        assert_eq!(set.chunk(0).map(Container::to_vec), Some(vec![3]));
        assert!(set.chunk(2).is_none());
        assert_eq!(Bitmap::<S>::new().containers(), 0);
    }

    #[test]
    fn a_container_changes_form_at_the_line_and_keeps_its_members() {
        let mut c = Container::default();
        for x in 0..5000u16 {
            assert!(c.insert(x * 3));
            assert!(!c.insert(x * 3));
        }
        assert!(matches!(c, Container::Bits { len: 5000, .. }));
        assert!(c.contains(2997) && !c.contains(2998));
        assert_eq!(c.first_at(2998), Some(3000));
        assert_eq!(c.first_at(14998), None);
        for x in 0..4000u16 {
            assert!(c.remove(x * 3));
            assert!(!c.remove(x * 3));
        }
        assert!(matches!(c, Container::Array(_)));
        assert_eq!(c.len(), 1000);
        assert_eq!(c.first_at(0), Some(12000));
        assert_eq!(c.to_vec()[999], 14997);
    }

    #[test]
    fn containers_combine_alike_in_every_form() {
        let small = |seed| numbers(seed, 300, 65536);
        let large = |seed| numbers(seed, 30000, 65536);
        let make = |of: &BTreeSet<u32>| {
            let mut c = Container::default();
            for &x in of {
                c.insert(x as u16);
            }
            c
        };
        let few: BTreeSet<u32> = [7, 9000, 65535].into();
        for (a, b) in [
            (small(1), small(2)),
            (small(3), large(4)),
            (large(5), small(6)),
            (large(7), large(8)),
            (few.clone(), large(9)),
            (few, small(10)),
            (small(11), BTreeSet::new()),
        ] {
            let (ca, cb) = (make(&a), make(&b));
            let set = |c: &Container| c.to_vec().into_iter().map(u32::from).collect();
            let and: BTreeSet<u32> = a.intersection(&b).copied().collect();
            let or: BTreeSet<u32> = a.union(&b).copied().collect();
            let not: BTreeSet<u32> = a.difference(&b).copied().collect();
            assert_eq!(and, set(&ca.and(&cb)));
            assert_eq!(and.len(), ca.and_len(&cb));
            assert_eq!(or, set(&ca.or(&cb)));
            assert_eq!(not, set(&ca.and_not(&cb)));
            for c in [ca.and(&cb), ca.or(&cb), ca.and_not(&cb)] {
                assert_eq!(c.len() > ARRAY_MAX, matches!(c, Container::Bits { .. }));
                let mut bytes = Vec::new();
                c.encode(&mut bytes);
                assert_eq!(bytes.len(), c.encode_size());
                assert_eq!(decode_all::<Container>(&bytes).unwrap(), c);
            }
        }
        assert!(decode_all::<Container>(&[2]).is_err());
        assert!(decode_all::<Container>(&[0, 2, 0, 1]).is_err());
    }

    #[test]
    fn bitmaps_combine_across_containers() {
        let a = numbers(1, 50_000, 400_000);
        let b = numbers(2, 900, 400_000);
        let c: BTreeSet<u32> = (70_000..200_000).collect();
        for (x, y) in [(&a, &b), (&b, &a), (&a, &c), (&c, &b), (&c, &c)] {
            let (bx, by) = (bitmap(x), bitmap(y));
            assert_eq!(bx.len(), x.len() as u64);
            let and: BTreeSet<u32> = x.intersection(y).copied().collect();
            assert_eq!(plain(&bx.and(&by)), and);
            assert_eq!(bx.and_len(&by), and.len() as u64);
            assert_eq!(bx.intersects(&by), !and.is_empty());
            assert_eq!(plain(&bx.or(&by)), x.union(y).copied().collect());
            assert_eq!(plain(&bx.and_not(&by)), x.difference(y).copied().collect());
            assert_eq!(
                plain(&Bitmap::union([&bx, &by, &bx])),
                x.union(y).copied().collect()
            );
            let mut seen = Vec::new();
            bx.for_each(|d| seen.push(d.number()));
            assert_eq!(seen, x.iter().copied().collect::<Vec<_>>());
        }
        // a set and itself share their containers
        let ba = bitmap(&a);
        assert_eq!(ba.and(&ba), ba);
        assert!(ba.and_not(&ba).is_empty());
        assert_eq!(ba.or(&ba).len(), ba.len());
    }

    #[test]
    fn a_bitmap_finds_the_next_doc_and_takes_single_changes() {
        let mut b: Bitmap<S> = Bitmap::new();
        let doc = Doc::from_number;
        for n in [5, 70_000, 70_001, 300_000] {
            assert!(b.insert(doc(n)));
        }
        assert!(!b.insert(doc(5)));
        assert_eq!(b.first(), Some(doc(5)));
        assert_eq!(b.first_at(doc(6)), Some(doc(70_000)));
        assert_eq!(b.first_at(doc(70_002)), Some(doc(300_000)));
        assert_eq!(b.first_at(doc(300_001)), None);
        assert!(b.contains(doc(70_001)) && !b.contains(doc(70_002)));
        assert!(b.remove(doc(5)) && !b.remove(doc(5)));
        assert_eq!(b.first(), Some(doc(70_000)));
        assert_eq!(b.len(), 3);
        b.extend([doc(1), doc(2)]);
        assert_eq!(
            b.to_vec(),
            [1, 2, 70_000, 70_001, 300_000].map(doc).to_vec()
        );
    }
}
