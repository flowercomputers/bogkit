//! Filters: which keys, and which groups, a run of a table's blocks holds.
//!
//! A [binary fuse filter](https://arxiv.org/abs/2201.01174) over the
//! [stable hashes](crate::hash::stable) of the keys: about nine bits a
//! key, and it answers "not here" for all but one in 256 of the keys
//! that are not, without reading a block. It never says so of a key that
//! is. Tables never change, which is what the structure asks.
//!
//! A filter also holds the [group prefix](crate::OrderedCodec::group_prefix) of
//! every key that has one, hashed apart from whole keys, so a scan of one
//! group skips the tables that hold none of it.
//!
//! `xorf` builds the filter; reading it is the dozen lines below, so what
//! is on disk is read by this crate's own definition.
//!
//! [`OrderedCodec::group_prefix`]: crate::store::codec::OrderedCodec::group_prefix

use xorf::BinaryFuse8;

use crate::hash::stable;

/// What a key is known by in a filter.
#[inline]
pub fn key_hash(key: &[u8]) -> u64 {
    stable(key)
}

/// What a group is known by: not what a key of the same bytes would be.
#[inline]
pub fn group_hash(prefix: &[u8]) -> u64 {
    stable(prefix) ^ 0x9E37_79B9_7F4A_7C15
}

pub struct Filter {
    seed: u64,
    segment_length: u32,
    segment_length_mask: u32,
    segment_count_length: u32,
    fingerprints: Box<[u8]>,
}

/// The fixed part of an encoded filter.
const HEAD: usize = 8 + 4 + 4 + 4;

impl Filter {
    /// A filter of `hashes`, which it sorts. `None` if one cannot be
    /// made of them, which is rare and costs only the reads the filter
    /// would have saved.
    pub fn build(hashes: &mut Vec<u64>) -> Option<Filter> {
        // the same hash twice has no solution
        hashes.sort_unstable();
        hashes.dedup();
        let f = BinaryFuse8::try_from(&hashes[..]).ok()?;
        let d = f.descriptor;
        let filter = Filter {
            seed: d.seed,
            segment_length: d.segment_length,
            segment_length_mask: d.segment_length_mask,
            segment_count_length: d.segment_count_length,
            fingerprints: f.fingerprints,
        };
        // built by another crate and read by this one: if they ever
        // disagree, go without
        (filter.sound() && hashes.iter().all(|&h| filter.may_hold(h))).then_some(filter)
    }

    /// Whether every lookup stays inside the fingerprints.
    fn sound(&self) -> bool {
        let reach = u64::from(self.segment_count_length) + 2 * u64::from(self.segment_length);
        u64::from(self.segment_length_mask) == u64::from(self.segment_length).wrapping_sub(1)
            && self.segment_length.is_power_of_two()
            && reach <= self.fingerprints.len() as u64
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend(self.seed.to_le_bytes());
        out.extend(self.segment_length.to_le_bytes());
        out.extend(self.segment_length_mask.to_le_bytes());
        out.extend(self.segment_count_length.to_le_bytes());
        out.extend_from_slice(&self.fingerprints);
    }

    pub fn decode(b: &[u8]) -> Option<Filter> {
        if b.len() < HEAD {
            return None;
        }
        let u32_at = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let filter = Filter {
            seed: u64::from_le_bytes(b[..8].try_into().unwrap()),
            segment_length: u32_at(8),
            segment_length_mask: u32_at(12),
            segment_count_length: u32_at(16),
            fingerprints: b[HEAD..].into(),
        };
        filter.sound().then_some(filter)
    }

    /// False only if nothing with this hash went into the filter.
    #[inline]
    pub fn may_hold(&self, hash: u64) -> bool {
        // murmur3's finalizer over the hash and the filter's seed
        let mut h = hash.wrapping_add(self.seed);
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        h ^= h >> 33;
        let h0 = ((u128::from(h) * u128::from(self.segment_count_length)) >> 64) as u32;
        let h1 = (h0 + self.segment_length) ^ ((h >> 18) as u32 & self.segment_length_mask);
        let h2 = (h0 + 2 * self.segment_length) ^ (h as u32 & self.segment_length_mask);
        let at = |i: u32| self.fingerprints[i as usize];
        (h ^ (h >> 32)) as u8 == at(h0) ^ at(h1) ^ at(h2)
    }

    /// Estimated bytes held.
    pub fn bytes(&self) -> usize {
        size_of::<Self>() + self.fingerprints.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hashes(n: u64, salt: u64) -> Vec<u64> {
        (0..n)
            .map(|i| key_hash(&(i ^ salt).to_le_bytes()))
            .collect()
    }

    #[test]
    fn holds_every_key_it_was_given_and_few_others() {
        for n in [0, 1, 2, 3, 10, 1_000, 100_000] {
            let mut keys = hashes(n, 0);
            let filter = Filter::build(&mut keys).expect("builds");
            assert!(keys.iter().all(|&h| filter.may_hold(h)), "{n} keys");
            let mut bytes = Vec::new();
            filter.encode(&mut bytes);
            let back = Filter::decode(&bytes).expect("decodes");
            assert!(keys.iter().all(|&h| back.may_hold(h)), "{n} keys");
            if n < 1_000 {
                continue;
            }
            // one stranger in 256 let through, at about nine bits a key
            // once there are enough keys to spread the fixed costs over
            assert!(n < 100_000 || (bytes.len() as u64 * 8) < n * 10);
            let others = hashes(n, 1 << 40);
            let wrong = others.iter().filter(|&&h| back.may_hold(h)).count();
            assert!((wrong as u64) < n / 100, "{wrong} of {n}");
        }
    }

    #[test]
    fn the_same_hash_twice_is_one_key_and_a_group_is_not_its_bytes_as_a_key() {
        let mut keys = vec![7, 7, 9, 7];
        let filter = Filter::build(&mut keys).expect("builds");
        assert!(filter.may_hold(7) && filter.may_hold(9));
        assert_ne!(key_hash(b"group"), group_hash(b"group"));
    }

    #[test]
    fn a_damaged_filter_is_refused_not_read_out_of_bounds() {
        let mut keys = hashes(1_000, 0);
        let mut bytes = Vec::new();
        Filter::build(&mut keys).unwrap().encode(&mut bytes);
        assert!(Filter::decode(&bytes[..HEAD - 1]).is_none());
        assert!(Filter::decode(&bytes[..bytes.len() - 1]).is_none());
        let mut long = bytes.clone();
        long[8..12].copy_from_slice(&(1u32 << 30).to_le_bytes());
        assert!(Filter::decode(&long).is_none());
    }
}
