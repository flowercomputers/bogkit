use std::array;
use std::borrow::Cow;
use std::fmt;

use crate::dataflow::Fingerprint;

/// Why a byte slice could not be decoded.
///
/// `decode` takes `&mut &[u8]` and advances it as it goes, so on error the
/// caller can recover the approximate failing offset as
/// `original.len() - remaining.len()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The input ended before the value did.
    UnexpectedEof,
    /// A discriminant byte was not one of the expected values.
    InvalidTag { what: &'static str, tag: u8 },
    /// A string's bytes were not valid UTF-8.
    InvalidUtf8,
    /// A `char`'s code point was not a valid scalar value.
    InvalidChar,
    /// An ordered string ran off the end of the input without its terminator.
    MissingTerminator,
    /// `decode_all` finished the value with bytes still left over.
    TrailingBytes { remaining: usize },
    /// The bytes parse, but not to a value the type's encoder writes.
    Malformed(&'static str),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEof => f.write_str("unexpected end of input"),
            Self::InvalidTag { what, tag } => write!(f, "invalid {what} tag {tag:#04x}"),
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 in string"),
            Self::InvalidChar => f.write_str("invalid char code point"),
            Self::MissingTerminator => f.write_str("ordered string missing terminator"),
            Self::TrailingBytes { remaining } => {
                write!(f, "{remaining} trailing byte(s) after value")
            }
            Self::Malformed(what) => write!(f, "malformed {what}"),
        }
    }
}

impl std::error::Error for DecodeError {}

pub type Result<T, E = DecodeError> = std::result::Result<T, E>;

/// How much memory a value occupies: its own `size_of` plus every heap
/// allocation it owns. The store uses it to account for memory, so it is
/// an estimate: allocator overhead is not counted, and shared allocations
/// (`Arc`) are counted in full by every holder.
pub trait ResidentSize {
    fn resident_size(&self) -> usize;
}

/// The heap part of [`ResidentSize`]: what a value owns beyond its inline
/// bytes. Containers sum this over their elements, since the elements'
/// inline bytes are already in the container's own size.
pub fn heap_size<T: ResidentSize>(x: &T) -> usize {
    x.resident_size().saturating_sub(size_of::<T>())
}

macro_rules! impl_inline_resident {
    ($($t:ty),* $(,)?) => {$(
        impl ResidentSize for $t {
            #[inline]
            fn resident_size(&self) -> usize {
                size_of::<Self>()
            }
        }
    )*};
}
impl_inline_resident!(
    (),
    bool,
    char,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize
);

impl<T: ResidentSize> ResidentSize for Option<T> {
    fn resident_size(&self) -> usize {
        size_of::<Self>() + self.as_ref().map_or(0, heap_size)
    }
}

impl<T: ResidentSize, const N: usize> ResidentSize for [T; N] {
    fn resident_size(&self) -> usize {
        size_of::<Self>() + self.iter().map(heap_size).sum::<usize>()
    }
}

impl<T: ResidentSize> ResidentSize for Vec<T> {
    fn resident_size(&self) -> usize {
        // the whole buffer is allocated, used or not
        size_of::<Self>()
            + self.capacity() * size_of::<T>()
            + self.iter().map(heap_size).sum::<usize>()
    }
}

impl ResidentSize for String {
    fn resident_size(&self) -> usize {
        size_of::<Self>() + self.capacity()
    }
}

impl ResidentSize for Box<str> {
    fn resident_size(&self) -> usize {
        size_of::<Self>() + self.len()
    }
}

impl ResidentSize for std::sync::Arc<str> {
    fn resident_size(&self) -> usize {
        // the allocation also holds the strong and weak counts
        size_of::<Self>() + 2 * size_of::<usize>() + self.len()
    }
}

/// The shape of a type's encoding, for telling whether stored bytes
/// still decode as the type that reads them.
///
/// A keyspace records the [`LayoutHash`] of its key and value types, and
/// opening it under types with another refuses, where decoding
/// positional bytes as the wrong shape would otherwise go unnoticed.
///
/// The hash covers what the bytes are, not what the types are called:
/// names, field names and module paths are left out, and a struct or
/// tuple contributes its fields one after another, as it encodes. So
/// renaming, moving or newtype-wrapping a type is free, while adding,
/// removing, reordering or retyping a field is a different layout.
///
/// The derive implements it. A hand-written codec describes itself with
/// [`LayoutHash::atom`], under a tag to change whenever its bytes do:
///
/// ```ignore
/// impl Layout for Money {
///     fn layout(l: &mut LayoutHash) {
///         l.atom("money/1");
///     }
/// }
/// ```
///
/// One layout covers both the plain and the ordered encoding, which are
/// two writings of the same fields.
pub trait Layout {
    fn layout(l: &mut LayoutHash);
}

/// What a [`Layout`] is written to: a stable hash of a token stream.
pub struct LayoutHash {
    fp: Fingerprint,
    /// The named types being described, outermost first, so one that
    /// contains itself is described once.
    open: Vec<&'static str>,
}

impl Default for LayoutHash {
    fn default() -> Self {
        Self::new()
    }
}

impl LayoutHash {
    const ATOM: u8 = 1;
    const OPEN: u8 = 2;
    const CLOSE: u8 = 3;
    const AGAIN: u8 = 4;

    pub fn new() -> Self {
        LayoutHash {
            fp: Fingerprint::new(),
            open: Vec::new(),
        }
    }

    /// The layout of `T`.
    pub fn of<T: Layout>() -> u64 {
        let mut l = Self::new();
        T::layout(&mut l);
        l.finish()
    }

    pub fn finish(&self) -> u64 {
        self.fp.finish()
    }

    /// An encoding with no parts: a primitive, or a hand-written codec.
    pub fn atom(&mut self, tag: &str) {
        self.fp.write(&[Self::ATOM]);
        self.fp.write_str(tag);
    }

