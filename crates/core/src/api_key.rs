//! The user's API key and the one address it may be sent to.
//!
//! - An address is made once, by [`ApiUrl::parse`], into one of two kinds:
//!   [`HttpsUrl`], which may receive the key, or [`LoopbackUrl`] (`http` on
//!   `127.0.0.1` or `[::1]` only), which never does. The canonical string is
//!   what is shown, compared and sent.
//! - The key is kept only in [`FILE`], DPAPI-sealed for this Windows account
//!   together with the address it belongs to ([`store`]). [`load`] gives it
//!   back only for that exact address, path included; any other address, or a
//!   block that does not open, deletes it.
//! - [`ApiKey`] cannot be printed, copied or serialized, and its memory is
//!   wiped when it is dropped.

use crate::i18n::Msg;
use crate::text::{Text, arg, say};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;

use std::sync::{Mutex, PoisonError};

use thiserror::Error;
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::fsx;

/// The sealed key and its address, in `.runtime`.
pub const FILE: &str = "api-key.bin";
/// Mixed into the DPAPI encryption: no other data of this account opens as a key.
const ENTROPY: &[u8] = b"manga-lens api key v1";
const MAX_URL: usize = 2048;
const MAX_KEY: usize = 1024;
const FILE_LIMIT: u64 = 64 * 1024;
/// One read, write or delete of [`FILE`] at a time in this process: a `load`
/// that deletes a key for another address never deletes one `store` just wrote.
static FILE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum UrlError {
    #[error("{}", say(&Text::AddressNotValid))]
    Invalid,
    #[error("{}", say(&Text::AddressLongerThanCharacters))]
    TooLong,
    #[error("{}", say(&Text::AddressContainsSpacesControlCharacters))]
    Characters,
    #[error("{}", say(&Text::AddressMustStartWithHttps))]
    Scheme,
    #[error("{}", say(&Text::HttpWorksOnlyWithAppMachine))]
    Http,
    #[error("{}", say(&Text::AddressMustNotContainUserName))]
    Credentials,
    #[error("{}", say(&Text::AddressMustNotHavePart))]
    Query,
    #[error("{}", say(&Text::AddressHasNoPathExampleV))]
    Path,
    #[error("{}", say(&Text::PortCannotUsed))]
    Port,
}

/// An address that may receive the key: `https` only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpsUrl {
    url: String,
    host: String,
}

/// An app on this machine (`http` on `127.0.0.1` or `[::1]`): it never
/// receives a key, since another account could hold its port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopbackUrl {
    url: String,
    host: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiUrl {
    Https(HttpsUrl),
    Loopback(LoopbackUrl),
}

impl HttpsUrl {
    /// The canonical address: what is shown, compared and sent.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.url
    }

    /// The host in ASCII, for "Text is sent to …".
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }
}

impl LoopbackUrl {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.url
    }

    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }
}

impl ApiUrl {
    /// Checks and canonicalizes an address typed or pasted by the user.
    /// Surrounding spaces are dropped; anything else odd is refused.
    ///
    /// # Errors
    /// The [`UrlError`] naming what is wrong.
    pub fn parse(typed: &str) -> Result<Self, UrlError> {
        let text = typed.trim();
        if text.len() > MAX_URL {
            return Err(UrlError::TooLong);
        }
        // WHATWG parsing silently drops tabs and newlines inside an address:
        // what the user sees must be what is parsed.
        if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(UrlError::Characters);
        }
        let url = Url::parse(text).map_err(|_| UrlError::Invalid)?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(UrlError::Credentials);
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(UrlError::Query);
        }
        if url.path().is_empty() || url.path() == "/" {
            return Err(UrlError::Path);
        }
        if url.port() == Some(0) {
            return Err(UrlError::Port);
        }
        // Percent-encoding can make the canonical form much longer than what was typed.
        if url.as_str().len() > MAX_URL {
            return Err(UrlError::TooLong);
        }
        let host = url.host_str().filter(|host| !host.is_empty()).ok_or(UrlError::Invalid)?.to_owned();
        match url.scheme() {
            "https" => Ok(Self::Https(HttpsUrl { url: url.into(), host })),
            "http" => match url.host() {
                Some(Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST => Ok(Self::Loopback(LoopbackUrl { url: url.into(), host })),
                Some(Host::Ipv6(ip)) if ip == Ipv6Addr::LOCALHOST => Ok(Self::Loopback(LoopbackUrl { url: url.into(), host })),
                _ => Err(UrlError::Http),
            },
            _ => Err(UrlError::Scheme),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Https(url) => url.as_str(),
            Self::Loopback(url) => url.as_str(),
        }
    }

    #[must_use]
    pub fn host(&self) -> &str {
        match self {
            Self::Https(url) => url.host(),
            Self::Loopback(url) => url.host(),
        }
    }
}

