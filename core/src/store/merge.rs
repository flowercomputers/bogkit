use std::{borrow::Cow, convert::Infallible};

use crate::dataflow::Delta;
use crate::store::codec::{Codec, DecodeError, LayoutHash, Trust, decode_all_in};
use crate::store::varint;

pub enum ValOp<M: Merge> {
    Store(M::Value),
    // todo: Remove modify
    Modify(M::Diff),
    Delete,
}

pub trait Merge: 'static {
    type Diff: 'static + Clone + Send;
    type Value: Clone + Send;

    fn base() -> Self::Value;
    fn merge<'a>(val: &mut Self::Value, diffs: impl Iterator<Item = Cow<'a, Self::Diff>>);
    fn combine<'a>(old: &mut Self::Diff, new: impl Iterator<Item = Cow<'a, Self::Diff>>);
    fn scale(diff: &mut Self::Diff, times: Delta);

    /// How values of this type combine, as part of a keyspace's
    /// recorded [layout](crate::store::codec::Layout): two merge types
    /// that write the same kind keep a keyspace the same way. The
    /// value's own layout is recorded beside it.
    fn kind(l: &mut LayoutHash);

    /// A value as tables keep it: its [`Codec`] encoding, unless the
    /// merge knows a tighter one for the values it makes.
    #[doc(hidden)]
    fn encode_stored(value: &Self::Value, out: &mut Vec<u8>)
    where
        Self::Value: Codec,
    {
        value.encode(out)
    }
    /// The value `stored` is the whole encoding of, [trusted](Trust)
    /// as far as the caller can vouch for the bytes.
    #[doc(hidden)]
    fn decode_stored(stored: &[u8], trust: Trust) -> Result<Self::Value, DecodeError>
    where
        Self::Value: Codec,
    {
        decode_all_in(stored, trust)
    }

    /// Optional fast path for determining when a value should automatically be considered deleted
    fn consider_delete(_val: &Self::Value) -> bool {
        false
    }
    /// Optional fast path for determining if a diff is a no-op
    fn noop(_diff: &Self::Diff) -> bool {
        false
    }

    /// Whether a keyspace of this type is additive: what is written to a
    /// key is an amount, and the key's value is the sum of every amount
    /// written, absent when [`consider_delete`](Self::consider_delete)
    /// says so. Writes to an additive keyspace are blind: nothing is read
    /// to make them, there are no deletes, and writes to a key in
    /// different transactions are summed when they are read or folded
    /// together. See [`Tally`].
    const ADDITIVE: bool = false;

    /// For an additive type, add `amount` to `sum`. The order amounts are
    /// added in must not matter.
    fn add(_sum: &mut Self::Value, _amount: &Self::Value) {
        unreachable!("only additive keyspaces sum their values")
    }
}

/// A count kept additively: each write is an amount to add, made without
/// reading the count, and a count of zero is absent. What
/// [arrangements](crate::dataflow::state::Arrangement) and
/// [multisets](crate::source::Multiset) are kept as.
pub enum Tally {}

impl Merge for Tally {
    type Diff = Delta;
    type Value = Delta;
    const ADDITIVE: bool = true;
    fn base() -> Delta {
        0
    }
    fn kind(l: &mut LayoutHash) {
        l.atom("tally");
    }
    /// Most counts are one, or small: a varint of the count with its
    /// sign moved to the low bit, so `1` and `-1` are a byte each.
    fn encode_stored(value: &Delta, out: &mut Vec<u8>) {
        varint::put(out, ((value << 1) ^ (value >> 63)) as u64);
    }
    fn decode_stored(stored: &[u8], _: Trust) -> Result<Delta, DecodeError> {
        let mut at = 0;
        let n = varint::take(stored, stored.len(), &mut at).ok_or(DecodeError::UnexpectedEof)?;
        if at != stored.len() {
            return Err(DecodeError::TrailingBytes {
                remaining: stored.len() - at,
            });
        }
        Ok((n >> 1) as i64 ^ -((n & 1) as i64))
    }
    #[inline]
    fn merge<'a>(val: &mut Delta, diffs: impl Iterator<Item = Cow<'a, Delta>>) {
        for d in diffs {
            Self::add(val, &d);
        }
    }
    #[inline]
    fn combine<'a>(old: &mut Delta, new: impl Iterator<Item = Cow<'a, Delta>>) {
        for d in new {
            Self::add(old, &d);
        }
    }
    fn scale(d: &mut Delta, n: Delta) {
        *d = d.checked_mul(n).expect("multiplicity overflowed");
    }
    #[inline]
    fn consider_delete(val: &Delta) -> bool {
        *val == 0
    }
    #[inline]
    fn noop(diff: &Delta) -> bool {
        *diff == 0
    }
    #[inline]
    fn add(sum: &mut Delta, amount: &Delta) {
        *sum = sum.checked_add(*amount).expect("multiplicity overflowed");
    }
}

