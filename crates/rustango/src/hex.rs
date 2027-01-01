//! Small lowercase-hex codec with no dependencies.
//!
//! It sits outside [`crate::crypto::internal`] so callers that do not build
//! `hmac` and `sha2`, such as pagination cursors and `row_to_json`,
//! can share the same code. `crate::crypto::internal` re-exports it.

/// Render `bytes` as a lowercase hex string (no separator).
#[must_use]
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

/// Read hex digits of either case back into bytes.
pub(crate) fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if !s.len().is_multiple_of(2) {
        return Err(format!("odd length: {}", s.len()));
    }
    s.as_bytes()
        .chunks_exact(2)
        .map(|pair| Ok((hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?))
        .collect()
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        other => Err(format!("non-hex byte: 0x{other:02x}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_yields_empty() {
        assert_eq!(hex_encode(&[]), "");
    }

    #[test]
    fn known_byte_vector() {
        assert_eq!(hex_encode(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
    }

    #[test]
    fn full_byte_range_is_lowercase() {
        let all: Vec<u8> = (0..=255u8).collect();
        let s = hex_encode(&all);
        assert_eq!(s.len(), 512);
        assert!(s.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!s.chars().any(|c| c.is_ascii_uppercase()));
        assert_eq!(hex_decode(&s).unwrap(), all);
    }

    #[test]
    fn decode_takes_either_case_and_only_pairs_of_digits() {
        assert_eq!(hex_decode("AbCdEf").unwrap(), [0xab, 0xcd, 0xef]);
        for bad in ["abc", "zz", "+f", " f", "aé0"] {
            assert!(hex_decode(bad).is_err(), "{bad}");
        }
    }
}
