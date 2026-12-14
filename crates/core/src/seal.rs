//! Protocol v5: the bodies of requests and replies between a paired browser
//! and the app are encrypted.
//!
//! Whoever receives a request or a reply without the client key sees only
//! ciphertext, and cannot change it, so a program taking the port after the
//! app closes cannot read or forge traffic.
//!
//! - AES-256-GCM, one key per direction and app session, each an HMAC of the
//!   client key ([`request_key`], [`reply_key`]): a packet of one direction
//!   does not open with the other, nor in another session.
//! - Packet: a 12-byte nonce, fresh from the OS random source for every packet
//!   (never a counter), then the ciphertext and its 16-byte tag.
//! - Associated data binds a request to its method, path and session
//!   ([`request_aad`]), and a reply to the request's tag and its HTTP status
//!   ([`reply_aad`]): no packet can be moved to another request or status.
//! - Any failure to open is one error, with nothing said about what failed.
//!
//! The extension does the same with `WebCrypto`; `proofs_match_the_extension`
//! and `tests/extension.test.mjs` hold the same test vectors.

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use thiserror::Error;

use crate::pairing::sign;

/// Bytes a packet adds to its plaintext: the nonce and the tag.
pub const OVERHEAD: usize = NONCE_LEN + 16;
/// The media type of a packet.
pub const CONTENT_TYPE: &str = "application/octet-stream";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SealError {
    /// Wrong key, wrong associated data, a changed byte or a short packet:
    /// deliberately one case.
    #[error("the packet does not open")]
    Open,
    #[error("the system random source failed")]
    Random,
    /// The key or the packet could not be made (not reachable with the
    /// inputs this module builds: 32-byte keys, bodies far under 64 GiB).
    #[error("the packet could not be made")]
    Make,
}

/// A 32-byte AES-256-GCM key.
pub struct Key(LessSafeKey);

impl Key {
    /// HMAC-SHA256 of `label` and `session` under the client key: 64 hex
    /// digits, read as the 32 key bytes.
    fn derive(client: &str, label: &str, session: &str) -> Result<Self, SealError> {
        let mut bytes = [0_u8; 32];
        hex::decode_to_slice(sign(client, &format!("{label}\n{session}")), &mut bytes).map_err(|_| SealError::Make)?;
        let key = UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| SealError::Make)?;
        bytes.fill(0);
        Ok(Self(LessSafeKey::new(key)))
    }
}

/// The key of requests from the browser known by `client` in `session`.
///
/// # Errors
/// [`SealError::Make`], not reachable with a client key.
pub fn request_key(client: &str, session: &str) -> Result<Key, SealError> {
    Key::derive(client, "manga-lens v5 seal request", session)
}

/// The key of the app's replies to that browser in `session`.
///
/// # Errors
/// [`SealError::Make`], not reachable with a client key.
pub fn reply_key(client: &str, session: &str) -> Result<Key, SealError> {
    Key::derive(client, "manga-lens v5 seal reply", session)
}

#[must_use]
pub fn request_aad(method: &str, path: &str, session: &str) -> String {
    format!("{method}\n{path}\n{session}")
}

#[must_use]
pub fn reply_aad(tag: &str, status: u16) -> String {
    format!("reply\n{tag}\n{status}")
}

/// Encrypts `plain` under `key` with `aad` and a fresh random nonce.
///
/// # Errors
/// The system random source failed, or [`SealError::Make`].
pub fn seal(key: &Key, aad: &str, plain: &[u8]) -> Result<Vec<u8>, SealError> {
    let mut nonce = [0_u8; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).map_err(|_| SealError::Random)?;
    seal_with(key, nonce, aad, plain)
}

/// [`seal`] with a given nonce. Only [`seal`] and the shared test vectors
/// call it: a nonce must never repeat under one key.
fn seal_with(key: &Key, nonce: [u8; NONCE_LEN], aad: &str, plain: &[u8]) -> Result<Vec<u8>, SealError> {
    let mut body = Vec::with_capacity(plain.len() + OVERHEAD);
    body.extend_from_slice(plain);
    key.0.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(aad.as_bytes()), &mut body).map_err(|_| SealError::Make)?;
    let mut packet = Vec::with_capacity(body.len() + NONCE_LEN);
    packet.extend_from_slice(&nonce);
    packet.append(&mut body);
    Ok(packet)
}