impl Merge for () {
    type Diff = ();
    type Value = ();
    fn base() -> Self::Value {}
    fn merge<'a>(_: &mut Self::Value, _: impl Iterator<Item = Cow<'a, Self::Diff>>) {}
    fn combine<'a>(_: &mut Self::Diff, _: impl Iterator<Item = Cow<'a, Self::Diff>>) {}
    fn scale(_: &mut Self::Diff, _: Delta) {}
    fn kind(l: &mut LayoutHash) {
        l.atom("unit");
    }
}

macro_rules! impl_int_merge {
    ($($t:ty),* $(,)?) => {$(
        impl Merge for $t {
            type Diff = $t;
            type Value = $t;
            fn base() -> $t {
                0
            }
            #[inline]
            fn merge<'a>(val: &mut $t, diffs: impl Iterator<Item = Cow<'a, $t>>) {
                *val += diffs.map(|d| *d).sum::<$t>();
            }
            #[inline]
            fn combine<'a>(old: &mut $t, new: impl Iterator<Item = Cow<'a, $t>>) {
                *old += new.map(|d| *d).sum::<$t>();
            }
            #[inline]
            fn noop(diff: &Self::Diff) -> bool {
                *diff == 0
            }
            fn scale(d: &mut $t, n: Delta) {
                *d *= n as $t;
            }
            fn kind(l: &mut LayoutHash) {
                l.atom("sum");
            }
        }
    )*};
}
impl_int_merge!(i8, i16, i32, i64, i128);

impl<A: Merge, B: Merge> Merge for (A, B) {
    type Diff = (A::Diff, B::Diff);
    type Value = (A::Value, B::Value);
    fn base() -> Self::Value {
        (A::base(), B::base())
    }
    #[inline]
    fn merge<'a>(val: &mut Self::Value, diffs: impl Iterator<Item = Cow<'a, Self::Diff>>) {
        for d in diffs {
            let (a, b) = match d {
                Cow::Borrowed((a, b)) => (Cow::Borrowed(a), Cow::Borrowed(b)),
                Cow::Owned((a, b)) => (Cow::Owned(a), Cow::Owned(b)),
            };
            A::merge(&mut val.0, std::iter::once(a));
            B::merge(&mut val.1, std::iter::once(b));
        }
    }
    #[inline]
    fn combine<'a>(old: &mut Self::Diff, new: impl Iterator<Item = Cow<'a, Self::Diff>>) {
        for d in new {
            let (a, b) = match d {
                Cow::Borrowed((a, b)) => (Cow::Borrowed(a), Cow::Borrowed(b)),
                Cow::Owned((a, b)) => (Cow::Owned(a), Cow::Owned(b)),
            };
            A::combine(&mut old.0, std::iter::once(a));
            B::combine(&mut old.1, std::iter::once(b));
        }
    }
    #[inline]
    fn scale(d: &mut Self::Diff, n: Delta) {
        A::scale(&mut d.0, n);
        B::scale(&mut d.1, n);
    }
    #[inline]
    fn consider_delete(val: &Self::Value) -> bool {
        A::consider_delete(&val.0) && B::consider_delete(&val.1)
    }
    #[inline]
    fn noop(diff: &Self::Diff) -> bool {
        A::noop(&diff.0) && B::noop(&diff.1)
    }
    fn kind(l: &mut LayoutHash) {
        l.group("pair", |l| {
            A::kind(l);
            B::kind(l);
        });
    }
}

