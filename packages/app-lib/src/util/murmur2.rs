//! MurmurHash2 (CurseForge variant) file fingerprinting
//!
//! CurseForge identifies files by a MurmurHash2 variant computed over the file
//! bytes with all 0x09, 0x0a, 0x0d and 0x20 bytes stripped, using a seed of 1
//! and 32-bit unsigned arithmetic.

fn is_cf_whitespace(byte: u8) -> bool {
    matches!(byte, 0x09 | 0x0a | 0x0d | 0x20)
}

/// Computes the CurseForge variant of MurmurHash2 for the given bytes.
pub fn murmur2(data: &[u8]) -> u32 {
    const M: u32 = 0x5bd1_e995;
    const R: u32 = 24;
    const SEED: u32 = 1;

    let length =
        data.iter().filter(|byte| !is_cf_whitespace(**byte)).count() as u32;
    let mut hash = SEED ^ length;
    let mut chunk = 0u32;
    let mut chunk_bits = 0u32;

    for &byte in data {
        if is_cf_whitespace(byte) {
            continue;
        }

        chunk |= u32::from(byte) << chunk_bits;
        chunk_bits += 8;

        if chunk_bits == 32 {
            let mut k = chunk.wrapping_mul(M);
            k ^= k >> R;
            k = k.wrapping_mul(M);
            hash = hash.wrapping_mul(M) ^ k;
            chunk = 0;
            chunk_bits = 0;
        }
    }

    if chunk_bits > 0 {
        hash = (hash ^ chunk).wrapping_mul(M);
    }

    hash ^= hash >> 13;
    hash = hash.wrapping_mul(M);
    hash ^= hash >> 15;

    hash
}

#[cfg(test)]
mod tests {
    use super::murmur2;

    #[test]
    fn empty_input() {
        assert_eq!(murmur2(&[]), 1540447798);
    }

    #[test]
    fn known_vectors() {
        assert_eq!(murmur2(b"hello"), 2788266382);
        assert_eq!(murmur2(b"abcd"), 3376380438);
        assert_eq!(murmur2(b"ab"), 1692487918);
        assert_eq!(murmur2(b"abc"), 1621425345);
        assert_eq!(murmur2(b"hello world"), 2824650221);
    }

    #[test]
    fn zero_byte() {
        assert_eq!(murmur2(&[0x00]), 0);
    }

    #[test]
    fn whitespace_bytes_are_stripped() {
        assert_eq!(murmur2(b"a b"), murmur2(b"ab"));
    }
}