    /// An encoding that frames its parts, so they do not run on from
    /// what is around them: an option, a list, one variant of an enum.
    /// `parts` writes the parts.
    pub fn group(&mut self, kind: &str, parts: impl FnOnce(&mut Self)) {
        self.fp.write(&[Self::OPEN]);
        self.fp.write_str(kind);
        parts(self);
        self.fp.write(&[Self::CLOSE]);
    }

    /// The fields of the named type `T`, written by `fields`. A type
    /// reached again inside itself is written as a reference back to
    /// the first, so a recursive type has a finite layout.
    pub fn named<T: ?Sized>(&mut self, fields: impl FnOnce(&mut Self)) {
        let name = std::any::type_name::<T>();
        if let Some(at) = self.open.iter().rposition(|open| *open == name) {
            self.fp.write(&[Self::AGAIN]);
            self.fp.write_u64((self.open.len() - at) as u64);
            return;
        }
        self.open.push(name);
        fields(self);
        self.open.pop();
    }
}

macro_rules! impl_atom_layout {
    ($($t:ty => $tag:literal),* $(,)?) => {$(
        impl Layout for $t {
            fn layout(l: &mut LayoutHash) {
                l.atom($tag);
            }
        }
    )*};
}
impl_atom_layout!(
    bool => "bool", char => "char",
    u8 => "u8", u16 => "u16", u32 => "u32", u64 => "u64", u128 => "u128",
    i8 => "i8", i16 => "i16", i32 => "i32", i64 => "i64", i128 => "i128",
    // every string type encodes alike
    String => "str", Box<str> => "str", std::sync::Arc<str> => "str",
);

impl Layout for () {
    fn layout(_: &mut LayoutHash) {}
}

impl<T: Layout> Layout for Option<T> {
    fn layout(l: &mut LayoutHash) {
        l.group("option", T::layout);
    }
}

impl<T: Layout> Layout for crate::dataflow::state::Edge<T> {
    fn layout(l: &mut LayoutHash) {
        l.group("edge", T::layout);
    }
}

impl<T: Layout, const N: usize> Layout for [T; N] {
    fn layout(l: &mut LayoutHash) {
        l.group("array", |l| {
            l.atom(&N.to_string());
            T::layout(l);
        });
    }
}

impl<T: Layout> Layout for Vec<T> {
    fn layout(l: &mut LayoutHash) {
        l.group("vec", T::layout);
    }
}

impl<T: Layout> Layout for std::cmp::Reverse<T> {
    fn layout(l: &mut LayoutHash) {
        l.group("reverse", T::layout);
    }
}

pub trait Codec: Sized + ResidentSize + Layout {
    fn encode(&self, out: &mut Vec<u8>);
    fn decode(b: &mut &[u8]) -> Result<Self>;
    fn encode_size(&self) -> usize;

    /// [`decode`](Self::decode), told how far to [trust](Trust) the
    /// bytes. A type made of others passes the trust on to them; one
    /// that does not know about it checks everything, as `decode` does.
    #[doc(hidden)]
    fn decode_in(b: &mut &[u8], _trust: Trust) -> Result<Self> {
        Self::decode(b)
    }
}

/// How far a decoder may trust its input: whether the bytes are known to
/// be what the same type's encoder wrote, so that what the encoder
/// guarantees need not be checked again. Today that is one thing: a
/// string's bytes are UTF-8.
///
/// bogkit trusts the entries of its own tables, which it wrote, whose
/// keyspaces it has matched to their types by [`Layout`], and whose
/// blocks it has checksummed. Everything else is [checked](Self::CHECKED).
#[derive(Clone, Copy, Debug)]
pub struct Trust(bool);

impl Trust {
    /// Trust nothing: any bytes decode to a valid value or to an error.
    pub const CHECKED: Trust = Trust(false);

    /// The entries of a table: see [`Trust`].
    // SAFETY: used only to decode a table entry's key or value as the
    // types its keyspace was written with.
    pub const TABLE: Trust = unsafe { Trust::written() };

    /// Trust that every byte decoded under this was written by the
    /// encoder of the type it is decoded as.
    ///
    /// # Safety
    ///
    /// It must be so. Decoding other bytes under this trust can make a
    /// `String` that is not UTF-8, which is undefined behaviour.
    pub const unsafe fn written() -> Trust {
        Trust(true)
    }

    fn str(self, bytes: &[u8]) -> Result<&str> {
        if self.0 {
            // SAFETY: whoever made this trust vouched that these bytes
            // were written by a string's encoder, which writes a `str`'s
            // bytes: see `written`.
            Ok(unsafe { str::from_utf8_unchecked(bytes) })
        } else {
            str::from_utf8(bytes).map_err(|_| DecodeError::InvalidUtf8)
        }
    }
}
/// An encoding whose bytes sort as the type does: for any `a` and `b`,
/// comparing `encode_ordered` outputs bytewise gives `a.cmp(&b)`. Every
/// implementation must keep to this: stored keys are ordered by their
/// bytes, and states computed in memory (a
/// `with`'s groups) are ordered by `Ord`,
/// and the two must read the same.
pub trait OrderedCodec: Ord + Sized + ResidentSize + Layout {
    fn encode_ordered(&self, out: &mut Vec<u8>);
    fn decode_ordered(b: &mut &[u8]) -> Result<Self>;
    fn encode_ordered_size(&self) -> usize;

    /// [`decode_ordered`](Self::decode_ordered), told how far to
    /// [trust](Trust) the bytes; see [`Codec::decode_in`].
    #[doc(hidden)]
    fn decode_ordered_in(b: &mut &[u8], _trust: Trust) -> Result<Self> {
        Self::decode_ordered(b)
    }