#[derive(Debug, Error)]
pub enum KeyError {
    #[error("{}", say(&Text::KeyLettersDigitsSymbolsNoSpaces))]
    Format,
    #[error("{}", say(&Text::SavedKeyBelongedAnotherAddressSo))]
    OtherAddress,
    #[error("{}", say(&Text::SavedKeyCouldNotReadFolder))]
    Unreadable,
    #[error("{}", say(&Text::CouldNotSaveDeleteKey { e0: arg(&.0) }))]
    Io(#[from] std::io::Error),
}

/// The user's API key. No `Debug`, `Display`, `Clone` or `Serialize`: it
/// can only be handed to the request that needs it ([`ApiKey::expose`]).
pub struct ApiKey(Zeroizing<String>);

impl ApiKey {
    /// A key as typed or pasted: surrounding spaces dropped; printable ASCII
    /// only, so it cannot add a header line (`\r\n`).
    ///
    /// # Errors
    /// [`KeyError::Format`].
    pub fn new(typed: &str) -> Result<Self, KeyError> {
        let key = typed.trim();
        if key.is_empty() || key.len() > MAX_KEY || !key.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
            return Err(KeyError::Format);
        }
        Ok(Self(Zeroizing::new(key.to_owned())))
    }

    /// For the `Authorization` header of a request to the address the key belongs to.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// An explicit copy for one request, wiped on drop like the original.
    /// `ApiKey` does not implement `Clone`, so every copy is visible in code.
    #[must_use]
    pub(crate) fn duplicate(&self) -> Self {
        Self(Zeroizing::new(self.0.as_str().to_owned()))
    }
}

// The sealed block is "<canonical address>\n<key>": neither can contain a
// line break (both refuse control characters), so no parser and no hidden
// copy of the key is needed (a JSON parser unescapes into scratch memory
// that is not wiped).

/// Seals `key` with `url` into [`FILE`] in `runtime`, replacing any key saved before.
///
/// # Errors
/// The key store or the file fails.
pub fn store(runtime: &Path, url: &HttpsUrl, key: &ApiKey) -> Result<(), KeyError> {
    let sealed = seal(url, key)?;
    write_sealed(runtime, &sealed)
}

/// Seals the key together with its exact HTTPS address for the current account.
///
/// # Errors
/// DPAPI could not seal the key.
pub fn seal(url: &HttpsUrl, key: &ApiKey) -> Result<Vec<u8>, KeyError> {
    // Sized up front so the buffer holding the key is never reallocated
    // (a reallocation would leave an unwiped copy behind), and wiped on drop.
    let mut plain = Zeroizing::new(Vec::with_capacity(url.as_str().len() + 1 + key.expose().len()));
    plain.extend_from_slice(url.as_str().as_bytes());
    plain.push(b'\n');
    plain.extend_from_slice(key.expose().as_bytes());
    manga_lens_sys::protect(&plain, ENTROPY).map_err(KeyError::Io)
}

/// Atomically writes the DPAPI bytes produced by [`seal`].
///
/// # Errors
/// The key file could not be written.
pub fn write_sealed(runtime: &Path, sealed: &[u8]) -> Result<(), KeyError> {
    let _file = FILE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    fsx::write_atomic(&runtime.join(FILE), sealed)?;
    Ok(())
}

