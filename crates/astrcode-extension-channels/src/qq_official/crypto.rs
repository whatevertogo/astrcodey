//! Ed25519 signing and signature verification for QQ Official webhook callbacks.

use astrcode_extension_sdk::types::encode_lower_hex;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};

use super::protocol::QqOfficialError;

const ED25519_SEED_LEN: usize = 32;
const ED25519_SIGNATURE_LEN: usize = 64;
const MAX_VALIDATION_TOKEN_LEN: usize = 128;
const MAX_EVENT_TS_LEN: usize = 16;
pub(crate) const WEBHOOK_TIMESTAMP_TOLERANCE_SECS: u64 = 300;

/// Strict charset check for QQ Official `op=13` `plain_token` challenges.
///
/// Rejecting JSON syntax characters (`{`, `}`, `"`, `:`, whitespace, etc.) prevents unauthenticated
/// callers from turning `op=13` into an Ed25519 signing oracle for forged `op=0` webhook payloads.
pub(crate) fn is_valid_validation_token(plain_token: &str) -> bool {
    !plain_token.is_empty()
        && plain_token.len() <= MAX_VALIDATION_TOKEN_LEN
        && plain_token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
        })
}

/// Validate that a webhook timestamp header or `event_ts` is a bounded ASCII decimal integer.
pub(crate) fn parse_webhook_timestamp(timestamp: &str) -> Option<u64> {
    if timestamp.is_empty()
        || timestamp.len() > MAX_EVENT_TS_LEN
        || !timestamp.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    timestamp.parse::<u64>().ok()
}

/// Check that a webhook Unix-seconds timestamp falls within `tolerance_secs` of `now_secs`.
pub(crate) fn is_fresh_webhook_timestamp(
    timestamp: &str,
    now_secs: u64,
    tolerance_secs: u64,
) -> bool {
    parse_webhook_timestamp(timestamp).is_some_and(|ts| now_secs.abs_diff(ts) <= tolerance_secs)
}

pub(crate) fn build_ed25519_seed(secret: &str) -> Result<[u8; ED25519_SEED_LEN], QqOfficialError> {
    let bytes = secret.as_bytes();
    if bytes.is_empty() {
        return Err(QqOfficialError::Crypto(
            "qq official clientSecret must not be empty".to_owned(),
        ));
    }
    let mut seed = [0u8; ED25519_SEED_LEN];
    for (idx, slot) in seed.iter_mut().enumerate() {
        *slot = bytes[idx % bytes.len()];
    }
    Ok(seed)
}

pub(crate) fn sign_validation_challenge(
    secret: &str,
    event_ts: &str,
    plain_token: &str,
) -> Result<String, QqOfficialError> {
    if parse_webhook_timestamp(event_ts).is_none() {
        return Err(QqOfficialError::Crypto(
            "invalid validation event_ts: expected numeric unix timestamp".to_owned(),
        ));
    }
    if !is_valid_validation_token(plain_token) {
        return Err(QqOfficialError::Crypto(
            "invalid validation plain_token charset or length".to_owned(),
        ));
    }
    sign_ed25519_payload(secret, event_ts, plain_token.as_bytes())
}

#[cfg(test)]
pub(crate) fn sign_webhook_payload_for_test(
    secret: &str,
    timestamp: &str,
    body: &[u8],
) -> Result<String, QqOfficialError> {
    sign_ed25519_payload(secret, timestamp, body)
}

fn sign_ed25519_payload(
    secret: &str,
    timestamp: &str,
    body: &[u8],
) -> Result<String, QqOfficialError> {
    let seed = build_ed25519_seed(secret)?;
    let key_pair = Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|_| QqOfficialError::Crypto("invalid ed25519 signing seed".to_owned()))?;
    let mut message = Vec::with_capacity(timestamp.len() + body.len());
    message.extend_from_slice(timestamp.as_bytes());
    message.extend_from_slice(body);
    Ok(encode_lower_hex(key_pair.sign(&message).as_ref()))
}

pub(crate) fn verify_webhook_signature(
    secret: &str,
    timestamp: Option<&str>,
    signature_hex: Option<&str>,
    body: &[u8],
) -> bool {
    let (Some(timestamp), Some(signature_hex)) = (timestamp, signature_hex) else {
        return false;
    };
    let Some(signature) = hex_decode_exact::<ED25519_SIGNATURE_LEN>(signature_hex.trim()) else {
        return false;
    };
    if signature[63] & 224 != 0 {
        return false;
    }
    let Ok(seed) = build_ed25519_seed(secret) else {
        return false;
    };
    let Ok(key_pair) = Ed25519KeyPair::from_seed_unchecked(&seed) else {
        return false;
    };
    let mut payload = Vec::with_capacity(timestamp.len() + body.len());
    payload.extend_from_slice(timestamp.as_bytes());
    payload.extend_from_slice(body);
    let public_key = UnparsedPublicKey::new(&ED25519, key_pair.public_key().as_ref());
    public_key.verify(&payload, &signature).is_ok()
}