    /// A `Vec<Self>` as a key. A length prefix would sort `[5]` before
    /// `[1, 2]`, so each element is preceded by 0x01 and the list ends
    /// with 0x00: where a shorter list has its terminator, a longer one
    /// with the same prefix has 0x01, so the shorter sorts first, which
    /// is `Vec`'s lexicographic `Ord`. A type whose sequences have a
    /// tighter encoding in the same order overrides all three; `u8` does.
    #[doc(hidden)]
    fn encode_ordered_seq(seq: &[Self], out: &mut Vec<u8>) {
        for x in seq {
            out.push(1);
            x.encode_ordered(out);
        }
        out.push(0);
    }
    #[doc(hidden)]
    fn decode_ordered_seq(b: &mut &[u8], trust: Trust) -> Result<Vec<Self>> {
        let mut v = Vec::new();
        loop {
            match take_u8(b)? {
                0 => return Ok(v),
                1 => v.push(Self::decode_ordered_in(b, trust)?),
                tag => {
                    return Err(DecodeError::InvalidTag {
                        what: "vec marker",
                        tag,
                    });
                }
            }
        }
    }
    #[doc(hidden)]
    fn encode_ordered_seq_size(seq: &[Self]) -> usize {
        1 + seq
            .iter()
            .map(|x| 1 + x.encode_ordered_size())
            .sum::<usize>()
    }

    /// Whether a tuple key ending in this type is a member of the group
    /// named by the fields before it; [`Edge`](crate::dataflow::state::Edge)
    /// is.
    #[doc(hidden)]
    const GROUP_MEMBER: bool = false;
    /// Whether keys of this type group: a tuple whose last field is a
    /// [`GROUP_MEMBER`](Self::GROUP_MEMBER).
    #[doc(hidden)]
    const GROUPED: bool = false;
    /// How many bytes at the front of an encoded key of this type name
    /// its group, if keys of this type [group](Self::GROUPED). Every key
    /// of the group starts with those bytes and no other key does, so
    /// tables can record which groups they hold.
    #[doc(hidden)]
    fn group_prefix(_encoded: &[u8]) -> Option<usize> {
        None
    }
}

/// Decode a value that must occupy the whole slice.
pub fn decode_all<T: Codec>(mut b: &[u8]) -> Result<T> {
    let v = T::decode(&mut b)?;
    check_empty(b)?;
    Ok(v)
}

/// Decode an ordered value that must occupy the whole slice.
pub fn decode_all_ordered<T: OrderedCodec>(b: &[u8]) -> Result<T> {
    decode_all_ordered_in(b, Trust::CHECKED)
}

/// [`decode_all`] under a [`Trust`].
pub fn decode_all_in<T: Codec>(mut b: &[u8], trust: Trust) -> Result<T> {
    let v = T::decode_in(&mut b, trust)?;
    check_empty(b)?;
    Ok(v)
}

/// [`decode_all_ordered`] under a [`Trust`].
pub fn decode_all_ordered_in<T: OrderedCodec>(mut b: &[u8], trust: Trust) -> Result<T> {
    let v = T::decode_ordered_in(&mut b, trust)?;
    check_empty(b)?;
    Ok(v)
}

fn check_empty(b: &[u8]) -> Result<()> {
    if b.is_empty() {
        Ok(())
    } else {
        Err(DecodeError::TrailingBytes { remaining: b.len() })
    }
}

fn take_u8(b: &mut &[u8]) -> Result<u8> {
    let (&x, rest) = b.split_first().ok_or(DecodeError::UnexpectedEof)?;
    *b = rest;
    Ok(x)
}

fn take_chunk<const N: usize>(b: &mut &[u8]) -> Result<[u8; N]> {
    let (chunk, rest) = b
        .split_first_chunk::<N>()
        .ok_or(DecodeError::UnexpectedEof)?;
    *b = rest;
    Ok(*chunk)
}

fn take_bytes<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    if n > b.len() {
        return Err(DecodeError::UnexpectedEof);
    }
    let (head, rest) = b.split_at(n);
    *b = rest;
    Ok(head)
}

impl Codec for () {
    fn encode(&self, _: &mut Vec<u8>) {}
    fn decode(_: &mut &[u8]) -> Result<Self> {
        Ok(())
    }
    fn encode_size(&self) -> usize {
        0
    }
}
impl OrderedCodec for () {
    fn encode_ordered(&self, _: &mut Vec<u8>) {}
    fn decode_ordered(_: &mut &[u8]) -> Result<Self> {
        Ok(())
    }
    fn encode_ordered_size(&self) -> usize {
        0
    }
}

// Option: 0x00 for None, 0x01 + payload for Some. None < Some matches Option's Ord.
impl<T: Codec> Codec for Option<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            None => out.push(0),
            Some(inner) => {
                out.push(1);
                inner.encode(out);
            }
        }
    }
    fn decode(b: &mut &[u8]) -> Result<Self> {
        Self::decode_in(b, Trust::CHECKED)
    }
    fn decode_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
        match take_u8(b)? {
            0 => Ok(None),
            1 => Ok(Some(T::decode_in(b, trust)?)),
            tag => Err(DecodeError::InvalidTag {
                what: "option",
                tag,
            }),
        }
    }
    fn encode_size(&self) -> usize {
        1 + match self {
            None => 0,
            Some(inner) => inner.encode_size(),
        }
    }
}
impl<T: OrderedCodec> OrderedCodec for Option<T> {
    fn encode_ordered(&self, out: &mut Vec<u8>) {
        match self {
            None => out.push(0),
            Some(inner) => {
                out.push(1);
                inner.encode_ordered(out);
            }
        }
    }
    fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
        Self::decode_ordered_in(b, Trust::CHECKED)
    }
    fn decode_ordered_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
        match take_u8(b)? {
            0 => Ok(None),
            1 => Ok(Some(T::decode_ordered_in(b, trust)?)),
            tag => Err(DecodeError::InvalidTag {
                what: "option",
                tag,
            }),
        }
    }
    fn encode_ordered_size(&self) -> usize {
        1 + match self {
            None => 0,
            Some(inner) => inner.encode_ordered_size(),
        }
    }
}

