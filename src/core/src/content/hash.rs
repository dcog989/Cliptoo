use sha2::{Digest, Sha256};

/// Compute the SHA-256 hex digest and its first 8 bytes as a u64 in a single
/// pass over `content`. Use this instead of `sha256_hex` + `sha256_u64` when
/// both are needed, to avoid hashing the content twice.
pub fn sha256_hex_and_prefix(content: &str) -> (String, u64) {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let bytes = hasher.finalize();
    let hex = const_hex::encode(bytes.as_slice());
    let arr: [u8; 8] = bytes[..8].try_into().expect("SHA-256 output is >= 8 bytes");
    (hex, u64::from_le_bytes(arr))
}

/// Compute full SHA-256 hex digest (64 chars). Used for ContentHash column.
pub fn sha256_hex(content: &str) -> String {
    sha256_hex_and_prefix(content).0
}

/// Compute first 8 bytes of SHA-256 as a u64 (little-endian).
/// Used for fast in-memory paste suppression HashSet — not collision-resistant.
pub fn sha256_u64(content: &str) -> u64 {
    sha256_hex_and_prefix(content).1
}

/// Normalize line endings before hashing to ensure consistent deduplication.
/// Replaces CRLF and lone CR with LF.
pub fn normalize_line_endings(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::normalize_line_endings;

    #[test]
    fn normalizes_crlf_and_lone_cr() {
        assert_eq!(normalize_line_endings("a\r\nb\rc\nd"), "a\nb\nc\nd");
        assert_eq!(normalize_line_endings("plain"), "plain");
    }
}