fn hex_decode_exact<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let bytes = hex.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let mut decoded = [0u8; N];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (slot, pair) in decoded.iter_mut().zip(pairs) {
        let high = hex_nibble(pair[0])?;
        let low = hex_nibble(pair[1])?;
        *slot = (high << 4) | low;
    }
    Some(decoded)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};

    use super::{
        WEBHOOK_TIMESTAMP_TOLERANCE_SECS, build_ed25519_seed, hex_decode_exact,
        is_fresh_webhook_timestamp, is_valid_validation_token, sign_validation_challenge,
        sign_webhook_payload_for_test, verify_webhook_signature,
    };

    #[test]
    fn qq_official_ed25519_signs_validation_and_verifies_webhook_signature() {
        let short = "short-secret";
        let seed = build_ed25519_seed(short).unwrap();
        assert_eq!(&seed[..short.len()], short.as_bytes());
        assert_eq!(&seed[short.len()..short.len() * 2], short.as_bytes());

        let exact = "0123456789abcdef0123456789abcdef";
        assert_eq!(build_ed25519_seed(exact).unwrap(), exact.as_bytes());

        let long = "0123456789abcdef0123456789abcdef-extra";
        assert_eq!(build_ed25519_seed(long).unwrap(), &long.as_bytes()[..32]);

        let sig_hex = sign_validation_challenge(short, "1700000000", "plain-tok").unwrap();
        assert_eq!(sig_hex.len(), 128);
        let sig_bytes = hex_decode_exact::<64>(&sig_hex).unwrap();
        let key_pair = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let pub_key = UnparsedPublicKey::new(&ED25519, key_pair.public_key().as_ref());
        assert!(pub_key.verify(b"1700000000plain-tok", &sig_bytes).is_ok());

        let ts = "1700000100";
        let body = br#"{"op":0,"t":"C2C_MESSAGE_CREATE","d":{}}"#;
        let body_sig = sign_webhook_payload_for_test(short, ts, body).unwrap();
        assert!(verify_webhook_signature(
            short,
            Some(ts),
            Some(&body_sig),
            body
        ));
        assert!(!verify_webhook_signature(
            short,
            Some(ts),
            Some(&body_sig),
            br#"{"op":0,"tampered":true}"#
        ));
        assert!(!verify_webhook_signature(
            "wrong-secret",
            Some(ts),
            Some(&body_sig),
            body
        ));
        assert!(!verify_webhook_signature(
            short,
            None,
            Some(&body_sig),
            body
        ));

        let mut malleable = sig_bytes;
        malleable[63] |= 0x20;
        let malleable_hex = super::encode_lower_hex(&malleable);
        assert!(!verify_webhook_signature(
            short,
            Some(ts),
            Some(&malleable_hex),
            body
        ));
    }

    #[test]
    fn qq_official_validation_rejects_oracle_payloads_and_checks_timestamp_freshness() {
        let secret = "oracle-guard-secret";
        // Forged op=0 JSON payload must never be signed by validation challenge.
        assert!(
            sign_validation_challenge(secret, "1700000000", r#"{"op":0,"t":"C2C_MESSAGE_CREATE"}"#)
                .is_err()
        );
        // Empty, oversized, or whitespace tokens are rejected.
        assert!(!is_valid_validation_token(""));
        assert!(!is_valid_validation_token(&"a".repeat(129)));
        assert!(!is_valid_validation_token("tok 123"));
        assert!(is_valid_validation_token("ArqIhQ2g_123-abc+/="));
        // Non-numeric or empty event_ts is rejected.
        assert!(sign_validation_challenge(secret, "", "tok-1").is_err());
        assert!(sign_validation_challenge(secret, "1700000000abc", "tok-1").is_err());
        assert!(sign_validation_challenge(secret, "-1700000000", "tok-1").is_err());
        assert!(sign_validation_challenge(secret, "12345678901234567", "tok-1").is_err());

        // Timestamp freshness window.
        let now = 1_750_000_000u64;
        assert!(is_fresh_webhook_timestamp(
            "1750000000",
            now,
            WEBHOOK_TIMESTAMP_TOLERANCE_SECS
        ));
        assert!(is_fresh_webhook_timestamp(
            "1749999700",
            now,
            WEBHOOK_TIMESTAMP_TOLERANCE_SECS
        ));
        assert!(!is_fresh_webhook_timestamp(
            "1749999699",
            now,
            WEBHOOK_TIMESTAMP_TOLERANCE_SECS
        ));
        assert!(!is_fresh_webhook_timestamp(
            "1750000301",
            now,
            WEBHOOK_TIMESTAMP_TOLERANCE_SECS
        ));
        assert!(!is_fresh_webhook_timestamp(
            "not-a-timestamp",
            now,
            WEBHOOK_TIMESTAMP_TOLERANCE_SECS
        ));
    }
}