impl<T: ResidentSize> ResidentSize for crate::dataflow::state::Edge<T> {
    fn resident_size(&self) -> usize {
        size_of::<Self>()
            + match self {
                crate::dataflow::state::Edge::Val(v) => heap_size(v),
                _ => 0,
            }
    }
}

// Edge: Lo < Val(_) < Hi, matching tags 0 < 1 < 2.
impl<T: OrderedCodec> OrderedCodec for crate::dataflow::state::Edge<T> {
    const GROUP_MEMBER: bool = true;

    fn encode_ordered(&self, out: &mut Vec<u8>) {
        use crate::dataflow::state::Edge;
        match self {
            Edge::Lo => out.push(0),
            Edge::Val(v) => {
                out.push(1);
                v.encode_ordered(out);
            }
            Edge::Hi => out.push(2),
        }
    }
    fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
        Self::decode_ordered_in(b, Trust::CHECKED)
    }
    fn decode_ordered_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
        use crate::dataflow::state::Edge;
        match take_u8(b)? {
            0 => Ok(Edge::Lo),
            1 => Ok(Edge::Val(T::decode_ordered_in(b, trust)?)),
            2 => Ok(Edge::Hi),
            tag => Err(DecodeError::InvalidTag { what: "edge", tag }),
        }
    }
    fn encode_ordered_size(&self) -> usize {
        1 + match self {
            crate::dataflow::state::Edge::Val(v) => v.encode_ordered_size(),
            _ => 0,
        }
    }
}

// bool: Ord is false < true, matching 0 < 1.
impl Codec for bool {
    fn encode(&self, out: &mut Vec<u8>) {
        out.push(u8::from(*self));
    }
    fn decode(b: &mut &[u8]) -> Result<Self> {
        match take_u8(b)? {
            0 => Ok(false),
            1 => Ok(true),
            tag => Err(DecodeError::InvalidTag { what: "bool", tag }),
        }
    }
    fn encode_size(&self) -> usize {
        1
    }
}
impl OrderedCodec for bool {
    fn encode_ordered(&self, out: &mut Vec<u8>) {
        Codec::encode(self, out);
    }
    fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
        Codec::decode(b)
    }
    fn encode_ordered_size(&self) -> usize {
        1
    }
}

// char: Ord is by code point, so the u32 big-endian encoding already sorts correctly.
impl Codec for char {
    fn encode(&self, out: &mut Vec<u8>) {
        u32::from(*self).encode(out);
    }
    fn decode(b: &mut &[u8]) -> Result<Self> {
        char::from_u32(u32::decode(b)?).ok_or(DecodeError::InvalidChar)
    }
    fn encode_size(&self) -> usize {
        4
    }
}
impl OrderedCodec for char {
    fn encode_ordered(&self, out: &mut Vec<u8>) {
        Codec::encode(self, out);
    }
    fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
        Codec::decode(b)
    }
    fn encode_ordered_size(&self) -> usize {
        Codec::encode_size(self)
    }
}

macro_rules! impl_int_codec {
    (@common $t:ty) => {
        impl Codec for $t {
            fn encode(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_be_bytes());
            }
            fn decode(b: &mut &[u8]) -> Result<Self> {
                Ok(<$t>::from_be_bytes(take_chunk(b)?))
            }
            fn encode_size(&self) -> usize {
                self.to_be_bytes().len()
            }
        }
    };
    (unsigned: $($t:ty),* $(,)?) => {$(
        impl_int_codec!(@common $t);
        impl OrderedCodec for $t {
            fn encode_ordered(&self, out: &mut Vec<u8>) { Codec::encode(self, out) }
            fn decode_ordered(b: &mut &[u8]) -> Result<Self> { Codec::decode(b) }
            fn encode_ordered_size(&self) -> usize {
                self.to_be_bytes().len()
            }
        }
    )*};
    // Signed: flipping the sign bit maps MIN..=MAX onto 0..=UMAX in order.
    (signed: $($t:ty),* $(,)?) => {$(
        impl_int_codec!(@common $t);
        impl OrderedCodec for $t {
            fn encode_ordered(&self, out: &mut Vec<u8>) {
                Codec::encode(&(self ^ <$t>::MIN), out)
            }
            fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
                Ok(<$t as Codec>::decode(b)? ^ <$t>::MIN)
            }
            fn encode_ordered_size(&self) -> usize {
                self.to_be_bytes().len()
            }
        }
    )*};
}
impl_int_codec!(unsigned: u16, u32, u64, u128);
impl_int_codec!(@common u8);
// A `Vec<u8>` key is bytes, escaped as a string is: its length plus two,
// and a byte more for each zero, where a marker a byte would double it.
impl OrderedCodec for u8 {
    fn encode_ordered(&self, out: &mut Vec<u8>) {
        out.push(*self);
    }
    fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
        take_u8(b)
    }
    fn encode_ordered_size(&self) -> usize {
        1
    }
    fn encode_ordered_seq(seq: &[u8], out: &mut Vec<u8>) {
        put_escaped(seq, out);
    }
    fn decode_ordered_seq(b: &mut &[u8], _: Trust) -> Result<Vec<u8>> {
        Ok(take_escaped(b)?.into_owned())
    }
    fn encode_ordered_seq_size(seq: &[u8]) -> usize {
        escaped_size(seq)
    }
}
impl_int_codec!(signed: i8, i16, i32, i64, i128);

// ---- arrays / vectors -------------------------------------------------------

