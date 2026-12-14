//! Pairing a browser extension with the app, and proving each side to the
//! other.
//!
//! Browsers do not say reliably which extension sent a request: Chromium
//! leaves `Origin` out of requests an extension makes with host permissions,
//! and an unpacked extension can copy another's ID. So each installed
//! extension makes its own random secret (256 bits, in its own storage). The
//! app keeps only the secret's SHA-256, the *client key*, in [`FILE`] under
//! `.runtime` (at most [`MAX_PAIRED`], one per browser profile; "Bỏ ghép đôi"
//! forgets all). Every proof is made from a client key, so the file is
//! encrypted for this Windows account (DPAPI, `manga_lens_sys::protect`):
//! another account that can read it learns nothing (the legacy plain
//! `paired-clients.json` is deleted, not carried over).
//!
//! Neither the secret nor the client key travels once a browser is paired,
//! and the browser checks that it talks to this app before sending anything.
//! Everything is HMAC-SHA256 ([`sign`]) with keys derived from the
//! client key, each under its own label:
//! - [`id_of`]: a public name of the client, sent in [`ID_HEADER`].
//! - [`hello_proof`]: the app's answer to a fresh nonce on `GET /v5/hello`,
//!   bound to the session and to the port that answered.
//! - [`request_tag`]: every later request, bound to its method, path and the
//!   app session, in [`AUTH_HEADER`].
//! - the keys that encrypt bodies and answers ([`crate::seal`]).
//!
//! Pairing (`POST /v5/pair/start`, then `/v5/pair/confirm`): the extension
//! sends a fresh client key; the app shows a code in its window only; the
//! user types it into the extension. The extension proves first that it knows
//! the code ([`pair_client_proof`]), and only then does the app prove it
//! ([`pair_app_proof`]), so a program posing as a browser learns nothing about
//! the code from the app. A program posing as the app *does* receive the
//! extension's proof, and with it can try every code offline. The code has
//! [`CODE_LENGTH`] letters of [`CODE_ALPHABET`], 60 bits, far beyond what can
//! be tried while the extension waits for the answer (10 s). Rules:
//! - A paired client never has a request waiting: asking with its key
//!   answers [`Answer::Paired`] and changes nothing. The extension may ask
//!   while its code is being confirmed (a check that started earlier), and
//!   the answer cannot depend on which of the two requests arrives first.
//! - One request at a time, for [`PENDING_FOR`], each with a random 16-hex
//!   request id kept across re-asks of the same request. A second unpaired
//!   client asking while one waits refuses both and holds the conflict until
//!   the user clears it in the app ([`Pairing::deny`]) or restarts the app:
//!   one of them may be another program posing as Manga Lens, and the user
//!   cannot tell which.
//! - Confirming with a different request id while a newer request of the same
//!   client waits answers [`PairingError::OldCode`] without checking the code,
//!   ending the request, or counting a wrong try.
//! - One try per code: a wrong code for the current request ends it. After
//!   [`MAX_WRONG`] wrong codes in a row, pairing stops until the user reopens
//!   it in the app.

use crate::text::{Text, arg, say};
use zeroize::Zeroizing;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::fsx;
use crate::workers::proof::{matches, sign as hmac};

/// The client's public name ([`id_of`]).
pub const ID_HEADER: &str = "x-manga-id";
/// A fresh 64-hex nonce from the extension (`/v5/hello`, `/v5/pair/confirm`).
pub const NONCE_HEADER: &str = "x-manga-nonce";
/// [`request_tag`] of a request.
pub const AUTH_HEADER: &str = "x-manga-auth";
/// The client key a new browser asks to pair with (`/v5/pair/*` only).
pub const KEY_HEADER: &str = "x-manga-key";
/// [`pair_client_proof`] on `/v5/pair/confirm`.
pub const PAIR_PROOF_HEADER: &str = "x-manga-pair-proof";
/// The waiting request's 16-hex id on `/v5/pair/confirm`.
pub const PAIR_REQUEST_HEADER: &str = "x-manga-pair-request";
pub const PENDING_FOR: Duration = Duration::from_secs(120);
pub const MAX_PAIRED: usize = 16;
/// Wrong codes in a row before pairing stops until the user reopens it.
pub const MAX_WRONG: u8 = 3;
/// The paired clients, DPAPI-encrypted, in `.runtime`.
pub const FILE: &str = "paired-clients.bin";
/// Legacy plain-text paired-clients file, deleted at start.
const OLD_FILE: &str = "paired-clients.json";
/// Mixed into the DPAPI encryption, so no other program's data opens as this.
const ENTROPY: &[u8] = b"manga-lens paired-clients v1";
const FILE_LIMIT: u64 = 64 * 1024;
/// The letters of a pairing code: 32 that are hard to mix up (no `0 1 I O`),
/// so each is exactly 5 bits.
pub const CODE_ALPHABET: &str = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
/// Letters in a pairing code: 60 bits.
pub const CODE_LENGTH: usize = 12;

