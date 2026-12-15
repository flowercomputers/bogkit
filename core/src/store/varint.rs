//! Variable-length integers: seven bits a byte, low bits first, the top
//! bit set on every byte but the last. Lengths, counts and offsets in
//! tables and the WAL are written this way, since most are small.

/// Append `n`.
#[inline]
pub fn put(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// `n` as it would be appended, and how many of the bytes it takes.
#[inline]
pub fn bytes(mut n: u64) -> ([u8; 10], usize) {
    let mut out = [0u8; 10];
    let mut len = 0;
    while n >= 0x80 {
        out[len] = n as u8 | 0x80;
        n >>= 7;
        len += 1;
    }
    out[len] = n as u8;
    (out, len + 1)
}

/// The integer at `*at` in `b[..end]`, moving `at` past it. `None` if it
/// runs past `end` or past 64 bits.
#[inline]
pub fn take(b: &[u8], end: usize, at: &mut usize) -> Option<u64> {
    let mut n = 0u64;
    let mut shift = 0;
    loop {
        if *at >= end || shift > 63 {
            return None;
        }
        let byte = b[*at];
        *at += 1;
        n |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(n);
        }
        shift += 7;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_at_every_width_and_stops_at_the_end() {
        for n in [0, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX] {
            let mut out = Vec::new();
            put(&mut out, n);
            let (b, len) = bytes(n);
            assert_eq!(out, b[..len]);
            let mut at = 0;
            assert_eq!(take(&out, out.len(), &mut at), Some(n));
            assert_eq!(at, out.len());
            // cut short, it is not an integer
            assert_eq!(take(&out, out.len() - 1, &mut 0), None);
        }
        // more continuation bytes than 64 bits hold
        assert_eq!(take(&[0xff; 11], 11, &mut 0), None);
    }
}