// [T; N]: fixed length, so no prefix or terminator needed. Array Ord is lexicographic,
// which concatenation of prefix-free element encodings preserves.
//
// `array::from_fn` calls the closure in index order 0..N but can't short-circuit, and
// `array::try_from_fn` is unstable. So the closure records the first failure, returns
// a placeholder for the rest without touching the input, and we check afterwards.
fn decode_array<T, const N: usize>(mut f: impl FnMut() -> Result<T>) -> Result<[T; N]> {
    let mut failed: Option<DecodeError> = None;
    let results: [Result<T>; N] = array::from_fn(|_| {
        if let Some(e) = failed {
            return Err(e);
        }
        f().inspect_err(|&e| failed = Some(e))
    });
    match failed {
        Some(e) => Err(e),
        None => Ok(results.map(|r| r.expect("no failure recorded"))),
    }
}

impl<T: Codec, const N: usize> Codec for [T; N] {
    fn encode(&self, out: &mut Vec<u8>) {
        for x in self {
            x.encode(out);
        }
    }
    fn decode(b: &mut &[u8]) -> Result<Self> {
        Self::decode_in(b, Trust::CHECKED)
    }
    fn decode_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
        decode_array(|| T::decode_in(b, trust))
    }
    fn encode_size(&self) -> usize {
        let mut size = 0;
        for x in self {
            size += x.encode_size();
        }
        size
    }
}
impl<T: OrderedCodec, const N: usize> OrderedCodec for [T; N] {
    fn encode_ordered(&self, out: &mut Vec<u8>) {
        for x in self {
            x.encode_ordered(out);
        }
    }
    fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
        Self::decode_ordered_in(b, Trust::CHECKED)
    }
    fn decode_ordered_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
        decode_array(|| T::decode_ordered_in(b, trust))
    }
    fn encode_ordered_size(&self) -> usize {
        let mut size = 0;
        for x in self {
            size += x.encode_ordered_size();
        }
        size
    }
}

/// A length, as a [varint](crate::store::varint): one byte below 128.
fn put_len(out: &mut Vec<u8>, len: usize) {
    crate::store::varint::put(out, len as u64);
}

fn take_len(b: &mut &[u8]) -> Result<usize> {
    let mut at = 0;
    let len = crate::store::varint::take(b, b.len(), &mut at).ok_or(DecodeError::UnexpectedEof)?;
    *b = &b[at..];
    // a length that does not fit is longer than any input
    usize::try_from(len).map_err(|_| DecodeError::UnexpectedEof)
}

fn len_size(len: usize) -> usize {
    crate::store::varint::bytes(len as u64).1
}

// Vec<T>, unordered: its length, then elements.
impl<T: Codec> Codec for Vec<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        put_len(out, self.len());
        for x in self {
            x.encode(out);
        }
    }
    fn decode(b: &mut &[u8]) -> Result<Self> {
        Self::decode_in(b, Trust::CHECKED)
    }
    fn decode_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
        let len = take_len(b)?;
        // The length prefix is untrusted; a corrupt 0xFFFF_FFFF must not allocate 4 GiB
        // up front. Every non-zero-sized element costs at least one byte, so the
        // remaining input bounds the plausible count. (Zero-sized elements make the
        // bound loose, but then there is nothing to allocate anyway.)
        let mut v = Vec::with_capacity(len.min(b.len()));
        for _ in 0..len {
            v.push(T::decode_in(b, trust)?);
        }
        Ok(v)
    }
    fn encode_size(&self) -> usize {
        let mut elsize = 0;
        for x in self {
            elsize += x.encode_size();
        }
        len_size(self.len()) + elsize
    }
}

// Vec<T>, ordered: whatever the element type says a sequence of it is;
// see `OrderedCodec::encode_ordered_seq`.
impl<T: OrderedCodec> OrderedCodec for Vec<T> {
    fn encode_ordered(&self, out: &mut Vec<u8>) {
        T::encode_ordered_seq(self, out);
    }
    fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
        T::decode_ordered_seq(b, Trust::CHECKED)
    }
    fn decode_ordered_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
        T::decode_ordered_seq(b, trust)
    }
    fn encode_ordered_size(&self) -> usize {
        T::encode_ordered_seq_size(self)
    }
}

// Ordered strings are escaped rather than restricted: each 0x00 byte in the string is
// written as 0x00 0x01, and the string ends with 0x00 0x00. This keeps lexicographic
// order (at the first point where two strings differ, a 0x00 byte is always followed by
// 0x01 while a terminator is followed by 0x00, so "ends here" < "continues with NUL" <
// "continues with anything else"), and because the terminator is two bytes it is
// unambiguous no matter what the *next* field's first byte is. A one-byte 0x00
// terminator with a 0x00 0xFF escape would misread "a" followed by a u8 of 255.
fn put_escaped(s: &[u8], out: &mut Vec<u8>) {
    for &byte in s {
        out.push(byte);
        if byte == 0 {
            out.push(1);
        }
    }
    out.extend_from_slice(&[0, 0]);
}

fn take_escaped<'a>(b: &mut &'a [u8]) -> Result<Cow<'a, [u8]>> {
    let input: &'a [u8] = b;
    let mut owned: Option<Vec<u8>> = None; // only allocated if an escape is seen
    let mut run_start = 0; // start of the unflushed run in `input`
    let mut i = 0;
    loop {
        let Some(&byte) = input.get(i) else {
            return Err(DecodeError::MissingTerminator);
        };
        if byte != 0 {
            i += 1;
            continue;
        }
        match input.get(i + 1) {
            Some(1) => {
                // escaped NUL: keep the 0x00, drop the 0x01
                owned
                    .get_or_insert_with(Vec::new)
                    .extend_from_slice(&input[run_start..=i]);
                i += 2;
                run_start = i;
            }
            Some(0) => {
                let bytes = match owned {
                    None => Cow::Borrowed(&input[..i]),
                    Some(mut v) => {
                        v.extend_from_slice(&input[run_start..i]);
                        Cow::Owned(v)
                    }
                };
                *b = &input[i + 2..];
                return Ok(bytes);
            }
            Some(&tag) => {
                return Err(DecodeError::InvalidTag {
                    what: "string escape",
                    tag,
                });
            }
            None => return Err(DecodeError::MissingTerminator),
        }
    }
}

