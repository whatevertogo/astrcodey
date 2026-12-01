//! Ed25519 signing and signature verification for QQ Official webhook callbacks.

use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};

use super::protocol::QqOfficialError;

const ED25519_SEED_LEN: usize = 32;
const ED25519_SIGNATURE_LEN: usize = 64;
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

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
    let seed = build_ed25519_seed(secret)?;
    let key_pair = Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|_| QqOfficialError::Crypto("invalid ed25519 signing seed".to_owned()))?;
    let mut message = Vec::with_capacity(event_ts.len() + plain_token.len());
    message.extend_from_slice(event_ts.as_bytes());
    message.extend_from_slice(plain_token.as_bytes());
    Ok(hex_encode(key_pair.sign(&message).as_ref()))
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

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX_LOWER[(byte >> 4) as usize] as char);
        out.push(HEX_LOWER[(byte & 0x0f) as usize] as char);
    }
    out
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
        build_ed25519_seed, hex_decode_exact, sign_validation_challenge, verify_webhook_signature,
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
        let body_sig =
            sign_validation_challenge(short, ts, std::str::from_utf8(body).unwrap()).unwrap();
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
        let malleable_hex = super::hex_encode(&malleable);
        assert!(!verify_webhook_signature(
            short,
            Some(ts),
            Some(&malleable_hex),
            body
        ));
    }
}