const ID_LABEL: &str = "manga-lens v4 id";
const APP_LABEL: &str = "manga-lens v4 app";
const REQUEST_LABEL: &str = "manga-lens v4 request";

/// Lowercase hex HMAC-SHA256 of `message` under `key` (both as UTF-8 text).
#[must_use]
pub fn sign(key: &str, message: &str) -> String {
    hmac(key, message)
}

/// A secret, client key, nonce or proof: 64 lowercase hex digits.
#[must_use]
pub fn is_secret(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A pairing request id: 16 lowercase hex digits.
#[must_use]
pub fn is_request_id(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// What the app keeps: the secret's SHA-256, hex (the client key).
#[must_use]
pub fn client_of(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// The public name of a client key.
#[must_use]
pub fn id_of(client: &str) -> String {
    sign(client, ID_LABEL)
}

/// The app's proof on `GET /v5/hello` for `nonce`, in `session`, from `port`.
#[must_use]
pub fn hello_proof(client: &str, nonce: &str, session: &str, port: u16) -> String {
    sign(&sign(client, APP_LABEL), &format!("hello\n{nonce}\n{session}\n{port}"))
}

/// The tag of a request `method path` in `session`.
#[must_use]
pub fn request_tag(client: &str, method: &str, path: &str, session: &str) -> String {
    sign(&sign(client, REQUEST_LABEL), &format!("{method}\n{path}\n{session}"))
}

fn pair_key(client: &str, code: &str) -> String {
    sign(client, &format!("manga-lens v4 pair\n{code}"))
}

/// The extension's proof that it knows `code`.
#[must_use]
pub fn pair_client_proof(client: &str, code: &str, nonce: &str, session: &str) -> String {
    sign(&pair_key(client, code), &format!("client\n{nonce}\n{session}"))
}

/// The app's proof that it knows `code`, sent only after the extension's.
#[must_use]
pub fn pair_app_proof(client: &str, code: &str, nonce: &str, session: &str) -> String {
    sign(&pair_key(client, code), &format!("app\n{nonce}\n{session}"))
}

/// The answer to `POST /v5/pair/start`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The client is paired already: no request, nothing shown.
    Paired,
    /// Waiting: the window shows the code to type into the extension;
    /// `request` identifies this waiting request (16 lowercase hex).
    Pending { request: String },
    /// Another client asked at the same time: both refused.
    Conflict,
    /// Too many wrong codes: the user must reopen pairing in the app.
    Locked,
}

/// What the window shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    /// The code of the request waiting to be typed into the extension.
    pub code: Option<String>,
    /// Two clients asked at once and were refused.
    pub conflict: bool,
    /// The last request ended with a wrong code.
    pub refused: bool,
    /// Pairing stopped after [`MAX_WRONG`] wrong codes.
    pub locked: bool,
    pub paired: usize,
}

#[derive(Debug, Error)]
pub enum PairingError {
    #[error("{}", say(&Text::PairingRequestExpiredJustReplacedOpen))]
    Stale,
    #[error("{}", say(&Text::CodeBelongsOlderRequestTypeCode))]
    OldCode,
    #[error("{}", say(&Text::CodeWrongSoAppEndedRequest))]
    WrongCode,
    #[error("{}", say(&Text::CouldNotSaveListPairedBrowsers { e0: arg(&.0) }))]
    Io(#[from] std::io::Error),
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    clients: Vec<String>,
}

/// A paired browser: its client key and the name it is known by.
#[derive(Clone)]
struct Client {
    key: String,
    id: String,
}

impl Client {
    fn new(key: String) -> Self {
        let id = id_of(&key);
        Self { key, id }
    }
}

struct Pending {
    client: String,
    request: String,
    code: String,
    since: Instant,
}

struct State {
    paired: Vec<Client>,
    pending: Option<Pending>,
    conflict: bool,
    refused: bool,
    wrong: u8,
}

impl State {
    fn expire(&mut self, now: Instant) {
        if self.pending.as_ref().is_some_and(|pending| now.saturating_duration_since(pending.since) >= PENDING_FOR) {
            self.pending = None;
        }
    }

    fn locked(&self) -> bool {
        self.wrong >= MAX_WRONG
    }
}

pub struct Pairing {
    file: PathBuf,
    state: Mutex<State>,
}

/// [`CODE_LENGTH`] letters of [`CODE_ALPHABET`] from the low 60 bits of a
/// UUID v4: 122 bits from the OS random source, its version and variant bits
/// all above bit 60. Shown in the app window only; typed back by the user.
fn code() -> String {
    let random = uuid::Uuid::new_v4().as_u128();
    let letters = CODE_ALPHABET.as_bytes();
    (0..CODE_LENGTH)
        .filter_map(|place| {
            let index = usize::try_from((random >> (5 * place)) & 0x1f).ok()?;
            letters.get(index).map(|&letter| char::from(letter))
        })
        .collect()
}

/// Random 16-lowercase-hex id for one waiting pairing request, from 8 random
/// bytes of a UUID v4 (skipping its version and variant bytes).
fn request_id() -> String {
    let [first, second, third, fourth, fifth, sixth, _, _, _, seventh, eighth, ..] = uuid::Uuid::new_v4().into_bytes();
    hex::encode([first, second, third, fourth, fifth, sixth, seventh, eighth])
}

/// The code as the window shows it: groups of four, `K7QM-4XPA-9RT2`.
#[must_use]
pub fn display_code(code: &str) -> String {
    let letters: Vec<char> = code.chars().collect();
    letters.chunks(4).map(|group| group.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

impl Pairing {
    /// Reads the paired clients from [`FILE`] in `runtime`; a missing file,
    /// or one this account cannot decrypt (damaged, edited, copied from
    /// another account), means none. Deletes the legacy plain-text list:
    /// its keys may have been read.
    #[must_use]
    pub fn load(runtime: &Path) -> Self {
        let old = runtime.join(OLD_FILE);
        match std::fs::remove_file(&old) {
            Ok(()) => tracing::info!("the legacy plain list of paired browsers was deleted; browsers pair again"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(%error, "the legacy plain list of paired browsers could not be deleted"),
        }
        let file = runtime.join(FILE);
        let stored = match fsx::read_limited(&file, FILE_LIMIT) {
            // The decrypted list holds the browsers' keys: wiped once parsed.
            Ok(Some(sealed)) => match manga_lens_sys::unprotect(&sealed, ENTROPY).map(Zeroizing::new).map(|bytes| serde_json::from_slice::<Stored>(&bytes)) {
                Ok(Ok(stored)) => stored,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "the list of paired browsers is not valid; none is paired");
                    Stored::default()
                }
                Err(error) => {
                    tracing::warn!(%error, "the list of paired browsers cannot be decrypted by this account; none is paired");
                    Stored::default()
                }
            },
            Ok(None) => Stored::default(),
            Err(error) => {
                tracing::warn!(%error, "the list of paired browsers cannot be read; none is paired");
                Stored::default()
            }
        };
        let mut keys: Vec<String> = stored.clients.into_iter().filter(|client| is_secret(client)).collect();
        keys.dedup();
        keys.truncate(MAX_PAIRED);
        let paired = keys.into_iter().map(Client::new).collect();
        let state = State { paired, pending: None, conflict: false, refused: false, wrong: 0 };
        Self { file, state: Mutex::new(state) }
    }

    /// Plain bookkeeping, each update complete in one statement.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The client key of the paired browser known as `id`.
    #[must_use]
    pub fn find(&self, id: &str) -> Option<String> {
        self.state().paired.iter().find(|client| matches(&client.id, id)).map(|client| client.key.clone())
    }

    /// `client` is a client key ([`client_of`] a secret).
    #[must_use]
    pub fn is_paired(&self, client: &str) -> bool {
        self.state().paired.iter().any(|paired| matches(&paired.key, client))
    }

    /// `POST /v5/pair/start` with the client key `client`. Under the same
    /// lock as [`Self::confirm`], so a paired client is never asked for a code.
    pub fn ask(&self, client: &str, now: Instant) -> Answer {
        let mut state = self.state();
        // Before anything else: a paired client neither opens a request nor
        // ends another client's, and is not stopped by a lock it did not cause.
        // In constant time: anyone may ask, and a client key is what every
        // proof is made from.
        if state.paired.iter().any(|paired| matches(&paired.key, client)) {
            return Answer::Paired;
        }
        if state.locked() {
            return Answer::Locked;
        }
        if state.conflict {
            return Answer::Conflict;
        }
        state.expire(now);
        match &state.pending {
            Some(pending) if matches(&pending.client, client) => Answer::Pending { request: pending.request.clone() },
            Some(_) => {
                state.pending = None;
                state.conflict = true;
                Answer::Conflict
            }
            None => {
                let request = request_id();
                state.pending = Some(Pending { client: client.to_owned(), request: request.clone(), code: code(), since: now });
                state.refused = false;
                Answer::Pending { request }
            }
        }
    }

    /// `POST /v5/pair/confirm`: `request` names the waiting request, and
    /// `proof` is [`pair_client_proof`] for `nonce` in `session`. On the right
    /// code the client is paired and the app's own proof returned; a wrong
    /// code ends the request, while an older `request` id leaves the newer
    /// request untouched.
    ///
    /// # Errors
    /// [`PairingError::Stale`] when `client` is not the one waiting;
    /// [`PairingError::OldCode`] when `client` is waiting under another
    /// request id; [`PairingError::WrongCode`]; [`PairingError::Io`] when the
    /// list cannot be saved (nothing is paired then).
    pub fn confirm(&self, client: &str, request: &str, nonce: &str, session: &str, proof: &str, now: Instant) -> Result<String, PairingError> {
        let mut state = self.state();
        state.expire(now);
        match &state.pending {
            Some(pending) if matches(&pending.client, client) => {
                if !matches(&pending.request, request) {
                    return Err(PairingError::OldCode);
                }
            }
            _ => return Err(PairingError::Stale),
        }
        let Some(pending) = state.pending.take() else { return Err(PairingError::Stale) };
        if !matches(&pair_client_proof(client, &pending.code, nonce, session), proof) {
            state.refused = true;
            state.wrong = state.wrong.saturating_add(1);
            return Err(PairingError::WrongCode);
        }
        let mut paired = state.paired.clone();
        paired.retain(|known| !matches(&known.key, client));
        paired.insert(0, Client::new(client.to_owned()));
        paired.truncate(MAX_PAIRED);
        self.save(&paired)?;
        state.paired = paired;
        state.wrong = 0;
        state.refused = false;
        Ok(pair_app_proof(client, &pending.code, nonce, session))
    }

    #[must_use]
    pub fn view(&self, now: Instant) -> View {
        let mut state = self.state();
        state.expire(now);
        View {
            code: state.pending.as_ref().map(|pending| pending.code.clone()),
            conflict: state.conflict,
            refused: state.refused,
            locked: state.locked(),
            paired: state.paired.len(),
        }
    }

    /// Refuse the waiting request, clear a notice, and reopen pairing after
    /// too many wrong codes.
    pub fn deny(&self) {
        let mut state = self.state();
        state.pending = None;
        state.conflict = false;
        state.refused = false;
        state.wrong = 0;
    }

    /// Forget every paired browser.
    ///
    /// # Errors
    /// The list cannot be saved; the browsers stay paired then.
    pub fn forget(&self) -> Result<(), PairingError> {
        let mut state = self.state();
        self.save(&[])?;
        state.paired.clear();
        Ok(())
    }

    fn save(&self, paired: &[Client]) -> Result<(), PairingError> {
        let clients = paired.iter().map(|client| client.key.clone()).collect();
        let bytes = Zeroizing::new(serde_json::to_vec(&Stored { clients }).map_err(|error| PairingError::Io(std::io::Error::other(error)))?);
        // Never written in the clear: without the account's key store, nothing is saved.
        let sealed = manga_lens_sys::protect(&bytes, ENTROPY)?;
        fsx::write_atomic(&self.file, &sealed)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairing() -> (tempfile::TempDir, Pairing) {
        let folder = tempfile::tempdir().unwrap();
        let pairing = Pairing::load(folder.path());
        (folder, pairing)
    }

    /// A valid code that is not `code`.
    pub fn wrong(code: &str) -> String {
        let first = if code.starts_with('2') { '3' } else { '2' };
        std::iter::once(first).chain(code.chars().skip(1)).collect()
    }

    fn one() -> String {
        client_of(&"1".repeat(64))
    }

    fn two() -> String {
        client_of(&"2".repeat(64))
    }

    const NONCE: &str = "9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e";

    /// What the user typed: the code the window shows.
    fn shown(pairing: &Pairing, now: Instant) -> String {
        pairing.view(now).code.unwrap()
    }

    #[test]
    fn secrets_are_64_lowercase_hex_and_only_their_hash_is_kept() {
        assert!(is_secret(&"0123456789abcdef".repeat(4)));
        for bad in ["", "abc", &"A".repeat(64), &"g".repeat(64), &"0".repeat(63), &"0".repeat(65)] {
            assert!(!is_secret(bad), "{bad}");
        }
        assert_eq!(client_of("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", "SHA-256 test vector");
        assert!(is_secret(&one()), "a hash has the same shape, so the file can be checked");
    }

    /// The same values as `tests/extension.test.mjs` (computed there with
    /// `WebCrypto`) and as Python's `hmac` module, so the two sides agree.
    #[test]
    fn proofs_match_the_extension() {
        let client = one();
        assert_eq!(client, "3138bb9bc78df27c473ecfd1410f7bd45ebac1f59cf3ff9cfe4db77aab7aedd3");
        assert_eq!(id_of(&client), "3b37e1fe38b6673af55ec21cbc8aecf5af2b6ddb2ed6bd268e957687f524bfbc");
        assert_eq!(hello_proof(&client, NONCE, "s1", 8767), "f6b61e31261a4f6217e52f9b11da4a1d66b2185a9bcd59b5ea359d066887c715");
        assert_eq!(request_tag(&client, "GET", "/v4/health", "s1"), "03f3dd4d1f521aab3daacb02c40f8513589faad179b5c4f5a3350130bcc6e6a3");
        assert_eq!(pair_client_proof(&client, "K7QM4XPA9RT2", NONCE, "s1"), "4203de4c8efb05a1e969c79c134140e13d2a195ce8242427f82c20bebc5a5bd1");
        assert_eq!(pair_app_proof(&client, "K7QM4XPA9RT2", NONCE, "s1"), "21cbbc91920b3c83668ef73463b84f0a4349742540aee2c3d60eb8f9e35c30bd");
    }

    #[test]
    fn every_proof_is_bound_to_what_it_proves() {
        let client = one();
        let hello = hello_proof(&client, NONCE, "s1", 8767);
        assert_ne!(hello, hello_proof(&client, NONCE, "s1", 8768), "another port");
        assert_ne!(hello, hello_proof(&client, NONCE, "s2", 8767), "another session");
        assert_ne!(hello, hello_proof(&two(), NONCE, "s1", 8767), "another client");
        let tag = request_tag(&client, "GET", "/v4/health", "s1");
        assert_ne!(tag, request_tag(&client, "DELETE", "/v4/health", "s1"));
        assert_ne!(tag, request_tag(&client, "GET", "/v4/preferences", "s1"));
        assert_ne!(tag, request_tag(&client, "GET", "/v4/health", "s2"));
        assert_ne!(pair_client_proof(&client, "K7QM4XPA9RT2", NONCE, "s1"), pair_app_proof(&client, "K7QM4XPA9RT2", NONCE, "s1"), "the two sides differ");
        assert_ne!(id_of(&client), client, "the name is not the key");
    }

    /// 60 random bits in letters that are hard to mix up; the window groups them.
    #[test]
    fn codes_are_twelve_letters_of_the_alphabet_and_differ() {
        let codes: Vec<String> = (0..2000).map(|_| code()).collect();
        for code in &codes {
            assert_eq!(code.chars().count(), CODE_LENGTH, "{code}");
            assert!(code.chars().all(|letter| CODE_ALPHABET.contains(letter)), "{code}");
        }
        let mut unique = codes.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), codes.len(), "2000 codes of 60 bits do not repeat");
        // Every letter shows up in every place: nothing is fixed by the UUID layout.
        for place in 0..CODE_LENGTH {
            let seen: std::collections::HashSet<char> = codes.iter().filter_map(|code| code.chars().nth(place)).collect();
            assert_eq!(seen.len(), 32, "place {place}");
        }
        assert_eq!(display_code("K7QM4XPA9RT2"), "K7QM-4XPA-9RT2");
        assert_eq!(CODE_ALPHABET.len(), 32);
        assert!(!CODE_ALPHABET.contains(['0', '1', 'I', 'O']));
    }

    #[test]
    fn the_typed_code_pairs_the_client_and_survives_a_restart() {
        let (folder, pairing) = pairing();
        let now = Instant::now();
        let Answer::Pending { request } = pairing.ask(&one(), now) else {
            panic!("expected Pending");
        };
        let code = shown(&pairing, now);
        assert_eq!(code.chars().count(), CODE_LENGTH);
        assert_eq!(pairing.ask(&one(), now), Answer::Pending { request: request.clone() }, "asking again keeps the request");
        assert_eq!(shown(&pairing, now), code, "and its code");
        assert!(!pairing.is_paired(&one()));

        let proof = pairing.confirm(&one(), &request, NONCE, "s1", &pair_client_proof(&one(), &code, NONCE, "s1"), now).unwrap();
        assert_eq!(proof, pair_app_proof(&one(), &code, NONCE, "s1"));
        assert!(pairing.is_paired(&one()));
        assert_eq!(pairing.find(&id_of(&one())).as_deref(), Some(one().as_str()));
        assert_eq!(pairing.find(&id_of(&two())), None);
        assert_eq!(pairing.view(now), View { paired: 1, ..View::default() });

        // Neither the secret nor the client key is in any file in the clear.
        for entry in std::fs::read_dir(folder.path()).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            for needle in [one(), "1".repeat(64)] {
                assert!(!bytes.windows(needle.len()).any(|window| window == needle.as_bytes()), "{needle} found in a file");
            }
        }
        let again = Pairing::load(folder.path());
        assert!(again.is_paired(&one()), "kept in .runtime");
        assert!(again.find(&id_of(&one())).is_some(), "and found by its name after a restart");
        again.forget().unwrap();
        assert!(!again.is_paired(&one()));
        assert!(!Pairing::load(folder.path()).is_paired(&one()));
    }

    /// If the welcome page asks again while its code is being confirmed, the
    /// window must not show a new code for the client it just paired. Both
    /// orders of the two requests must end the same way.
    #[test]
    fn a_paired_client_is_never_asked_for_a_code() {
        let (_folder, pairing) = pairing();
        let now = Instant::now();
        let Answer::Pending { request } = pairing.ask(&one(), now) else {
            panic!("expected Pending");
        };
        let code = shown(&pairing, now);
        // The earlier check's ask arrives first: the same request, the same code.
        assert_eq!(pairing.ask(&one(), now), Answer::Pending { request: request.clone() });
        assert_eq!(shown(&pairing, now), code);
        pairing.confirm(&one(), &request, NONCE, "s1", &pair_client_proof(&one(), &code, NONCE, "s1"), now).unwrap();
        // Or it arrives after the confirm.
        assert_eq!(pairing.ask(&one(), now), Answer::Paired);
        assert_eq!(pairing.view(now), View { paired: 1, ..View::default() }, "no code, no bar");

        // A paired client asking does not end another client's request,
        assert!(matches!(pairing.ask(&two(), now), Answer::Pending { .. }));
        let other = shown(&pairing, now);
        assert_eq!(pairing.ask(&one(), now), Answer::Paired);
        assert_eq!(pairing.view(now), View { code: Some(other), paired: 1, ..View::default() });
        // nor is it locked out by wrong codes another client typed.
        for _ in 0..MAX_WRONG {
            let Answer::Pending { request: req } = pairing.ask(&two(), now) else {
                panic!("expected Pending");
            };
            let wrong = wrong(&shown(&pairing, now));
            assert!(matches!(pairing.confirm(&two(), &req, NONCE, "s1", &pair_client_proof(&two(), &wrong, NONCE, "s1"), now), Err(PairingError::WrongCode)));
        }
        assert!(pairing.view(now).locked);
        assert_eq!(pairing.ask(&one(), now), Answer::Paired);
        assert_eq!(pairing.ask(&two(), now), Answer::Locked);

        // After Bỏ ghép đôi the client pairs again from the start.
        pairing.deny();
        pairing.forget().unwrap();
        assert!(matches!(pairing.ask(&one(), now), Answer::Pending { .. }));
    }

    #[test]
    fn a_wrong_code_ends_the_request_and_three_stop_pairing() {
        let (_folder, pairing) = pairing();
        let now = Instant::now();
        for round in 1..=MAX_WRONG {
            let Answer::Pending { request } = pairing.ask(&one(), now) else {
                panic!("expected Pending for round {round}");
            };
            let code = shown(&pairing, now);
            assert!(matches!(pairing.confirm(&one(), &request, NONCE, "s1", &pair_client_proof(&one(), &wrong(&code), NONCE, "s1"), now), Err(PairingError::WrongCode)));
            let view = pairing.view(now);
            assert!(view.code.is_none() && view.refused, "one try per code");
            assert!(matches!(pairing.confirm(&one(), &request, NONCE, "s1", &pair_client_proof(&one(), &code, NONCE, "s1"), now), Err(PairingError::Stale)), "the right code is too late");
        }
        assert!(pairing.view(now).locked);
        assert_eq!(pairing.ask(&two(), now), Answer::Locked, "no new request until the user reopens pairing");
        pairing.deny();
        assert!(!pairing.view(now).locked);
        assert!(matches!(pairing.ask(&two(), now), Answer::Pending { .. }));
        assert!(!pairing.is_paired(&one()));
    }

    #[test]
    fn a_proof_for_another_session_or_nonce_is_a_wrong_code() {
        let (_folder, pairing) = pairing();
        let now = Instant::now();
        let Answer::Pending { request } = pairing.ask(&one(), now) else {
            panic!("expected Pending");
        };
        let code = shown(&pairing, now);
        let replayed = pair_client_proof(&one(), &code, NONCE, "s0");
        assert!(matches!(pairing.confirm(&one(), &request, NONCE, "s1", &replayed, now), Err(PairingError::WrongCode)));
    }

    #[test]
    fn two_clients_asking_at_once_are_both_refused() {
        let (_folder, pairing) = pairing();
        let now = Instant::now();
        let Answer::Pending { request } = pairing.ask(&one(), now) else {
            panic!("expected Pending");
        };
        let code = shown(&pairing, now);
        assert_eq!(pairing.ask(&two(), now), Answer::Conflict);
        assert_eq!(pairing.view(now), View { conflict: true, ..View::default() });
        assert!(matches!(pairing.confirm(&one(), &request, NONCE, "s1", &pair_client_proof(&one(), &code, NONCE, "s1"), now), Err(PairingError::Stale)), "the refused request cannot be confirmed");
        assert!(!pairing.is_paired(&one()) && !pairing.is_paired(&two()));
        pairing.deny();
        assert!(!pairing.view(now).conflict);
    }

    #[test]
    fn requests_expire() {
        let (_folder, pairing) = pairing();
        let now = Instant::now();
        let Answer::Pending { request } = pairing.ask(&one(), now) else {
            panic!("expected Pending");
        };
        let code = shown(&pairing, now);
        let later = now + PENDING_FOR;
        assert_eq!(pairing.view(later).code, None, "expired");
        assert!(matches!(pairing.confirm(&one(), &request, NONCE, "s1", &pair_client_proof(&one(), &code, NONCE, "s1"), later), Err(PairingError::Stale)));
        assert!(matches!(pairing.ask(&two(), later), Answer::Pending { .. }), "an expired request does not block a new one");
    }

    fn is_hex16(text: &str) -> bool {
        text.len() == 16 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn conflict_is_sticky_until_deny() {
        let (_folder, pairing) = pairing();
        let now = Instant::now();
        assert!(matches!(pairing.ask(&one(), now), Answer::Pending { .. }));
        assert_eq!(pairing.ask(&two(), now), Answer::Conflict);
        for offset in [Duration::from_secs(60), Duration::from_secs(300)] {
            let t = now + offset;
            assert_eq!(pairing.ask(&one(), t), Answer::Conflict);
            assert_eq!(pairing.ask(&two(), t), Answer::Conflict);
            let view = pairing.view(t);
            assert!(view.conflict);
            assert_eq!(view.code, None);
        }
        pairing.deny();
        assert!(matches!(pairing.ask(&one(), now + Duration::from_secs(300)), Answer::Pending { .. }));
    }

    #[test]
    fn request_id_is_16_hex_stable_on_reask_and_changes_after_expiry_or_deny() {
        let (_folder, pairing) = pairing();
        let now = Instant::now();
        let Answer::Pending { request: id1 } = pairing.ask(&one(), now) else {
            panic!("expected Pending");
        };
        assert!(is_hex16(&id1), "request id must be 16 lowercase hex: {id1}");
        assert_eq!(pairing.ask(&one(), now + Duration::from_secs(10)), Answer::Pending { request: id1.clone() });

        let after_expiry = now + PENDING_FOR;
        let Answer::Pending { request: id2 } = pairing.ask(&one(), after_expiry) else {
            panic!("expected Pending after expiry");
        };
        assert!(is_hex16(&id2), "request id must be 16 lowercase hex: {id2}");
        assert_ne!(id1, id2);

        pairing.deny();
        let Answer::Pending { request: id3 } = pairing.ask(&one(), after_expiry) else {
            panic!("expected Pending after deny");
        };
        assert!(is_hex16(&id3), "request id must be 16 lowercase hex: {id3}");
        assert_ne!(id2, id3);
    }

    #[test]
    fn confirm_with_old_request_id_returns_old_code_without_locking() {
        let (_folder, pairing) = pairing();
        let now = Instant::now();
        let Answer::Pending { request: old_id } = pairing.ask(&one(), now) else {
            panic!("expected Pending");
        };
        let old_code = shown(&pairing, now);

        let later = now + PENDING_FOR;
        let Answer::Pending { request: new_id } = pairing.ask(&one(), later) else {
            panic!("expected Pending for newer request");
        };
        assert_ne!(old_id, new_id);
        let new_code = shown(&pairing, later);

        for _ in 0..MAX_WRONG {
            let err = pairing
                .confirm(&one(), &old_id, NONCE, "s1", &pair_client_proof(&one(), &old_code, NONCE, "s1"), later)
                .unwrap_err();
            assert!(matches!(err, PairingError::OldCode));
            let view = pairing.view(later);
            assert_eq!(view.code.as_deref(), Some(new_code.as_str()));
            assert!(!view.locked);
            assert!(!view.refused);
        }

        pairing
            .confirm(&one(), &new_id, NONCE, "s1", &pair_client_proof(&one(), &new_code, NONCE, "s1"), later)
            .unwrap();
        assert!(pairing.is_paired(&one()));
    }

    #[test]
    fn a_tampered_or_foreign_file_pairs_nothing_and_only_valid_entries_count() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join(FILE);
        let sealed = |json: &str| manga_lens_sys::protect(json.as_bytes(), ENTROPY).unwrap();
        std::fs::write(&file, sealed(&format!(r#"{{"clients":["{}","not a hash","{}"]}}"#, one(), "F".repeat(64)))).unwrap();
        let pairing = Pairing::load(folder.path());
        assert!(pairing.is_paired(&one()));
        assert_eq!(pairing.view(Instant::now()).paired, 1);
        // Sealed for another purpose, edited, or written in the clear: none.
        let foreign = manga_lens_sys::protect(format!(r#"{{"clients":["{}"]}}"#, one()).as_bytes(), b"another program").unwrap();
        let mut edited = std::fs::read(&file).unwrap();
        let last = edited.len() - 1;
        edited[last] ^= 1;
        for bytes in [foreign, edited, format!(r#"{{"clients":["{}"]}}"#, one()).into_bytes(), b"not json".to_vec()] {
            std::fs::write(&file, bytes).unwrap();
            assert_eq!(Pairing::load(folder.path()).view(Instant::now()).paired, 0);
        }
    }

    /// A legacy plain-text list may have been read: it is deleted, and its
    /// browsers pair again.
    #[test]
    fn the_plain_list_of_earlier_versions_is_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let old = folder.path().join(OLD_FILE);
        std::fs::write(&old, format!(r#"{{"clients":["{}"]}}"#, one())).unwrap();
        let pairing = Pairing::load(folder.path());
        assert!(!old.exists());
        assert!(!pairing.is_paired(&one()));
    }
}
