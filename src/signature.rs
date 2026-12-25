//! TRON wallet signatures over a timestamp, used as proof of wallet ownership.
use crate::app::App;
use crate::crypto::unhex;
use crate::error::{AppError, Error, Result};
use crate::js;
use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
use serde_json::json;
use sha3::{Digest, Keccak256};

/// Tolerated clock skew for timestamps slightly ahead of the server clock.
const FUTURE_SKEW_SECONDS: i64 = 300;

/// `<signature>_<timestamp>`
#[derive(Debug, PartialEq)]
pub struct SignatureToken {
    pub signature: String,
    pub timestamp: i64,
    pub token: String,
}

impl SignatureToken {
    /// Accepts an optional `Signature ` prefix.
    pub fn parse(raw: &str) -> Option<Self> {
        let token = js::trim(js::strip_scheme(raw, "Signature").unwrap_or(raw));
        let (signature, digits) = token.rsplit_once('_')?;
        if signature.contains(['\n', '\r', '\u{2028}', '\u{2029}']) || digits.is_empty() {
            return None;
        }
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let timestamp = digits.parse::<f64>().ok().filter(|n| *n > 0.0 && *n <= js::MAX_SAFE_INTEGER)? as i64;
        let signature = js::trim(signature);
        (!signature.is_empty()).then(|| SignatureToken {
            signature: signature.to_owned(),
            timestamp,
            token: token.to_owned(),
        })
    }

    /// Unix seconds. Wallets may sign milliseconds.
    pub fn seconds(&self) -> i64 {
        if self.timestamp > 100_000_000_000 { self.timestamp / 1000 } else { self.timestamp }
    }
}

/// Hex of the decimal digits: the text wallets are asked to sign, and the only one that TronSave
/// checks. A signature over anything else recovers an address too, but a random one.
fn sign_text(timestamp: i64) -> String {
    crate::crypto::hex(timestamp.to_string().as_bytes())
}

pub fn message_digest(message: &str) -> [u8; 32] {
    let mut hash = Keccak256::new();
    hash.update(format!("\x19TRON Signed Message:\n{}", message.len()));
    hash.update(message);
    hash.finalize().into()
}

fn address_of(key: &VerifyingKey) -> String {
    let point = key.to_sec1_point(false);
    let hash = Keccak256::digest(&point.as_bytes()[1..]);
    let mut payload = vec![0x41];
    payload.extend_from_slice(&hash[12..]);
    bs58::encode(payload).with_check().into_string()
}

/// Address whose key produced `signature` (hex, 64 or 65 bytes) over `message`.
fn recover(message: &str, signature: &str) -> Option<String> {
    let mut bytes = unhex(signature.strip_prefix("0x").unwrap_or(signature))?;
    let odd = match bytes.len() {
        64 => {
            let odd = bytes[32] & 0x80 != 0;
            bytes[32] &= 0x7f;
            odd
        }
        65 if bytes[32] & 0x80 == 0 => match bytes[64] {
            0 | 27 => false,
            1 | 28 => true,
            v @ 35.. => v & 1 == 0,
            _ => return None,
        },
        _ => return None,
    };
    let signature = Signature::from_slice(&bytes[..64]).ok()?;
    // `(r, s, v)` and `(r, n - s, !v)` are the same signature; the verifier wants the low `s`.
    let low = signature.normalize_s();
    let odd = odd ^ (low != signature);
    let key = VerifyingKey::recover_from_prehash(&message_digest(message), &low, RecoveryId::new(odd, false)).ok()?;
    Some(address_of(&key))
}

impl App {
    /// Issues the message a wallet signs to log in.
    pub async fn create_sign_message(&self) -> Result<(String, i64)> {
        let timestamp = js::now_unix();
        let record = json!({ "walletAddress": null, "createdAt": timestamp });
        let key = format!("auth:sign-message:timestamp:{timestamp}");
        self.store.set(&key, &record, self.config.sign_message_ttl).await?;
        Ok((sign_text(timestamp), timestamp))
    }

