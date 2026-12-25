//! Hashing, random identifiers and secret masking.
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes.iter().flat_map(|b| [DIGITS[(b >> 4) as usize] as char, DIGITS[(b & 15) as usize] as char]).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let digits: Option<Vec<u8>> = s.chars().map(|c| c.to_digit(16).map(|d| d as u8)).collect();
    let digits = digits.filter(|d| d.len() % 2 == 0)?;
    Some(digits.as_chunks::<2>().0.iter().map(|[high, low]| high << 4 | low).collect())
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn sha256_hex(s: &str) -> String {
    hex(&sha256(s.as_bytes()))
}

/// Constant-time comparison. Hashing first keeps lengths private.
pub fn safe_equal(a: &str, b: &str) -> bool {
    let (a, b) = (sha256(a.as_bytes()), sha256(b.as_bytes()));
    a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    bytes
}

pub fn uuid_v4() -> String {
    let mut b = random::<16>();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h = hex(&b);
    [&h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]].join("-")
}

/// 256-bit URL-safe token.
pub fn opaque(prefix: &str) -> String {
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(random::<32>()))
}

pub fn nonce() -> String {
    STANDARD.encode(random::<16>())
}

/// PKCE S256.
pub fn code_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(sha256(verifier.as_bytes()))
}

fn ends(value: &str, head: usize, tail: usize, joint: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let first: String = chars[..head].iter().collect();
    let last: String = chars[chars.len() - tail..].iter().collect();
    format!("{first}{joint}{last}")
}

/// Shortens an identifier for logs (`abcdef...wxyz`).
pub fn mask_id(value: &str, head: usize, tail: usize) -> String {
    if value.chars().count() <= head + tail { value.to_owned() } else { ends(value, head, tail, "...") }
}

/// Masks a credential for display (`abcd…xyz`); short values are fully hidden.
pub fn mask_secret(value: &str) -> String {
    if value.chars().count() <= 10 { "****".to_owned() } else { ends(value, 4, 3, "…") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings() {
        assert_eq!(unhex("00fF").unwrap(), [0, 255]);
        assert!(unhex("abc").is_none() && unhex("zz").is_none());
        assert_eq!(sha256_hex(""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        // RFC 7636 appendix B.
        assert_eq!(
            code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn identifiers() {
        let id = uuid_v4();
        assert_eq!((id.len(), id.as_bytes()[14]), (36, b'4'));
        assert_ne!(id, uuid_v4());
        assert_eq!(opaque("tsv_at_").len(), 50);
    }

    #[test]
    fn masking() {
        assert_eq!(mask_secret("0123456789"), "****");
        assert_eq!(mask_secret("0123456789a"), "0123…89a");
        assert_eq!(mask_id("0123456789ab", 4, 3), "0123...9ab");
        assert!(safe_equal("a", "a") && !safe_equal("a", "ab"));
    }
}