/// Decrypts a packet made by [`seal`] under `key` with `aad`.
///
/// # Errors
/// [`SealError::Open`] for any packet that does not open.
pub fn open(key: &Key, aad: &str, packet: &[u8]) -> Result<Vec<u8>, SealError> {
    let (Some(nonce), Some(body)) = (packet.get(..NONCE_LEN), packet.get(NONCE_LEN..)) else { return Err(SealError::Open) };
    if body.len() < OVERHEAD - NONCE_LEN {
        return Err(SealError::Open);
    }
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| SealError::Open)?;
    let mut body = body.to_vec();
    let length = key.0.open_in_place(nonce, Aad::from(aad.as_bytes()), &mut body).map_err(|_| SealError::Open)?.len();
    body.truncate(length);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::client_of;

    fn client() -> String {
        client_of(&"1".repeat(64))
    }

    const NONCE: [u8; NONCE_LEN] = [7; NONCE_LEN];

    /// The same packets as `tests/extension.test.mjs` (`WebCrypto`) and as an
    /// independent AES-GCM implementation (Node `crypto`, which is OpenSSL).
    #[test]
    fn packets_match_the_extension() {
        let key = request_key(&client(), "s1").unwrap();
        let packet = seal_with(&key, NONCE, &request_aad("POST", "/v5/jobs", "s1"), b"{\"image\":\"x\"}").unwrap();
        assert_eq!(hex::encode(&packet), "07070707070707070707070764a48041f8a1ea8220f31d7a44234b5006966378d91038e3ee99d2a1f7");
        let reply = seal_with(&reply_key(&client(), "s1").unwrap(), NONCE, &reply_aad("t", 202), b"{}").unwrap();
        assert_eq!(hex::encode(&reply), "0707070707070707070707071b56362314be550f912191c72d77fb83dbd5");
    }

    #[test]
    fn a_packet_opens_only_with_its_key_and_associated_data() {
        let key = request_key(&client(), "s1").unwrap();
        let aad = request_aad("POST", "/v5/jobs", "s1");
        let packet = seal(&key, &aad, b"page").unwrap();
        assert_eq!(packet.len(), 4 + OVERHEAD);
        assert_eq!(open(&key, &aad, &packet).unwrap(), b"page");
        assert_ne!(seal(&key, &aad, b"page").unwrap(), packet, "a fresh nonce every time");

        assert_eq!(open(&reply_key(&client(), "s1").unwrap(), &aad, &packet), Err(SealError::Open), "the other direction");
        assert_eq!(open(&request_key(&client(), "s2").unwrap(), &aad, &packet), Err(SealError::Open), "another session");
        assert_eq!(open(&request_key(&client_of(&"2".repeat(64)), "s1").unwrap(), &aad, &packet), Err(SealError::Open), "another browser");
        for other in [request_aad("PUT", "/v5/jobs", "s1"), request_aad("POST", "/v5/preferences", "s1"), request_aad("POST", "/v5/jobs", "s2")] {
            assert_eq!(open(&key, &other, &packet), Err(SealError::Open), "{other}");
        }
        let reply = seal(&reply_key(&client(), "s1").unwrap(), &reply_aad("t", 200), b"{}").unwrap();
        assert_eq!(open(&reply_key(&client(), "s1").unwrap(), &reply_aad("t", 403), &reply), Err(SealError::Open), "another status");
        assert_eq!(open(&reply_key(&client(), "s1").unwrap(), &reply_aad("u", 200), &reply), Err(SealError::Open), "another request");
        for place in [0, NONCE_LEN, packet.len() - 1] {
            let mut changed = packet.clone();
            changed[place] ^= 1;
            assert_eq!(open(&key, &aad, &changed), Err(SealError::Open), "byte {place}");
        }
        for short in [&packet[..0], &packet[..NONCE_LEN], &packet[..OVERHEAD - 1]] {
            assert_eq!(open(&key, &aad, short), Err(SealError::Open));
        }
        assert_eq!(open(&key, &aad, &seal(&key, &aad, b"").unwrap()).unwrap(), b"", "an empty body");
    }
}
