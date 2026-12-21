//! RFC 4648 base64 with padding.
//!
//! Frame payloads cross the wire as base64. This decoder is dependency-free so
//! the adapter module builds without the crate's optional features.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// A byte that is neither an alphabet symbol nor trailing padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidBase64 {
    /// Byte offset of the first offending symbol.
    pub offset: usize,
}

pub fn encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Decodes padded or unpadded standard base64. Whitespace, URL-safe symbols
/// and data after padding are rejected rather than skipped.
pub fn decode(input: &str) -> Result<Vec<u8>, InvalidBase64> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let mut accumulator: u32 = 0;
    let mut bits: u32 = 0;
    let mut padding = 0usize;
    for (offset, &byte) in bytes.iter().enumerate() {
        if byte == b'=' {
            padding += 1;
            continue;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(InvalidBase64 { offset }),
        };
        if padding > 0 {
            return Err(InvalidBase64 { offset });
        }
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    // A lone trailing symbol carries no byte, and padding must complete a quad.
    if bits >= 6 || padding > 2 || (padding > 0 && !bytes.len().is_multiple_of(4)) {
        return Err(InvalidBase64 {
            offset: bytes.len().saturating_sub(1),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_rfc_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(plain.as_bytes()), encoded);
            assert_eq!(decode(encoded).unwrap(), plain.as_bytes());
        }
    }

    #[test]
    fn round_trips_every_short_length() {
        let noise: Vec<u8> = (0..1024u32).map(|i| (i * 31 + i / 7) as u8).collect();
        for len in 0..=noise.len() {
            let encoded = encode(&noise[..len]);
            assert_eq!(decode(&encoded).unwrap(), &noise[..len], "length {len}");
        }
    }

    #[test]
    fn accepts_unpadded_input() {
        assert_eq!(decode("Zm9vYg").unwrap(), b"foob");
        assert_eq!(decode("Zm8").unwrap(), b"fo");
    }

    #[test]
    fn rejects_symbols_outside_the_alphabet() {
        assert_eq!(decode("Zm9v\n"), Err(InvalidBase64 { offset: 4 }));
        assert_eq!(decode("Zm-v"), Err(InvalidBase64 { offset: 2 }));
        assert_eq!(decode("Zg==Zg=="), Err(InvalidBase64 { offset: 4 }));
        assert_eq!(decode("Z"), Err(InvalidBase64 { offset: 0 }));
        assert_eq!(decode("Zg==="), Err(InvalidBase64 { offset: 4 }));
    }
}
