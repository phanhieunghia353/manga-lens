//! The operating system, from the window's point of view: folders, browsers,
//! the clipboard, the file dialog, and the one lock that keeps a second copy of
//! the app away from the same installation.

use manga_lens_core::i18n::Msg;
use manga_lens_core::text::{Text, arg, say};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// A browser the extension supports, in the order of the window's choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Browser {
    Chrome,
    Edge,
    Brave,
    Firefox,
}

impl Browser {
    pub const ALL: [Self; 4] = [Self::Chrome, Self::Edge, Self::Brave, Self::Firefox];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Chrome => "Chrome",
            Self::Edge => "Edge",
            Self::Brave => "Brave",
            Self::Firefox => "Firefox",
        }
    }

    /// The browser's program where its installer puts it: for all users under
    /// `Program Files`, or for this user under `LocalAppData`. Never a bare
    /// program name, which Windows may look up in the current folder first,
    /// where a planted `msedge.exe` would run instead.
    fn installed(self) -> Option<PathBuf> {
        let relative = match self {
            Self::Chrome => r"Google\Chrome\Application\chrome.exe",
            Self::Edge => r"Microsoft\Edge\Application\msedge.exe",
            Self::Brave => r"BraveSoftware\Brave-Browser\Application\brave.exe",
            Self::Firefox => r"Mozilla Firefox\firefox.exe",
        };
        ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            // A drive folder, never a share or another namespace.
            .filter(|base| base.is_absolute() && matches!(base.components().next(), Some(std::path::Component::Prefix(prefix)) if matches!(prefix.kind(), std::path::Prefix::Disk(_))))
            .map(|base| base.join(relative))
            .find(|program| program.is_file())
    }

    /// The page where unpacked extensions are loaded.
    #[must_use]
    pub const fn extensions_page(self) -> &'static str {
        match self {
            Self::Chrome => "chrome://extensions",
            Self::Edge => "edge://extensions",
            Self::Brave => "brave://extensions",
            Self::Firefox => "about:debugging#/runtime/this-firefox",
        }
    }

    /// The folder (Chromium) or manifest (Firefox) to pick on that page.
    #[must_use]
    pub fn extension(self, root: &Path) -> PathBuf {
        let dist = root.join("dist");
        match self {
            Self::Firefox => dist.join("firefox").join("manifest.json"),
            _ => dist.join("chromium"),
        }
    }

    /// The steps shown under the browser choice.
    #[must_use]
    pub fn steps(self) -> Vec<String> {
        let page = self.extensions_page();
        match self {
            Self::Firefox => vec![
                say(&Text::OpenButtonBelowOpens { page: arg(&page) }),
                say(&Text::ClickLoadTemporaryAddThenChoose),
                say(&Text::OpenComicPageClickTranslateImage),
            ],
            _ => vec![
                say(&Text::OpenTurnDeveloperMode { page: arg(&page) }),
                say(&Text::ClickLoadUnpackedThenChooseExtension),
                say(&Text::OpenComicPageClickTranslateImage2),
            ],
        }
    }

    /// Opens the extensions page in this browser.
    ///
    /// # Errors
    /// The browser is not installed: the message says which address to type.
    pub fn open_extensions_page(self) -> Result<(), Msg> {
        let failed = || Msg::capture(|| say(&Text::CouldNotOpenOpenYourselfType { browser: arg(&self.name()), page: arg(&self.extensions_page()) }));
        let program = self.installed().ok_or_else(failed)?;
        // Safe Rust: the absolute program and one argument, no shell in between;
        // it starts in its own folder, not in whatever folder the app started in.
        let folder = program.parent().map(Path::to_path_buf).ok_or_else(failed)?;
        std::process::Command::new(program).arg(self.extensions_page()).current_dir(folder).spawn().map(drop).map_err(|_| failed())
    }
}

/// Opens a folder or a file with the system.
///
/// # Errors
/// A message naming what could not be opened.
pub fn open(path: &Path) -> Result<(), Msg> {
    manga_lens_sys::shell_open(path).map_err(|_| Msg::capture(|| say(&Text::CouldNotOpen { path: arg(&path.display()) })))
}

/// Puts `text` on the clipboard.
///
/// # Errors
/// The clipboard is held by another program.
pub fn copy(text: &str) -> Result<(), Msg> {
    arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)).map_err(|_| Msg::text(&Text::CouldNotCopyAnotherProgramHolds))
}

/// Asks for a GGUF file. Blocks until the dialog closes. The dialog is modal to
/// `owner`: Windows disables the app window meanwhile, so no second dialog can
/// open on top of it.
#[must_use]
pub fn pick_gguf(owner: &slint::WindowHandle, start: Option<&Path>) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_parent(owner).set_title(say(&Text::ChooseTranslationModelFileGguf)).add_filter("Model GGUF", &["gguf"]);
    if let Some(folder) = start.and_then(Path::parent).filter(|folder| folder.is_dir()) {
        dialog = dialog.set_directory(folder);
    }
    dialog.pick_file()
}

/// A message box for errors that happen before the window exists.
pub fn alert(text: &str) {
    rfd::MessageDialog::new().set_title("Manga Lens").set_description(text).set_level(rfd::MessageLevel::Error).show();
}

/// Held for the whole run: a second copy of the app in the same installation
/// would fight over the same workers, ports and files.
#[derive(Debug)]
pub struct Instance {
    _file: File,
}