fn escaped_size(s: &[u8]) -> usize {
    s.len() + s.iter().filter(|&&b| b == 0).count() + 2
}

macro_rules! impl_str_codec {
    ($($t:ty),* $(,)?) => {$(
        impl Codec for $t {
            fn encode(&self, out: &mut Vec<u8>) {
                put_len(out, self.len());
                out.extend_from_slice(self.as_bytes());
            }
            fn decode(b: &mut &[u8]) -> Result<Self> {
                Self::decode_in(b, Trust::CHECKED)
            }
            fn decode_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
                let len = take_len(b)?;
                let bytes = take_bytes(b, len)?;
                Ok(<$t>::from(trust.str(bytes)?))
            }
            fn encode_size(&self) -> usize {
                len_size(self.len()) + self.as_bytes().len()
            }
        }
        impl OrderedCodec for $t {
            fn encode_ordered(&self, out: &mut Vec<u8>) {
                put_escaped(self.as_bytes(), out);
            }
            fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
                Self::decode_ordered_in(b, Trust::CHECKED)
            }
            fn decode_ordered_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
                let bytes = take_escaped(b)?;
                Ok(<$t>::from(trust.str(&bytes)?))
            }
            fn encode_ordered_size(&self) -> usize {
                escaped_size(self.as_bytes())
            }
        }
    )*};
}
impl_str_codec!(String, Box<str>, std::sync::Arc<str>);

macro_rules! impl_tuple_codec {
    ($($name:ident $idx:tt),+) => {
        impl<$($name: ResidentSize),+> ResidentSize for ($($name,)+) {
            fn resident_size(&self) -> usize {
                size_of::<Self>() $( + heap_size(&self.$idx) )+
            }
        }
        // a tuple encodes as its fields, one after another
        impl<$($name: Layout),+> Layout for ($($name,)+) {
            fn layout(l: &mut LayoutHash) { $( $name::layout(l); )+ }
        }
        impl<$($name: Codec),+> Codec for ($($name,)+) {
            fn encode(&self, out: &mut Vec<u8>) { $( self.$idx.encode(out); )+ }
            fn decode(b: &mut &[u8]) -> Result<Self> {
                Self::decode_in(b, Trust::CHECKED)
            }
            fn decode_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
                Ok(($( <$name as Codec>::decode_in(b, trust)?, )+))
            }
            fn encode_size(&self) -> usize {
                0 $( + self.$idx.encode_size() )+
            }
        }
        impl<$($name: OrderedCodec),+> OrderedCodec for ($($name,)+) {
            fn encode_ordered(&self, out: &mut Vec<u8>) { $( self.$idx.encode_ordered(out); )+ }
            fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
                Self::decode_ordered_in(b, Trust::CHECKED)
            }
            fn decode_ordered_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
                Ok(($( <$name as OrderedCodec>::decode_ordered_in(b, trust)?, )+))
            }
            fn encode_ordered_size(&self) -> usize {
                0 $( + self.$idx.encode_ordered_size() )+
            }

            const GROUPED: bool = {
                let member = [$( <$name as OrderedCodec>::GROUP_MEMBER ),+];
                member.len() > 1 && member[member.len() - 1]
            };
            fn group_prefix(encoded: &[u8]) -> Option<usize> {
                if !Self::GROUPED {
                    return None;
                }
                // every field but the last
                let fields = [$( $idx ),+].len();
                let mut rest = encoded;
                $(
                    if $idx + 1 < fields {
                        <$name as OrderedCodec>::decode_ordered(&mut rest).ok()?;
                    }
                )+
                Some(encoded.len() - rest.len())
            }
        }
    };
}
impl_tuple_codec!(A 0);
impl_tuple_codec!(A 0, B 1);
impl_tuple_codec!(A 0, B 1, C 2);
impl_tuple_codec!(A 0, B 1, C 2, D 3);
impl_tuple_codec!(A 0, B 1, C 2, D 3, E 4);
impl_tuple_codec!(A 0, B 1, C 2, D 3, E 4, F 5);
impl_tuple_codec!(A 0, B 1, C 2, D 3, E 4, F 5, G 6);
impl_tuple_codec!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7);
impl_tuple_codec!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8);
impl_tuple_codec!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9);
impl_tuple_codec!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10);
// std only implements Ord to arity 12
impl_tuple_codec!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10, L 11);

impl<T: ResidentSize> ResidentSize for std::cmp::Reverse<T> {
    fn resident_size(&self) -> usize {
        self.0.resident_size()
    }
}

/// Stored as `T` is.
impl<T: Codec> Codec for std::cmp::Reverse<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
    }
    fn decode(b: &mut &[u8]) -> Result<Self> {
        Self::decode_in(b, Trust::CHECKED)
    }
    fn decode_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
        T::decode_in(b, trust).map(std::cmp::Reverse)
    }
    fn encode_size(&self) -> usize {
        self.0.encode_size()
    }
}