pub struct Sparse<M>(M);
impl<M: Merge> Merge for Sparse<M> {
    type Diff = Option<M::Diff>;
    type Value = M::Value;
    fn base() -> Self::Value {
        M::base()
    }
    #[inline]
    fn merge<'a>(val: &mut Self::Value, diffs: impl Iterator<Item = Cow<'a, Self::Diff>>) {
        M::merge(
            val,
            diffs.filter_map(|d| match d {
                Cow::Borrowed(o) => o.as_ref().map(Cow::Borrowed),
                Cow::Owned(o) => o.map(Cow::Owned),
            }),
        );
    }
    #[inline]
    fn combine<'a>(old: &mut Self::Diff, new: impl Iterator<Item = Cow<'a, Self::Diff>>) {
        for n in new.filter_map(|d| match d {
            Cow::Borrowed(o) => o.as_ref().map(Cow::Borrowed),
            Cow::Owned(o) => o.map(Cow::Owned),
        }) {
            match old {
                Some(o) => M::combine(o, std::iter::once(n)),
                None => *old = Some(n.into_owned()),
            }
        }
    }
    #[inline]
    fn scale(d: &mut Self::Diff, n: Delta) {
        if let Some(d) = d {
            M::scale(d, n)
        }
    }
    fn kind(l: &mut LayoutHash) {
        l.group("sparse", M::kind);
    }
    #[inline]
    fn consider_delete(val: &Self::Value) -> bool {
        M::consider_delete(val)
    }
    #[inline]
    fn noop(diff: &Self::Diff) -> bool {
        if let Some(inner) = diff {
            M::noop(inner)
        } else {
            true
        }
    }
}

impl<M: Merge> ValOp<M> {
    #[inline]
    fn apply<'a>(&mut self, diffs: impl Iterator<Item = Cow<'a, M::Diff>>) {
        match self {
            ValOp::Store(v) => M::merge(v, diffs),
            ValOp::Modify(s) => M::combine(s, diffs),
            ValOp::Delete => {
                let mut v = M::base();
                M::merge(&mut v, diffs);
                *self = ValOp::Store(v);
            }
        }
    }

    #[inline]
    pub fn absorb_one(&mut self, new: Self) {
        // this is the absorb used on the write path
        match new {
            ValOp::Delete | ValOp::Store(_) => *self = new,
            ValOp::Modify(d) => {
                if !M::noop(&d) {
                    self.apply(std::iter::once(Cow::Owned(d)))
                }
            }
        }
    }

    #[inline]
    pub fn absorb(&mut self, ops: &[Self]) {
        // this is the absorb used on the read path
        // to reconstruct values from storage
        let reset = ops.iter().rposition(|op| !matches!(op, ValOp::Modify(_)));
        let tail = match reset {
            Some(i) => {
                *self = match &ops[i] {
                    ValOp::Store(v) => ValOp::Store(v.clone()),
                    ValOp::Delete => ValOp::Delete,
                    ValOp::Modify(_) => unreachable!("rposition excluded Modify"),
                };
                &ops[i + 1..]
            }
            None => ops,
        };
        if tail.is_empty() {
            return;
        }
        self.apply(
            tail.iter()
                .map(|op| match op {
                    ValOp::Modify(d) => Cow::Borrowed(d),
                    _ => unreachable!("everything after the last reset is a Modify"),
                })
                .filter(|d| !M::noop(d)),
        );
    }
}

// an opaque type without merges (emitted by tables, etc)
#[repr(transparent)]
pub struct Mergeless<T>(T);
impl<T: 'static + Send + Clone> Merge for Mergeless<T> {
    type Diff = Infallible;
    type Value = T;
    fn base() -> Self::Value {
        unreachable!("")
    }
    fn merge<'a>(_: &mut Self::Value, _: impl Iterator<Item = Cow<'a, Self::Diff>>) {
        unreachable!("")
    }
    fn combine<'a>(_: &mut Self::Diff, _: impl Iterator<Item = Cow<'a, Self::Diff>>) {
        unreachable!("")
    }
    fn scale(_: &mut Self::Diff, _: Delta) {
        unreachable!("")
    }
    fn kind(l: &mut LayoutHash) {
        l.atom("mergeless");
    }
}