/// Why this copy of the app could not claim the single-instance lock.
#[derive(Debug)]
pub enum InstanceError {
    /// Another copy of Manga Lens (or `Uninstall.exe`) holds the lock file.
    AlreadyOpen,
    /// The `.runtime` folder could not be created.
    Folder(PathBuf, io::Error),
    /// The lock file could not be opened or created.
    Open(PathBuf, io::Error),
    /// Locking the opened file failed for a reason other than contention.
    Lock(PathBuf, io::Error),
}

impl InstanceError {
    /// User-facing explanation formatted in the current interface language.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::AlreadyOpen => say(&Text::MangaLensFolderAlreadyOpenUse),
            Self::Folder(folder, error) => say(&Text::CouldNotCreateDataFolder { folder: arg(&folder.display()), error: arg(&error) }),
            Self::Open(path, error) => say(&Text::CouldNotOpen2 { path: arg(&path.display()), error: arg(&error) }),
            Self::Lock(path, error) => say(&Text::CouldNotLock { path: arg(&path.display()), error: arg(&error) }),
        }
    }
}

/// # Errors
/// [`InstanceError`]: another copy holds the lock, or the lock file cannot be created.
pub fn single_instance(runtime: &Path) -> Result<Instance, InstanceError> {
    std::fs::create_dir_all(runtime).map_err(|error| InstanceError::Folder(runtime.to_path_buf(), error))?;
    let path = runtime.join("app.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| InstanceError::Open(path.clone(), error))?;
    match file.try_lock() {
        Ok(()) => Ok(Instance { _file: file }),
        Err(std::fs::TryLockError::WouldBlock) => Err(InstanceError::AlreadyOpen),
        Err(std::fs::TryLockError::Error(error)) => Err(InstanceError::Lock(path, error)),
    }
}

/// The stable id of this installation, shared with the extension in `/v3/health`.
/// Made once (128 random bits); a file that is not 32 hex digits is replaced.
///
/// # Errors
/// The file cannot be read or written.
pub fn installation_id(runtime: &Path) -> Result<String, Msg> {
    let path = runtime.join("installation-id");
    let valid = |text: &str| text.len() == 32 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    // 32 digits and a line end; a larger file is replaced without being read whole.
    if let Ok(Some(bytes)) = manga_lens_core::fsx::read_limited(&path, 4096)
        && let Ok(text) = std::str::from_utf8(&bytes)
        && valid(text.trim())
    {
        return Ok(text.trim().to_owned());
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    manga_lens_core::fsx::write_atomic(&path, id.as_bytes()).map_err(|error| Msg::capture(|| say(&Text::CouldNotWrite { path: arg(&path.display()), error: arg(&error) })))?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_copy_is_refused_while_the_first_runs() {
        let folder = tempfile::tempdir().unwrap();
        let first = single_instance(folder.path()).unwrap();
        assert!(single_instance(folder.path()).unwrap_err().message().contains("đã mở"));
        drop(first);
        assert!(single_instance(folder.path()).is_ok());
    }

    #[test]
    fn the_installation_id_is_stable_and_repaired_when_broken() {
        let folder = tempfile::tempdir().unwrap();
        let id = installation_id(folder.path()).unwrap();
        assert_eq!(installation_id(folder.path()).unwrap(), id);
        std::fs::write(folder.path().join("installation-id"), "not an id").unwrap();
        assert_ne!(installation_id(folder.path()).unwrap(), "not an id");
    }

    /// `installation_id` replaces an oversized padded file (> 4096 bytes)
    /// with a new valid 32-lowercase-hex id, keeps a valid id with `\r\n`, and
    /// creates a missing file.
    #[test]
    fn installation_id_replaces_oversized_file_and_keeps_newline_trimmed_id() {
        let is_valid_hex32 = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));

        // Missing file -> created.
        let folder = tempfile::tempdir().unwrap();
        let id_path = folder.path().join("installation-id");
        assert!(!id_path.exists());
        let created = installation_id(folder.path()).unwrap();
        assert!(is_valid_hex32(&created));
        assert_eq!(std::fs::read_to_string(&id_path).unwrap(), created);

        // Valid id + "\r\n" -> kept unchanged.
        let valid_id = "0123456789abcdef0123456789abcdef";
        std::fs::write(&id_path, format!("{valid_id}\r\n")).unwrap();
        assert_eq!(installation_id(folder.path()).unwrap(), valid_id);

        // Valid 32-hex id followed by 5000 spaces -> replaced by a new valid 32-hex id.
        let mut padded = valid_id.to_owned();
        padded.extend(std::iter::repeat_n(' ', 5000));
        std::fs::write(&id_path, padded).unwrap();
        let replaced = installation_id(folder.path()).unwrap();
        assert!(is_valid_hex32(&replaced));
        assert_ne!(replaced, valid_id);
        assert_eq!(std::fs::read_to_string(&id_path).unwrap(), replaced);
    }

    #[test]
    fn every_browser_has_its_page_and_folder() {
        let root = Path::new(r"C:\app");
        assert_eq!(Browser::Brave.extensions_page(), "brave://extensions");
        assert_eq!(Browser::Firefox.extension(root), root.join("dist/firefox/manifest.json"));
        assert_eq!(Browser::Edge.extension(root), root.join("dist/chromium"));
        assert!(Browser::ALL.iter().all(|browser| browser.steps().len() == 3));
    }
}