/// `T`'s ordered bytes, each complemented, so keys sort in reverse.
///
/// Every ordered encoding is self-delimiting (its decoder knows where it
/// ends), so no value's bytes are a proper prefix of another's: two
/// values first differ at a byte inside both, and complementing that
/// byte reverses the comparison, whatever follows in a composite key.
impl<T: OrderedCodec> OrderedCodec for std::cmp::Reverse<T> {
    fn encode_ordered(&self, out: &mut Vec<u8>) {
        let start = out.len();
        self.0.encode_ordered(out);
        for byte in &mut out[start..] {
            *byte = !*byte;
        }
    }
    fn decode_ordered(b: &mut &[u8]) -> Result<Self> {
        Self::decode_ordered_in(b, Trust::CHECKED)
    }
    fn decode_ordered_in(b: &mut &[u8], trust: Trust) -> Result<Self> {
        // T's decoder reads plain bytes and stops where its encoding
        // ends, so un-complement what follows and advance by what it took.
        // What follows is the rest of a key, nearly always short enough
        // to un-complement on the stack
        let mut short = [0u8; 64];
        let long: Vec<u8>;
        let plain: &[u8] = match short.get_mut(..b.len()) {
            Some(plain) => {
                for (to, from) in plain.iter_mut().zip(b.iter()) {
                    *to = !from;
                }
                plain
            }
            None => {
                long = b.iter().map(|byte| !byte).collect();
                &long
            }
        };
        let mut rest = plain;
        let v = T::decode_ordered_in(&mut rest, trust)?;
        *b = &b[plain.len() - rest.len()..];
        Ok(std::cmp::Reverse(v))
    }
    fn encode_ordered_size(&self) -> usize {
        self.0.encode_ordered_size()
    }
}

#[cfg(test)]
mod reverse_tests {
    use std::cmp::Reverse;

    use super::*;

    fn ordered<T: OrderedCodec>(v: &T) -> Vec<u8> {
        let mut out = Vec::new();
        v.encode_ordered(&mut out);
        assert_eq!(out.len(), v.encode_ordered_size());
        out
    }

    #[test]
    fn sorts_backwards_and_round_trips_inside_a_key() {
        let mut keys: Vec<((u8, Reverse<i64>), String)> = Vec::new();
        for price in [-5i64, 0, 3, 3, 900, i64::MIN, i64::MAX] {
            for name in ["", "a", "ab"] {
                keys.push(((1, Reverse(price)), name.to_string()));
            }
        }
        let mut by_bytes = keys.clone();
        by_bytes.sort_by_key(ordered);
        keys.sort();
        assert_eq!(by_bytes, keys);
        for k in &keys {
            assert_eq!(
                decode_all_ordered::<((u8, Reverse<i64>), String)>(&ordered(k)).unwrap(),
                *k
            );
        }

        let names = [
            Reverse("".to_string()),
            Reverse("a".into()),
            Reverse("a\0".into()),
            Reverse("b".into()),
        ];
        let mut by_bytes = names.to_vec();
        by_bytes.sort_by_key(ordered);
        let mut sorted = names.to_vec();
        sorted.sort();
        assert_eq!(by_bytes, sorted);
        assert_eq!(
            decode_all::<Reverse<u32>>(&{
                let mut o = Vec::new();
                Reverse(7u32).encode(&mut o);
                o
            })
            .unwrap(),
            Reverse(7)
        );

        // longer than what is un-complemented on the stack, on both sides
        // of the reversed field
        for len in [0, 30, 64, 65, 300] {
            let key = (Reverse("r".repeat(len)), "t".repeat(len));
            assert_eq!(
                decode_all_ordered::<(Reverse<String>, String)>(&ordered(&key)).unwrap(),
                key
            );
        }
    }
}

#[cfg(test)]
mod resident_size_tests {
    use super::*;

    #[test]
    fn counts_inline_bytes_once_and_heap_bytes_in_full() {
        assert_eq!(7u64.resident_size(), 8);
        assert_eq!(().resident_size(), 0);
        // padding is in the tuple's own size, not double counted
        assert_eq!((1u8, 2u64).resident_size(), size_of::<(u8, u64)>());

        let s = String::with_capacity(100);
        assert_eq!(s.resident_size(), size_of::<String>() + 100);
        let some = Some("x".repeat(10));
        let cap = some.as_ref().unwrap().capacity();
        assert_eq!(some.resident_size(), size_of::<Option<String>>() + cap);

        let v: Vec<String> = vec!["abc".into(), "de".into()];
        let want = size_of::<Vec<String>>()
            + v.capacity() * size_of::<String>()
            + v.iter().map(String::capacity).sum::<usize>();
        assert_eq!(v.resident_size(), want);

        let pair = (Box::<str>::from("hello"), 3i32);
        assert_eq!(pair.resident_size(), size_of::<(Box<str>, i32)>() + 5);
    }
}

#[cfg(test)]
mod length_tests {
    use super::*;

    fn encoded<T: Codec>(v: &T) -> Vec<u8> {
        let mut b = Vec::new();
        v.encode(&mut b);
        assert_eq!(b.len(), v.encode_size(), "the size is known beforehand");
        b
    }

    #[test]
    fn strings_and_vectors_spend_a_byte_on_a_short_length() {
        assert_eq!(encoded(&"abc".to_string()), [3, b'a', b'b', b'c']);
        assert_eq!(encoded(&String::new()), [0]);
        assert_eq!(encoded(&vec![1u16, 2, 3]).len(), 1 + 6);
        let long = "x".repeat(200);
        let bytes = encoded(&long);
        assert_eq!(bytes.len(), 2 + 200);
        assert_eq!(decode_all::<String>(&bytes).unwrap(), long);
        let nested = vec![vec!["a".to_string()], vec![], vec!["bc".to_string(); 130]];
        assert_eq!(
            decode_all::<Vec<Vec<String>>>(&encoded(&nested)).unwrap(),
            nested
        );
    }

    #[test]
    fn a_length_that_overruns_is_an_error_and_allocates_nothing() {
        // five bytes of length claiming four gigabytes, then nothing
        let huge = [0xff, 0xff, 0xff, 0xff, 0x0f];
        assert!(decode_all::<String>(&huge).is_err());
        assert!(decode_all::<Vec<u64>>(&huge).is_err());
        // a length cut short
        assert!(decode_all::<String>(&[0x80]).is_err());
        assert!(decode_all::<Vec<u8>>(&[]).is_err());
        // more length bytes than a length has
        assert!(decode_all::<String>(&[0xff; 11]).is_err());
    }
}

#[cfg(test)]
mod trust_tests {
    use super::*;

    fn encoded<T: Codec>(v: &T) -> Vec<u8> {
        let mut b = Vec::new();
        v.encode(&mut b);
        b
    }

