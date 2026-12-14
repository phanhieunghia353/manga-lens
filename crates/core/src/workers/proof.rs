//! Proof that the program on a worker port is the worker this app started.
//!
//! `/health` is asked with a fresh nonce and no secret; the worker answers with
//! `HMAC-SHA256(secret, nonce)` (`reader/service.py` `Handler.proof`). Only an
//! answer with the right proof counts, so a program that grabbed the port never
//! receives the secret or a page image.
//!
//! HMAC (RFC 2104) over the `sha2` crate already in use, checked against the
//! RFC 4231 vectors below; no extra dependency for twenty lines.

use sha2::{Digest, Sha256};

use super::Secret;

pub const NONCE_HEADER: &str = "X-Manga-Worker-Nonce";
pub const PROOF_HEADER: &str = "X-Manga-Worker-Proof";
const BLOCK: usize = 64;

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let hashed;
    let key = if key.len() > BLOCK {
        hashed = Sha256::digest(key);
        hashed.as_slice()
    } else {
        key
    };
    let mut block = [0_u8; BLOCK];
    for (slot, byte) in block.iter_mut().zip(key) {
        *slot = *byte;
    }
    let pad = |value: u8| block.map(|byte| byte ^ value);
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    let outer = Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize();
    let mut out = [0_u8; 32];
    for (slot, byte) in out.iter_mut().zip(outer) {
        *slot = byte;
    }
    out
}

/// The proof a worker holding `secret` gives for `nonce`, as lowercase hex.
#[must_use]
pub fn proof(secret: &Secret, nonce: &str) -> String {
    sign(secret.expose(), nonce)
}

/// [`proof`] from the secret's text, as a worker computes it.
#[must_use]
pub fn sign(secret: &str, nonce: &str) -> String {
    hex::encode(hmac_sha256(secret.as_bytes(), nonce.as_bytes()))
}

/// Compares in time independent of where the values differ.
#[must_use]
pub fn matches(expected: &str, given: &str) -> bool {
    expected.len() == given.len() && expected.bytes().zip(given.bytes()).fold(0_u8, |diff, (a, b)| diff | (a ^ b)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_4231_vectors() {
        let cases: [(Vec<u8>, &[u8], &str); 3] = [
            (vec![0x0b; 20], b"Hi There", "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"),
            (b"Jefe".to_vec(), b"what do ya want for nothing?", "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"),
            (vec![0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First", "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"),
        ];
        for (key, message, expected) in cases {
            assert_eq!(hex::encode(hmac_sha256(&key, message)), expected);
        }
    }

    #[test]
    fn comparison_needs_the_exact_value() {
        assert!(matches("abcd", "abcd"));
        assert!(!matches("abcd", "abce"));
        assert!(!matches("abcd", "abc"));
    }
}
