//! The crate's hashing, all of it [rapidhash].
//!
//! Three uses, three entry points:
//!
//! - [`Map`] and [`Set`] for tables keyed by the store's own values:
//!   keyspace ids, table numbers, names from the schema. Nobody chooses
//!   those to collide, so the seed is fixed and the hasher is zero-sized.
//! - [`SeededMap`] for tables keyed by text from outside, seeded at
//!   random as `std`'s are.
//! - [`stable`] and [`Stable`] for hashes that are written to disk: their
//!   output is the same on every platform and in every release. The
//!   checksums of tables and the WAL are made of it too.

use std::{
    collections::{HashMap, HashSet},
    hash::BuildHasher,
};

use rapidhash::{
    fast::{RapidHasher, SeedableState},
    v3::rapidhash_v3,
};

/// A hash map keyed by the store's own values.
pub type Map<K, V> = HashMap<K, V, Fixed>;

/// A hash set of the store's own values.
pub type Set<K> = HashSet<K, Fixed>;

/// A hash map keyed by values from outside, which might be chosen to
/// collide: seeded at random.
pub type SeededMap<K, V> = rapidhash::RapidHashMap<K, V>;

/// Builds the hashers of [`Map`] and [`Set`]: rapidhash with its default
/// seed. Its output may differ between releases; hash with [`stable`]
/// for anything recorded.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fixed;

impl BuildHasher for Fixed {
    type Hasher = RapidHasher<'static>;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        SeedableState::fixed().build_hasher()
    }
}

/// A map with room for `n` entries.
pub fn map_with_capacity<K, V>(n: usize) -> Map<K, V> {
    Map::with_capacity_and_hasher(n, Fixed)
}

/// The hash of `bytes` that may be written to disk: rapidhash v3, whose
/// output is fixed across platforms, builds and releases.
pub fn stable(bytes: &[u8]) -> u64 {
    rapidhash_v3(bytes)
}

/// What is stored beside bytes on disk to tell whether they came back as
/// they were written: the low half of their [`stable`] hash.
#[inline]
pub fn checksum(bytes: &[u8]) -> u32 {
    stable(bytes) as u32
}

/// The stable hash of bytes given in pieces: what is hashed is the pieces
/// run together, so callers length-prefix whatever could run into its
/// neighbour.
#[derive(Clone, Debug, Default)]
pub struct Stable(Vec<u8>);

impl Stable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    pub fn write_u64(&mut self, n: u64) {
        self.write(&n.to_le_bytes());
    }

    /// Length-prefixed, so consecutive strings cannot run together.
    pub fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.write(s.as_bytes());
    }

    pub fn finish(&self) -> u64 {
        stable(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// These values are on disk as keyspace ids, term ids and graph
    /// fingerprints: if this fails, every store needs rebuilding.
    #[test]
    fn stable_hashes_do_not_move() {
        let mut s = Stable::new();
        s.write_str("orders");
        s.write_u64(7);
        assert_eq!(
            s.finish(),
            stable(b"\x06\0\0\0\0\0\0\0orders\x07\0\0\0\0\0\0\0")
        );
        assert_eq!(stable(b""), PINNED_EMPTY);
        assert_eq!(stable(b"orders"), PINNED_ORDERS);
    }

    const PINNED_EMPTY: u64 = 232_177_599_295_442_350;
    const PINNED_ORDERS: u64 = 9_521_259_283_322_134_423;
}