    fn ordered<T: OrderedCodec>(v: &T) -> Vec<u8> {
        let mut b = Vec::new();
        v.encode_ordered(&mut b);
        b
    }

    type Deep = Option<Vec<(u32, String, [String; 2])>>;

    #[test]
    fn what_bogkit_wrote_decodes_the_same_without_the_check() {
        let deep: Deep = Some(vec![
            (7, "naïve".into(), ["a".into(), String::new()]),
            (9, "x".repeat(300), ["日本".into(), "b".into()]),
        ]);
        let bytes = encoded(&deep);
        assert_eq!(decode_all_in::<Deep>(&bytes, Trust::TABLE).unwrap(), deep);
        assert_eq!(decode_all::<Deep>(&bytes).unwrap(), deep);

        let key = (
            3u8,
            "naïve\0key".to_string(),
            std::cmp::Reverse("z".to_string()),
        );
        let bytes = ordered(&key);
        let back: (u8, String, std::cmp::Reverse<String>) =
            decode_all_ordered_in(&bytes, Trust::TABLE).unwrap();
        assert_eq!(back, key);
    }

    #[test]
    fn a_checked_decode_refuses_bad_text_however_deep_it_is() {
        // the same shape with bytes where the text is: not UTF-8
        let bad: Option<Vec<Vec<u8>>> = Some(vec![b"fine".to_vec(), vec![0xff, 0xfe]]);
        let bytes = encoded(&bad);
        assert!(decode_all::<Option<Vec<String>>>(&bytes).is_err());
        let fine: Option<Vec<Vec<u8>>> = Some(vec![b"fine".to_vec()]);
        assert_eq!(
            decode_all::<Option<Vec<String>>>(&encoded(&fine)).unwrap(),
            Some(vec!["fine".to_string()])
        );
        assert!(decode_all_ordered::<(u8, String)>(&ordered(&(1u8, vec![0xffu8, 0xfe]))).is_err());
    }

    #[test]
    fn trust_is_in_the_text_alone_and_the_shape_is_still_checked() {
        let bytes = encoded(&vec!["abc".to_string(), "de".to_string()]);
        for cut in 0..bytes.len() {
            assert!(decode_all_in::<Vec<String>>(&bytes[..cut], Trust::TABLE).is_err());
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode_all_in::<Vec<String>>(&longer, Trust::TABLE).is_err());
        // a length that overruns
        assert!(decode_all_in::<String>(&[0xff, 0xff, 0xff, 0xff, 0x0f], Trust::TABLE).is_err());
    }
}

#[cfg(test)]
mod group_prefix_tests {
    use super::*;
    use crate::dataflow::state::Edge;

    fn encoded<K: OrderedCodec>(k: &K) -> Vec<u8> {
        let mut b = Vec::new();
        k.encode_ordered(&mut b);
        b
    }

    #[test]
    fn a_key_ending_in_an_edge_groups_by_what_comes_before_it() {
        type Pair = (u32, Edge<u32>);
        const { assert!(Pair::GROUPED) };
        let key = encoded(&(7u32, Edge::Val(9u32)));
        assert_eq!(Pair::group_prefix(&key), Some(4));
        // the group's bounds and members all start with its prefix
        for edge in [Edge::Lo, Edge::Val(0), Edge::Hi] {
            assert!(encoded(&(7u32, edge)).starts_with(&key[..4]));
        }
        assert!(!encoded(&(8u32, Edge::<u32>::Lo)).starts_with(&key[..4]));

        // a prefix of several fields, one of no fixed length
        type Triple = (String, u8, Edge<u8>);
        let key = encoded(&("ab".to_string(), 3u8, Edge::Val(1u8)));
        let prefix = encoded(&("ab".to_string(), 3u8));
        assert_eq!(Triple::group_prefix(&key), Some(prefix.len()));
        assert_eq!(Triple::group_prefix(&key[..2]), None, "cut short");

        // nothing else groups
        const { assert!(!<(u32, u32)>::GROUPED && !<(Edge<u32>,)>::GROUPED && !u32::GROUPED) };
        assert_eq!(<(u32, u32)>::group_prefix(&encoded(&(1u32, 2u32))), None);
    }
}

#[cfg(test)]
mod bytes_key_tests {
    use super::*;

    fn ordered<T: OrderedCodec>(v: &T) -> Vec<u8> {
        let mut out = Vec::new();
        v.encode_ordered(&mut out);
        assert_eq!(out.len(), v.encode_ordered_size());
        out
    }

    #[test]
    fn a_byte_vector_key_costs_its_length_and_sorts_as_the_vector_does() {
        assert_eq!(ordered(&vec![7u8; 100]).len(), 102);
        // a list of anything else still marks each element
        assert_eq!(ordered(&vec![7u16; 100]).len(), 301);

        // zeros, 0x01 after a zero, prefixes of one another, and a
        // field after the bytes whose first byte could be mistaken for
        // part of them
        let bytes: [&[u8]; 9] = [
            &[],
            &[0],
            &[0, 0],
            &[0, 1],
            &[1],
            &[1, 0],
            &[1, 0, 255],
            &[255],
            &[255, 255],
        ];
        let mut keys: Vec<(Vec<u8>, u8)> = Vec::new();
        for b in bytes {
            for after in [0u8, 1, 255] {
                keys.push((b.to_vec(), after));
            }
        }
        let mut by_value = keys.clone();
        by_value.sort();
        let mut by_bytes = keys.clone();
        by_bytes.sort_by_key(ordered);
        assert_eq!(by_value, by_bytes);
        for key in &keys {
            let enc = ordered(key);
            let mut rest = &enc[..];
            assert_eq!(&<(Vec<u8>, u8)>::decode_ordered(&mut rest).unwrap(), key);
            assert!(rest.is_empty());
        }
    }
}