/// The key saved for exactly `url`, or `None` when there is none.
///
/// # Errors
/// [`KeyError::OtherAddress`] or [`KeyError::Unreadable`], after the saved
/// block was deleted; the file cannot be read or deleted.
pub fn load(runtime: &Path, url: &HttpsUrl) -> Result<Option<ApiKey>, KeyError> {
    let file = runtime.join(FILE);
    let _file = FILE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(sealed) = fsx::read_limited(&file, FILE_LIMIT)? else { return Ok(None) };
    let Ok(plain) = manga_lens_sys::unprotect(&sealed, ENTROPY).map(Zeroizing::new) else {
        remove(&file)?;
        return Err(KeyError::Unreadable);
    };
    let Some((stored, key)) = parse(&plain) else {
        remove(&file)?;
        return Err(KeyError::Unreadable);
    };
    if stored != url.as_str().as_bytes() {
        remove(&file)?;
        return Err(KeyError::OtherAddress);
    }
    Ok(Some(key))
}

/// Reads the key in [`FILE`] for `url` without ever deleting or writing the
/// file: the connection check and the window must not remove a key that may
/// belong to a Save in progress. Returns `Ok(None)` when the file is missing,
/// does not open under this account, is damaged, or belongs to another address.
///
/// # Errors
/// The file cannot be read.
pub fn read(runtime: &Path, url: &str) -> Result<Option<ApiKey>, KeyError> {
    let _file = FILE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(sealed) = fsx::read_limited(&runtime.join(FILE), FILE_LIMIT)? else { return Ok(None) };
    let Ok(plain) = manga_lens_sys::unprotect(&sealed, ENTROPY).map(Zeroizing::new) else { return Ok(None) };
    let Some((stored, key)) = parse(&plain) else { return Ok(None) };
    if stored != url.as_bytes() {
        return Ok(None);
    }
    Ok(Some(key))
}

/// Whether [`FILE`] holds a key for `url` (the saved address) that this
/// account can open, without deleting anything: a block that does not open
/// (damaged, or a folder from another account or machine) or belongs to
/// another address counts as no key, so the window never offers to keep it
/// and a Save cannot carry it on. Entering a key replaces it.
///
/// # Errors
/// The file cannot be read.
pub fn saved(runtime: &Path, url: &str) -> Result<bool, KeyError> {
    read(runtime, url).map(|key| key.is_some())
}

/// What [`FILE`] holds for the saved address, read without changing or
/// deleting anything. Unlike [`saved`], a file that could not be read is its
/// own state, never "no key": a key that is briefly locked must not look
/// removed, and "Xóa key" must not report success while it stays on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyStatus {
    /// No key file.
    Absent,
    /// A key for exactly this address that this account can open.
    Present,
    /// A file that was read but cannot be used here (does not open under this
    /// account, damaged, or for another address): it cannot be kept, but
    /// replacing or forgetting it is fine.
    Unusable,
    /// The file could not be read (locked, access denied, too large, not a
    /// file); the reason is shown to the user.
    Unreadable(Msg),
}

impl KeyStatus {
    /// A key file is on disk, usable or not: "Xóa key" has something to delete.
    #[must_use]
    pub const fn on_disk(&self) -> bool {
        matches!(self, Self::Present | Self::Unusable)
    }
}

/// The [`KeyStatus`] of [`FILE`] for `url` (`None`: no saved HTTPS address,
/// so any block there is [`KeyStatus::Unusable`]).
#[must_use]
pub fn status(runtime: &Path, url: Option<&str>) -> KeyStatus {
    let _file = FILE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let sealed = match fsx::read_limited(&runtime.join(FILE), FILE_LIMIT) {
        Ok(Some(sealed)) => sealed,
        Ok(None) => return KeyStatus::Absent,
        // `read_limited` reports a file over the limit as invalid data: a damaged
        // block that can never be used, but can be replaced or removed.
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => return KeyStatus::Unusable,
        Err(error) => {
            return KeyStatus::Unreadable(Msg::capture(|| say(&Text::CouldNotReadSavedKeyFile { error: arg(&error) })));
        }
    };
    let Some(url) = url else { return KeyStatus::Unusable };
    let Ok(plain) = manga_lens_sys::unprotect(&sealed, ENTROPY).map(Zeroizing::new) else { return KeyStatus::Unusable };
    match parse(&plain) {
        Some((stored, _key)) if stored == url.as_bytes() => KeyStatus::Present,
        _ => KeyStatus::Unusable,
    }
}