    /// The age window bounds replay of a leaked signature.
    pub fn assert_fresh(&self, token: &SignatureToken) -> Result<()> {
        let (signed, now) = (token.seconds(), js::now_unix());
        if signed > now + FUTURE_SKEW_SECONDS || now - signed > self.config.signature_max_age {
            return Err(AppError::new("Signed timestamp is expired or in the future", 401, "SIGNATURE_EXPIRED")
                .retryable(false)
                .hint("Call `tronsave_get_sign_message` for a fresh timestamp, sign it, then call `tronsave_login` again.")
                .into());
        }
        Ok(())
    }

    /// Returns the wallet that signed the message of this timestamp.
    pub fn signing_wallet(&self, token: &SignatureToken) -> Result<String> {
        self.assert_fresh(token)?;
        recover(&sign_text(token.timestamp), &token.signature)
            .ok_or_else(|| {
                Error::App(
                    AppError::new("Invalid TRON signature", 401, "INVALID_SIGNATURE").retryable(false).hint(
                        "Sign the exact `message` returned by `tronsave_get_sign_message` with the wallet, then send `<signature>_<timestamp>`.",
                    ),
                )
            })
    }
}

/// Signs a 32-byte digest: `r || s || v` in hex, as TRON transactions carry it.
pub fn sign_digest(digest: &[u8; 32], private_key: &[u8]) -> Option<String> {
    let key = k256::ecdsa::SigningKey::from_slice(private_key).ok()?;
    let (signature, id) = key.sign_prehash_recoverable(digest);
    Some(format!("{}{:02x}", crate::crypto::hex(&signature.to_bytes()), 27 + u8::from(id.is_y_odd())))
}

/// Signs text like a TRON wallet does (`signMessageV2`).
pub fn sign_message(message: &str, private_key: &[u8]) -> Option<String> {
    sign_digest(&message_digest(message), private_key).map(|s| format!("0x{s}"))
}

/// Address of a private key.
pub fn wallet_address(private_key: &[u8]) -> Option<String> {
    let key = k256::ecdsa::SigningKey::from_slice(private_key).ok()?;
    Some(address_of(key.verifying_key()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [0x11; 32];

    #[test]
    fn tokens() {
        let t = SignatureToken::parse("signature  0xab_c_0123").unwrap();
        assert_eq!((&*t.signature, t.timestamp, &*t.token), ("0xab_c", 123, "0xab_c_0123"));
        for bad in ["", "0xab", "0xab_", "_12", "0xab_0", "0xab_1x", "0xab_99999999999999999", "a\nb_1"] {
            assert_eq!(SignatureToken::parse(bad), None, "{bad:?}");
        }
        assert_eq!(SignatureToken::parse("x_1761200000123").unwrap().seconds(), 1_761_200_000);
    }

    #[test]
    fn recovers_the_signer() {
        let wallet = wallet_address(&KEY).unwrap();
        assert!(wallet.starts_with('T') && wallet.len() == 34);
        let message = sign_text(1_761_200_000);
        assert_eq!(message, "31373631323030303030");
        let signature = sign_message(&message, &KEY).unwrap();
        assert_eq!(recover(&message, &signature).as_deref(), Some(&*wallet));
        assert_eq!(recover(&message, &signature[2..]).as_deref(), Some(&*wallet));
        assert_ne!(recover("other", &signature).as_deref(), Some(&*wallet));

        // EIP-2098 compact form, and the equivalent high-s form.
        let mut raw = unhex(&signature[2..]).unwrap();
        let odd = raw.pop() == Some(28);
        raw[32] |= u8::from(odd) << 7;
        assert_eq!(recover(&message, &crate::crypto::hex(&raw)).as_deref(), Some(&*wallet));
    }

    #[test]
    fn rejects_malformed_signatures() {
        for bad in ["", "0x", "zz", &"12".repeat(63), &format!("{}02", "12".repeat(64)), &"ff".repeat(65)] {
            assert_eq!(recover("m", bad), None, "{bad}");
        }
    }
}