// todo: make Underlay carry Change instead of ValOp?
// when flushed to the storage, we convert it INTO valops
pub enum Change<M: Merge> {
    Insert(M::Value),
    Delete(M::Value),            // old value attached
    Replace(M::Value, M::Value), // old, new
    Modify(M::Diff),             // a Merge diff, no values needed
}
impl<M: Merge> Clone for Change<M> {
    fn clone(&self) -> Self {
        use Change::*;
        match self {
            Insert(v) => Insert(v.clone()),
            Delete(v) => Delete(v.clone()),
            Replace(o, n) => Replace(o.clone(), n.clone()),
            Modify(d) => Modify(d.clone()),
        }
    }
}

impl<T: Clone + PartialEq + Send + 'static> Change<Mergeless<T>> {
    /// The change that takes a key from `old` to `new`, if they differ.
    pub fn between(old: Option<T>, new: Option<T>) -> Option<Self> {
        match (old, new) {
            (None, None) => None,
            (Some(o), Some(n)) if o == n => None,
            (None, Some(n)) => Some(Change::Insert(n)),
            (Some(o), None) => Some(Change::Delete(o)),
            (Some(o), Some(n)) => Some(Change::Replace(o, n)),
        }
    }
}

impl<M: Merge> Change<M> {
    /// The value at this key after the change, if any.
    pub fn new_value(&self) -> Option<&M::Value> {
        match self {
            Change::Insert(v) | Change::Replace(_, v) => Some(v),
            Change::Delete(_) => None,
            Change::Modify(_) => unreachable!("Modify has no materialized value"),
        }
    }
    /// The value at this key before the change, if any.
    pub fn old_value(&self) -> Option<&M::Value> {
        match self {
            Change::Delete(v) | Change::Replace(v, _) => Some(v),
            Change::Insert(_) => None,
            Change::Modify(_) => unreachable!("Modify has no materialized value"),
        }
    }
    pub fn compose(self, next: Self) -> Option<Self> {
        use Change::*;
        Some(match (self, next) {
            (Insert(_), Delete(_)) => return None,
            (Insert(_), Insert(b)) | (Insert(_), Replace(_, b)) => Insert(b),
            (Insert(mut a), Modify(d)) => {
                M::merge(&mut a, std::iter::once(Cow::Owned(d)));
                Insert(a)
            }
            (Delete(o), Insert(b)) | (Delete(o), Replace(_, b)) => Replace(o, b),
            (Delete(o), Delete(_)) => Delete(o),
            (Delete(o), Modify(d)) => {
                let mut v = M::base();
                M::merge(&mut v, std::iter::once(Cow::Owned(d)));
                Replace(o, v)
            }
            (Replace(o, _), Insert(b)) | (Replace(o, _), Replace(_, b)) => Replace(o, b),
            (Replace(o, _), Delete(_)) => Delete(o),
            (Replace(o, mut a), Modify(d)) => {
                M::merge(&mut a, std::iter::once(Cow::Owned(d)));
                Replace(o, a)
            }
            (Modify(mut a), Modify(b)) => {
                M::combine(&mut a, std::iter::once(Cow::Owned(b)));
                Modify(a)
            }
            (Modify(_), _) => unreachable!("change register into delta register"),
        })
    }
}

#[cfg(test)]
mod stored_tests {
    use super::*;

    #[test]
    fn a_tally_is_stored_in_as_few_bytes_as_its_size_needs() {
        for d in [0, 1, -1, 63, -64, 64, -65, 1 << 40, i64::MAX, i64::MIN] {
            let mut b = Vec::new();
            Tally::encode_stored(&d, &mut b);
            assert_eq!(Tally::decode_stored(&b, Trust::CHECKED).unwrap(), d);
            if (-64..64).contains(&d) {
                assert_eq!(b.len(), 1, "{d}");
            }
            b.push(0);
            assert!(
                Tally::decode_stored(&b, Trust::CHECKED).is_err(),
                "trailing bytes"
            );
        }
        assert!(Tally::decode_stored(&[], Trust::CHECKED).is_err());
        assert!(Tally::decode_stored(&[0x80], Trust::CHECKED).is_err());

        // other merges keep their values as the codec writes them
        let mut b = Vec::new();
        <Mergeless<i64>>::encode_stored(&1, &mut b);
        assert_eq!(b.len(), 8);
        assert_eq!(
            <Mergeless<i64>>::decode_stored(&b, Trust::CHECKED).unwrap(),
            1
        );
    }
}