/// The address and the key in a block that [`seal`] made, or `None`. The key
/// gets the same checks as a typed one: a block written by anything else of
/// this account cannot smuggle a header line in.
fn parse(plain: &[u8]) -> Option<(&[u8], ApiKey)> {
    let split = plain.iter().position(|&byte| byte == b'\n')?;
    let (stored, rest) = plain.split_at(split);
    let text = rest.get(1..).and_then(|bytes| std::str::from_utf8(bytes).ok())?;
    let key = ApiKey::new(text).ok().filter(|key| key.expose().len() == text.len())?;
    Some((stored, key))
}

/// Deletes the saved key, if any.
///
/// # Errors
/// The file exists and cannot be deleted.
pub fn forget(runtime: &Path) -> Result<(), KeyError> {
    let _file = FILE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    remove(&runtime.join(FILE))
}

fn remove(file: &Path) -> Result<(), KeyError> {
    match std::fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(KeyError::Io(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn https(text: &str) -> HttpsUrl {
        match ApiUrl::parse(text).unwrap() {
            ApiUrl::Https(url) => url,
            ApiUrl::Loopback(url) => panic!("{} is not https", url.as_str()),
        }
    }

    #[test]
    fn https_addresses_are_canonical_and_keep_their_path() {
        for (typed, canonical, host) in [
            ("https://api.openai.com/v1/chat/completions", "https://api.openai.com/v1/chat/completions", "api.openai.com"),
            ("  https://OpenRouter.AI/api/v1/chat/completions\n", "https://openrouter.ai/api/v1/chat/completions", "openrouter.ai"),
            ("https://bücher.example/v1/chat/completions", "https://xn--bcher-kva.example/v1/chat/completions", "xn--bcher-kva.example"),
            ("https://api.example.com:8443/v1/chat/completions", "https://api.example.com:8443/v1/chat/completions", "api.example.com"),
            ("https://api.example.com:443/v1/chat/completions", "https://api.example.com/v1/chat/completions", "api.example.com"),
            // What is shown and bound to the key is the canonical form, so none of these can mislead.
            ("https://API.EXAMPLE.COM/v1/chat/completions", "https://api.example.com/v1/chat/completions", "api.example.com"),
            ("https://api%2Eexample.com/v1/chat/completions", "https://api.example.com/v1/chat/completions", "api.example.com"),
            ("https://\u{ff41}\u{ff50}\u{ff49}.example.com/v1/chat/completions", "https://api.example.com/v1/chat/completions", "api.example.com"),
            (r"https://good.example\@evil.example/v1/chat", "https://good.example/@evil.example/v1/chat", "good.example"),
        ] {
            let url = https(typed);
            assert_eq!((url.as_str(), url.host()), (canonical, host), "{typed}");
        }
    }

    #[test]
    fn http_is_only_for_an_app_on_this_machine_and_never_gets_a_key() {
        for (typed, canonical) in [
            ("http://127.0.0.1:11434/v1/chat/completions", "http://127.0.0.1:11434/v1/chat/completions"),
            ("http://[::1]:1234/v1/chat/completions", "http://[::1]:1234/v1/chat/completions"),
            ("http://2130706433:11434/v1/chat/completions", "http://127.0.0.1:11434/v1/chat/completions"),
            ("http://127.1:11434/v1/chat/completions", "http://127.0.0.1:11434/v1/chat/completions"),
            ("http://0x7f.0.0.1:11434/v1/chat/completions", "http://127.0.0.1:11434/v1/chat/completions"),
            ("http://[0:0:0:0:0:0:0:1]:1234/v1/chat/completions", "http://[::1]:1234/v1/chat/completions"),
        ] {
            assert!(matches!(ApiUrl::parse(typed).unwrap(), ApiUrl::Loopback(ref url) if url.as_str() == canonical), "{typed}");
        }
        for typed in [
            "http://localhost:11434/v1/chat/completions",
            "http://127.0.0.2:11434/v1/chat/completions",
            "http://[::ffff:127.0.0.1]:11434/v1/chat/completions",
            "http://192.168.1.5/v1/chat/completions",
            "http://api.openai.com/v1/chat/completions",
        ] {
            assert_eq!(ApiUrl::parse(typed), Err(UrlError::Http), "{typed}");
        }
    }

    #[test]
    fn odd_addresses_are_refused_with_the_reason() {
        for (typed, error) in [
            ("https://user:secret@api.example.com/v1/chat", UrlError::Credentials),
            ("https://user@api.example.com/v1/chat", UrlError::Credentials),
            ("https://api.example.com/v1/chat?key=x", UrlError::Query),
            ("https://api.example.com/v1/chat#x", UrlError::Query),
            ("https://api.example.com", UrlError::Path),
            ("https://api.example.com/", UrlError::Path),
            ("https://api.exa\nmple.com/v1/chat", UrlError::Characters),
            ("https://api.example.com/v1/ chat", UrlError::Characters),
            ("https://api.example.com/v1\t/chat", UrlError::Characters),
            ("ftp://api.example.com/v1/chat", UrlError::Scheme),
            ("file:///C:/key.txt", UrlError::Invalid),
            ("javascript:alert(1)", UrlError::Invalid),
            ("not an address", UrlError::Characters),
            ("api.example.com/v1/chat", UrlError::Invalid),
            ("", UrlError::Invalid),
        ] {
            assert_eq!(ApiUrl::parse(typed), Err(error), "{typed:?}");
        }
        assert_eq!(ApiUrl::parse(&format!("https://api.example.com/{}", "a".repeat(MAX_URL))), Err(UrlError::TooLong));
        // Short as typed, long once percent-encoded.
        let typed = format!("https://a.example/{}", "\u{1f600}".repeat(450));
        assert!(typed.len() <= MAX_URL);
        assert_eq!(ApiUrl::parse(&typed), Err(UrlError::TooLong));
        for port_zero in ["https://api.example.com:0/v1/chat", "http://127.0.0.1:0/v1/chat"] {
            assert_eq!(ApiUrl::parse(port_zero), Err(UrlError::Port), "{port_zero}");
        }
    }

    #[test]
    fn a_key_is_one_header_token() {
        assert_eq!(ApiKey::new("  sk-proj-abc_123.XYZ\n").unwrap().expose(), "sk-proj-abc_123.XYZ");
        for bad in ["", "   ", "sk abc", "sk-abc\r\nX-Evil: 1", "sk-ä", &"k".repeat(MAX_KEY + 1)] {
            assert!(matches!(ApiKey::new(bad), Err(KeyError::Format)), "{bad:?}");
        }
    }

    const KEY: &str = "sk-test-0123456789abcdefghijklmnopqrstuvwxyz";

    #[test]
    fn the_key_comes_back_only_for_its_exact_address() {
        let folder = tempfile::tempdir().unwrap();
        let url = https("https://gateway.example/team-a/v1/chat/completions");
        assert!(load(folder.path(), &url).unwrap().is_none(), "nothing saved yet");
        store(folder.path(), &url, &ApiKey::new(KEY).unwrap()).unwrap();
        let bytes = std::fs::read(folder.path().join(FILE)).unwrap();
        for needle in [KEY, "gateway.example", "team-a"] {
            assert!(!bytes.windows(needle.len()).any(|window| window == needle.as_bytes()), "{needle} in the clear");
        }
        assert_eq!(load(folder.path(), &url).unwrap().unwrap().expose(), KEY);
        assert_eq!(load(folder.path(), &url).unwrap().unwrap().expose(), KEY, "loading does not consume it");
        // A key with characters JSON escapes comes back unchanged.
        let odd = r#"sk-"quoted"back\slash"#;
        store(folder.path(), &url, &ApiKey::new(odd).unwrap()).unwrap();
        assert_eq!(load(folder.path(), &url).unwrap().unwrap().expose(), odd);

        // Same host, another path: possibly another customer of the same gateway.
        let other = https("https://gateway.example/team-b/v1/chat/completions");
        assert!(matches!(load(folder.path(), &other), Err(KeyError::OtherAddress)));
        assert!(!folder.path().join(FILE).exists(), "deleted, not kept for later");
        assert!(load(folder.path(), &url).unwrap().is_none(), "the right address must enter it again too");
    }

    /// `status` tells every state apart and never changes the file; a locked
    /// file is `Unreadable`, never `Absent`.
    #[test]
    fn status_tells_absent_present_unusable_and_unreadable_apart() {
        let folder = tempfile::tempdir().unwrap();
        let url = https("https://api.example.com/v1/chat/completions");
        let other = "https://other.example.com/v1/chat/completions";
        let file = folder.path().join(FILE);
        assert_eq!(status(folder.path(), Some(url.as_str())), KeyStatus::Absent);
        store(folder.path(), &url, &ApiKey::new(KEY).unwrap()).unwrap();
        let bytes = std::fs::read(&file).unwrap();
        assert_eq!(status(folder.path(), Some(url.as_str())), KeyStatus::Present);
        assert_eq!(status(folder.path(), Some(other)), KeyStatus::Unusable);
        assert_eq!(status(folder.path(), None), KeyStatus::Unusable);
        std::fs::write(&file, b"not a sealed block").unwrap();
        assert_eq!(status(folder.path(), Some(url.as_str())), KeyStatus::Unusable);
        assert_eq!(std::fs::read(&file).unwrap(), b"not a sealed block", "status never deletes");
        // A file over the size limit can never be a key: unusable, so removable.
        std::fs::write(&file, vec![b'x'; usize::try_from(FILE_LIMIT).unwrap() + 1]).unwrap();
        assert_eq!(status(folder.path(), Some(url.as_str())), KeyStatus::Unusable);
        std::fs::write(&file, &bytes).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&file).unwrap();
            assert!(matches!(status(folder.path(), Some(url.as_str())), KeyStatus::Unreadable(_)));
            drop(lock);
            assert_eq!(status(folder.path(), Some(url.as_str())), KeyStatus::Present);
        }
        assert!(KeyStatus::Present.on_disk() && KeyStatus::Unusable.on_disk());
        assert!(!KeyStatus::Absent.on_disk() && !KeyStatus::Unreadable(Msg::empty()).on_disk());
    }

    #[test]
    fn a_block_that_does_not_open_is_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let url = https("https://api.example.com/v1/chat/completions");
        let file = folder.path().join(FILE);
        let plain = format!("{}\n{KEY}", url.as_str());
        let foreign = manga_lens_sys::protect(plain.as_bytes(), b"another program").unwrap();
        store(folder.path(), &url, &ApiKey::new(KEY).unwrap()).unwrap();
        let mut edited = std::fs::read(&file).unwrap();
        let last = edited.len() - 1;
        edited[last] ^= 1;
        let sealed = |text: &str| manga_lens_sys::protect(text.as_bytes(), ENTROPY).unwrap();
        // Sealed by this account, but not a key a user could have typed.
        let injected = sealed(&format!("{}\nsk-abc\r\nX-Evil: 1", url.as_str()));
        let spaced = sealed(&format!("{}\n sk-abc ", url.as_str()));
        let empty = sealed(&format!("{}\n", url.as_str()));
        let no_line = sealed(url.as_str());
        for bytes in [foreign, edited, plain.into_bytes(), injected, spaced, empty, no_line] {
            std::fs::write(&file, bytes).unwrap();
            assert!(matches!(load(folder.path(), &url), Err(KeyError::Unreadable)));
            assert!(!file.exists());
        }
    }

    /// What the window shows as "key saved": only a block that opens, for the
    /// saved address. Any other is reported as no key and left in place
    /// (another account may use the same folder); entering a key replaces it.
    #[test]
    fn only_a_key_that_opens_counts_as_saved_and_checking_deletes_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let url = https("https://api.example.com/v1/chat/completions");
        let file = folder.path().join(FILE);
        assert!(!saved(folder.path(), url.as_str()).unwrap(), "nothing saved yet");
        store(folder.path(), &url, &ApiKey::new(KEY).unwrap()).unwrap();
        assert!(saved(folder.path(), url.as_str()).unwrap());
        let sealed_for_this = std::fs::read(&file).unwrap();
        assert!(!saved(folder.path(), "https://api.example.com/v1/other").unwrap(), "a key for another address");
        assert!(!saved(folder.path(), "").unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), sealed_for_this, "checking deletes nothing");
        let mut edited = std::fs::read(&file).unwrap();
        let last = edited.len() - 1;
        edited[last] ^= 1;
        let foreign = manga_lens_sys::protect(format!("{}\n{KEY}", url.as_str()).as_bytes(), b"another program").unwrap();
        let injected = manga_lens_sys::protect(format!("{}\nsk-abc\r\nX-Evil: 1", url.as_str()).as_bytes(), ENTROPY).unwrap();
        for bytes in [edited, foreign, injected, b"not sealed".to_vec()] {
            std::fs::write(&file, &bytes).unwrap();
            assert!(!saved(folder.path(), url.as_str()).unwrap());
            assert_eq!(std::fs::read(&file).unwrap(), bytes, "checking deletes nothing");
        }
        store(folder.path(), &url, &ApiKey::new(KEY).unwrap()).unwrap();
        assert!(saved(folder.path(), url.as_str()).unwrap(), "entering a key replaces the block");
    }

    #[test]
    fn read_returns_the_key_only_for_its_address_without_deleting_anything() {
        let folder = tempfile::tempdir().unwrap();
        let url = https("https://api.example.com/v1/chat/completions");
        let file = folder.path().join(FILE);
        assert!(read(folder.path(), url.as_str()).unwrap().is_none(), "missing file");

        store(folder.path(), &url, &ApiKey::new(KEY).unwrap()).unwrap();
        let sealed = std::fs::read(&file).unwrap();
        let got = read(folder.path(), url.as_str()).unwrap().unwrap();
        assert_eq!(got.expose(), KEY);
        assert_eq!(std::fs::read(&file).unwrap(), sealed);

        assert!(read(folder.path(), "https://api.example.com/v1/other").unwrap().is_none(), "other address");
        assert_eq!(std::fs::read(&file).unwrap(), sealed, "other address leaves the file unchanged");

        let mut damaged = sealed;
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        let foreign = manga_lens_sys::protect(format!("{}\n{KEY}", url.as_str()).as_bytes(), b"another program").unwrap();
        let injected = manga_lens_sys::protect(format!("{}\nsk-abc\r\nX-Evil: 1", url.as_str()).as_bytes(), ENTROPY).unwrap();
        for bytes in [damaged, foreign, injected, b"not sealed".to_vec()] {
            std::fs::write(&file, &bytes).unwrap();
            assert!(read(folder.path(), url.as_str()).unwrap().is_none());
            assert_eq!(std::fs::read(&file).unwrap(), bytes, "damaged block leaves the file unchanged");
        }
    }

    #[test]
    fn forget_deletes_the_key_and_is_idempotent() {
        let folder = tempfile::tempdir().unwrap();
        let url = https("https://api.example.com/v1/chat/completions");
        store(folder.path(), &url, &ApiKey::new(KEY).unwrap()).unwrap();
        assert_eq!(load(folder.path(), &url).unwrap().unwrap().expose(), KEY);
        forget(folder.path()).unwrap();
        assert!(!folder.path().join(FILE).exists());
        forget(folder.path()).unwrap();
    }
}
