//! OBS WebSocket v5 SHA-256 challenge-response authentication.
//!
//! Implements the exact two-stage SHA-256 + Base64 authentication handshake defined by
//! the OBS WebSocket v5 protocol specification:
//!
//! 1. `secret = base64(sha256_raw(password + salt))`
//! 2. `auth_response = base64(sha256_raw(secret + challenge))`

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Generates a fresh `(salt, challenge)` pair of Base64-encoded random 32-byte tokens.
///
/// Each token is constructed from two independent v4 UUIDs (32 random bytes total)
/// encoded with standard Base64.
#[must_use]
pub fn generate_salt_and_challenge() -> (String, String) {
    let mut salt_bytes = [0u8; 32];
    salt_bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    salt_bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());

    let mut challenge_bytes = [0u8; 32];
    challenge_bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    challenge_bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());

    (STANDARD.encode(salt_bytes), STANDARD.encode(challenge_bytes))
}

/// Computes the OBS WebSocket v5 SHA-256 authentication response string.
///
/// Follows the exact specification:
/// 1. `secret = base64(sha256_raw(format!("{password}{salt}")))`
/// 2. `base64(sha256_raw(format!("{secret}{challenge}")))`
#[must_use]
pub fn compute_auth_response(password: &str, salt: &str, challenge: &str) -> String {
    let mut first = Sha256::new();
    first.update(password.as_bytes());
    first.update(salt.as_bytes());
    let secret = STANDARD.encode(first.finalize());

    let mut second = Sha256::new();
    second.update(secret.as_bytes());
    second.update(challenge.as_bytes());
    STANDARD.encode(second.finalize())
}

/// Verifies a client-supplied authentication response in constant time.
///
/// Returns `true` if and only if `provided` matches [`compute_auth_response`] for the
/// given `(password, salt, challenge)` tuple.
#[must_use]
pub fn verify_auth_response(password: &str, salt: &str, challenge: &str, provided: &str) -> bool {
    let expected = compute_auth_response(password, salt, challenge);
    constant_time_eq(expected.as_bytes(), provided.as_bytes())
}

/// Compares two byte slices without short-circuiting on the first differing byte.
#[inline]
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_distinct_non_empty_base64_tokens() {
        let (salt1, chal1) = generate_salt_and_challenge();
        let (salt2, chal2) = generate_salt_and_challenge();

        assert_ne!(salt1, chal1);
        assert_ne!(salt1, salt2);
        assert_ne!(chal1, chal2);
        assert_eq!(STANDARD.decode(&salt1).expect("valid base64").len(), 32);
        assert_eq!(STANDARD.decode(&chal1).expect("valid base64").len(), 32);
    }

    #[test]
    fn matches_obs_websocket_v5_reference_vector() {
        // Official OBS WebSocket v5 specification example inputs and final expected auth string.
        let password = "supersecretpassword";
        let salt = "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=";
        let challenge = "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY=";

        let secret = STANDARD.encode(Sha256::digest(format!("{password}{salt}").as_bytes()));
        let expected_auth = "1Ct943GAT+6YQUUX47Ia/ncufilbe6+oD6lY+5kaCu4=";

        let computed = compute_auth_response(password, salt, challenge);
        let manual = STANDARD.encode(Sha256::digest(format!("{secret}{challenge}").as_bytes()));
        assert_eq!(computed, manual);
        assert_eq!(computed, expected_auth);
        assert_eq!(STANDARD.decode(&computed).expect("valid base64").len(), 32);

        assert!(verify_auth_response(password, salt, challenge, &computed));
        assert!(!verify_auth_response(
            "wrongpassword",
            salt,
            challenge,
            &computed
        ));
        assert!(!verify_auth_response(
            password,
            salt,
            challenge,
            "short"
        ));
        // Single character flip in same-length response must fail.
        let mut tampered = computed.clone().into_bytes();
        tampered[0] = if tampered[0] == b'A' { b'B' } else { b'A' };
        let tampered_str = String::from_utf8(tampered).expect("ascii");
        assert!(!verify_auth_response(
            password,
            salt,
            challenge,
            &tampered_str
        ));
    }

    #[test]
    fn verify_accepts_empty_password_when_exact_digest_matches() {
        let (salt, challenge) = generate_salt_and_challenge();
        let digest = compute_auth_response("", &salt, &challenge);
        assert!(verify_auth_response("", &salt, &challenge, &digest));
        assert!(!verify_auth_response("nonempty", &salt, &challenge, &digest));
    }
}
