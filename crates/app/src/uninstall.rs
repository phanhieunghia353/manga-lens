//! Uninstall.exe: removes this portable copy of Manga Lens after checking:
//! - the folder is this program's own, and holds only what the ZIP put there;
//! - no junction or symbolic link anywhere inside or above it;
//! - Manga Lens is closed (its lock file is free).
//!
//! Deletion runs here, holding the app's lock so the app cannot start, and
//! never follows a link (a link that appears after the check is deleted
//! itself, not its target). `MangaLens.exe` goes first. A running program
//! cannot delete itself, so PowerShell from System32 then waits for this
//! process to end and deletes three named files and the empty folder, nothing
//! recursively. A mark file lets an interrupted uninstall be finished by
//! running Uninstall.exe again. The folder reaches PowerShell in an
//! environment variable, never in its command line. `--validate` only checks.
//! Messages follow the app's interface language (`app/.runtime/preferences-v2.json`, or legacy `preferences.json`).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use manga_lens_core::text::{Text, arg, say};
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use manga_lens_core::i18n;
use manga_lens_core::preferences::{self, Interface, Preferences, Store};
use slint::ComponentHandle as _;

/// Written before anything is deleted, deleted last: an uninstall that stopped
/// half way is still recognised as this program's folder.
const MARK: &str = "uninstall-in-progress";
const MANIFEST: &str = "portable-manifest.json";
/// Largest `portable-manifest.json` read; the real one is far smaller.
const MANIFEST_LIMIT: u64 = 64 * 1024;
const SELF: &str = "Uninstall.exe";

/// What the ZIP puts next to Uninstall.exe, the mark, and files Explorer may add.
const ALLOWED: [&str; 10] = ["app", "runtimes", "MangaLens.exe", SELF, MANIFEST, "FILES-SHA256SUMS.txt", "START-HERE.html", MARK, "desktop.ini", "Thumbs.db"];

/// Explorer writes its files in any case (`Desktop.ini`, `THUMBS.DB`); the
/// ZIP's names must match exactly, so a case-sensitive folder cannot hold a
/// `Runtimes` that the deletion would miss.
const EXPLORER: [&str; 2] = ["desktop.ini", "Thumbs.db"];

fn allowed(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| ALLOWED.iter().any(|allowed| if EXPLORER.contains(allowed) { name.eq_ignore_ascii_case(allowed) } else { name == *allowed }))
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn linked() -> String {
    say(&Text::FolderContainsLinkJunctionSymlinkNot)
}

fn at_drive_root() -> String {
    say(&Text::MangaLensSitsAtRootDrive)
}

fn app_open() -> String {
    say(&Text::MangaLensOpenCloseAppThen)
}

fn lock_path(home: &Path) -> PathBuf {
    home.join("app").join(".runtime").join("app.lock")
}

/// The app's lock (as `os::single_instance` takes it), held while it lives.
fn take_lock(path: &Path, create: bool) -> Result<File, String> {
    let cannot = |error: &dyn std::fmt::Display| {
        say(&Text::CouldNotCheckWhetherMangaLens { path: arg(&path.display()), error: arg(&error) })
    };
    let file = File::options().create(create).truncate(false).write(true).open(path).map_err(|error| cannot(&error))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(app_open()),
        Err(std::fs::TryLockError::Error(error)) => Err(cannot(&error)),
    }
}

/// Every check before anything is deleted. Writes nothing. `probe_lock`
/// also tries the app's lock (taken and released at once), to say early that
/// the app is open; `--validate` leaves it alone.
fn check(home: &Path, probe_lock: bool) -> Result<(), String> {
    check_with(home, probe_lock, &|| false)
}

/// `check`, stopping early (with an empty reason) once `cancelled` says so:
/// the user closed the window while the folder was being walked.
fn check_with(home: &Path, probe_lock: bool, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    if home.parent().is_none() {
        return Err(at_drive_root());
    }
    // The real manifest is a few hundred bytes; a larger file is not ours.
    let manifest = manga_lens_core::fsx::read_limited(&home.join(MANIFEST), MANIFEST_LIMIT)
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(manga_lens_core::fsx::strip_bom(&bytes)).ok());
    let field = |manifest: &serde_json::Value, key: &str| manifest.get(key).and_then(serde_json::Value::as_str).map(str::to_owned);
    let ours = manifest.is_some_and(|manifest| field(&manifest, "product").as_deref() == Some("manga-lens") && field(&manifest, "platform").as_deref() == Some("windows-x64"))
        && ((home.join("MangaLens.exe").is_file() && home.join("app").join("reader").is_dir()) || home.join(MARK).is_file());
    if !ours {
        return Err(say(&Text::FolderDoesNotLookLikePortable));
    }
    top_level(home)?;
    for ancestor in home.ancestors() {
        // A folder above that cannot be read is not "no link there".
        let metadata = std::fs::symlink_metadata(ancestor).map_err(|error| {
            say(&Text::CouldNotReadFolderNothingDeleted { folder: arg(&ancestor.display()), error: arg(&error) })
        })?;
        if is_link(&metadata) {
            return Err(linked());
        }
    }
    let mut pending = vec![home.to_path_buf()];
    while let Some(folder) = pending.pop() {
        if cancelled() {
            return Err(String::new());
        }
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            // A listed folder gone since (the app tidies `.runtime/save-aside`); the root never is.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && folder != home => continue,
            Err(error) => return Err(error.to_string()),
        };
        for entry in entries {
            let path = entry.map_err(|error| error.to_string())?.path();
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                // Gone since it was listed (Explorer's cache files come and go).
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
            };
            if is_link(&metadata) {
                return Err(linked());
            }
            if metadata.is_dir() {
                pending.push(path);
            }
        }
    }
    if probe_lock {
        probe_app(home)?;
    }
    Ok(())
}

/// Whether the app is closed: its lock is taken and released at once (the
/// deletion takes it again and keeps it). No lock file: it never ran here.
fn probe_app(home: &Path) -> Result<(), String> {
    let lock = lock_path(home);
    match std::fs::symlink_metadata(&lock) {
        Ok(_) => drop(take_lock(&lock, false)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(say(&Text::CouldNotCheckWhetherMangaLens { path: arg(&lock.display()), error: arg(&error) }));
        }
    }
    Ok(())
}

/// What sits next to Uninstall.exe: only names the ZIP or Explorer put
/// there, `app` and `runtimes` as folders and the rest as files, no link, and
/// no two entries that differ only in case (a case-sensitive folder). Read only.
fn top_level(home: &Path) -> Result<(), String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(home).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let metadata = match std::fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            // Gone since it was listed (Explorer's cache files come and go).
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        let folder = name == "app" || name == "runtimes";
        if !allowed(&name) || is_link(&metadata) || folder != metadata.is_dir() {
            return Err(foreign(&name));
        }
        names.push(name);
    }
    match same_but_case(&names) {
        Some(name) => Err(foreign(name)),
        None => Ok(()),
    }
}

/// The second of two names that differ only in case, if any.
fn same_but_case(names: &[std::ffi::OsString]) -> Option<&OsStr> {
    names.iter().enumerate().find_map(|(i, name)| {
        let lower = name.to_string_lossy().to_ascii_lowercase();
        names.iter().take(i).any(|before| before.to_string_lossy().to_ascii_lowercase() == lower).then_some(name.as_os_str())
    })
}

fn foreign(name: &OsStr) -> String {
    say(&Text::FolderHoldsDataNotPartManga { name: arg(&name.to_string_lossy()) })
}

/// Files the ZIP or Explorer put at the top, deleted here (never folders).
const EXTRA: [&str; 4] = ["FILES-SHA256SUMS.txt", "START-HERE.html", "desktop.ini", "Thumbs.db"];

/// Whether `name`, listed among `names`, is the entry the app and this
/// program use as `kept`. Windows names ignore case, so a lone `.Runtime` is
/// it; in a case-sensitive folder holding several, only the exact name is
/// (the others are deleted like any other entry).
fn the_one(name: &OsStr, names: &[std::ffi::OsString], kept: &str) -> bool {
    let alike = names.iter().filter(|other| named(other, &[kept])).count();
    if alike > 1 { name == kept } else { named(name, &[kept]) }
}

fn named(name: &OsStr, names: &[&str]) -> bool {
    name.to_str().is_some_and(|name| names.iter().any(|known| name.eq_ignore_ascii_case(known)))
}

fn failed(path: &Path, error: &std::io::Error) -> String {
    say(&Text::CouldNotDeleteCloseProgramUsing { path: arg(&path.display()), error: arg(&error) })
}

/// Deletes one entry without following links: a link (junction or symbolic
/// link, even one made after the check) is removed itself, never its target.
fn delete(path: &Path) -> Result<(), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(failed(path, &error)),
    };
    let directory = {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
            metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
        }
        #[cfg(not(windows))]
        {
            metadata.is_dir()
        }
    };
    let link = is_link(&metadata);
    let remove = || {
        if link {
            // RemoveDirectory / DeleteFile on the link itself.
            if directory { std::fs::remove_dir(path) } else { std::fs::remove_file(path) }
        } else if directory {
            // std's remove_dir_all does not follow links found inside.
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        }
    };
    let result = match remove() {
        // A read-only file stops DeleteFile (and std's removal off NTFS, a
        // FAT32 or exFAT stick): the attribute goes, then the removal once more.
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied && !link && clear_read_only(path) => remove(),
        result => result,
    };
    match result {
        // Gone meanwhile: nothing left to delete.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result.map_err(|error| failed(path, &error)),
    }
}

/// Clears the read-only attribute of every file at or under `path`, never
/// entering a link. True when one was cleared. Best effort: what cannot be
/// read or changed stays, and the removal then says what stopped it.
fn clear_read_only(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if is_link(&metadata) {
        return false;
    }
    if metadata.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else {
            return false;
        };
        // Every entry, not only up to the first cleared.
        return entries.flatten().fold(false, |cleared, entry| clear_read_only(&entry.path()) | cleared);
    }
    let mut permissions = metadata.permissions();
    if !permissions.readonly() {
        return false;
    }
    #[cfg(windows)]
    {
        #[expect(clippy::permissions_set_readonly_false, reason = "Windows: clears the read-only attribute of a file about to be deleted")]
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions).is_ok()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// The right to uninstall: an exclusive lock on the mark, taken before the
/// question is asked and before anything is created, held until this process
/// ends (the last step waits for that). A second Uninstall.exe stops at once.
/// The mark is opened, never written: an existing one (even a hard link to
/// another file) keeps its content. Opened for this run alone: no other
/// process holds a handle to it meanwhile, so none is left with a mark that
/// `release` deleted.
struct Claim {
    file: File,
    path: PathBuf,
    created: bool,
}

impl Claim {
    /// `Err(None)`: another uninstall holds it (its window is up, so this one
    /// leaves quietly); `Err(Some(reason))`: the mark could not be used.
    fn take(home: &Path) -> Result<Self, Option<String>> {
        let path = home.join(MARK);
        let (file, created) = match alone().create_new(true).open(&path) {
            Ok(file) => (file, true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => match alone().open(&path) {
                Ok(file) => (file, false),
                Err(error) if held_elsewhere(&error) => return Err(None),
                Err(error) => return Err(Some(failed(&path, &error))),
            },
            Err(error) => return Err(Some(failed(&path, &error))),
        };
        match file.try_lock() {
            Ok(()) => Ok(Self { file, path, created }),
            Err(std::fs::TryLockError::WouldBlock) => Err(None),
            Err(std::fs::TryLockError::Error(error)) => Err(Some(failed(&path, &error))),
        }
    }

    /// Whether another Uninstall.exe holds the claim, without creating anything.
    fn busy(home: &Path) -> bool {
        match alone().open(home.join(MARK)) {
            Ok(file) => matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            Err(error) => held_elsewhere(&error),
        }
    }

    /// Nothing was deleted: a mark this run made goes again, deleted while
    /// still locked (so no other run can take it meanwhile), and an app that
    /// stays installed keeps no trace of the attempt.
    fn release(self) {
        if self.created {
            // Best effort: a leftover mark is harmless (the next run reuses it).
            std::fs::remove_file(&self.path).ok();
        }
        drop(self.file);
    }
}

/// How the mark is opened: read and write, shared with no other process but
/// for deleting (`release` deletes it by name while the handle is open).
fn alone() -> std::fs::OpenOptions {
    let mut options = File::options();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_DELETE: u32 = 0x4;
        options.share_mode(FILE_SHARE_DELETE);
    }
    options
}

/// Another process has the mark open (`alone`): its claim, or a moment's
/// look by another Uninstall.exe.
fn held_elsewhere(error: &std::io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    cfg!(windows) && error.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
}

/// Everything but this program, the manifest and the mark, while holding the
/// app's lock: `MangaLens.exe` first, the lock file last. Only names the ZIP
/// puts here are deleted at the top; anything else stops the deletion before
/// it starts, or is left for the last step to refuse.
fn delete_contents(home: &Path, _claim: &Claim) -> Result<(), String> {
    top_level(home)?;
    let lock_file = lock_path(home);
    let runtime = home.join("app").join(".runtime");
    std::fs::create_dir_all(&runtime).map_err(|error| failed(&runtime, &error))?;
    let held = take_lock(&lock_file, true)?;
    delete(&home.join("MangaLens.exe"))?;
    delete(&home.join("runtimes"))?;
    for (folder, kept) in [(home.join("app"), ".runtime"), (runtime.clone(), "app.lock")] {
        let entries = std::fs::read_dir(&folder).map_err(|error| failed(&folder, &error))?.collect::<Result<Vec<_>, _>>().map_err(|error| failed(&folder, &error))?;
        let names: Vec<_> = entries.iter().map(std::fs::DirEntry::file_name).collect();
        for entry in &entries {
            if !the_one(&entry.file_name(), &names, kept) {
                delete(&entry.path())?;
            }
        }
    }
    for entry in std::fs::read_dir(home).map_err(|error| failed(home, &error))? {
        let entry = entry.map_err(|error| failed(home, &error))?;
        let path = entry.path();
        if allowed(&entry.file_name()) && named(&entry.file_name(), &EXTRA) && std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            delete(&path)?;
        }
    }
    // The app cannot start any more: MangaLens.exe is gone.
    drop(held);
    delete(&lock_file)?;
    for folder in [runtime, home.join("app")] {
        std::fs::remove_dir(&folder).map_err(|error| failed(&folder, &error))?;
    }
    Ok(())
}

fn powershell() -> PathBuf {
    std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// Said when the last step cannot run (PowerShell restricted or not answering): only small files are left.
fn finish_by_hand(home: &Path) -> String {
    say(&Text::MainPartMangaLensRemovedPowershell { folder: arg(&home.display()) })
}

/// The last step, outside the folder, once this program has ended: it checks
/// that only this program, the manifest, the mark and Explorer's files are
/// left, deletes them (this program first, the mark last), then the folder
/// if empty. Nothing recursive; nothing
/// deleted if this program is still running after 30 s or anything else is
/// there (Uninstall.exe stays, to run again). Fixed text: the folder, the
/// process id and the messages (in the interface language) arrive in
/// environment variables.
const REMOVE: &str = r"$ErrorActionPreference = 'Stop'
# Under a restricted language mode nothing runs and no ready is said:
# Uninstall.exe then ends with what to delete by hand.
if ($ExecutionContext.SessionState.LanguageMode -ne 'FullLanguage') { exit 3 }
[Console]::Out.WriteLine('ready')
[Console]::Out.Flush()
# Nothing happens until Uninstall.exe has deleted the main part and says go;
# anything else (it stopped, failed or closed the pipe) ends here quietly.
if ([Console]::In.ReadLine() -ne 'go') { exit 0 }
$selfGone = $false
function Say([string]$text) {
    try { Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.MessageBox]::Show($text, 'Manga Lens') | Out-Null } catch {}
}
try {
    $root = $env:MANGA_LENS_REMOVE
    $owner = Get-Process -Id ([int]$env:MANGA_LENS_WAIT) -ErrorAction SilentlyContinue
    if ($owner -and -not $owner.WaitForExit(30000)) { throw $env:MANGA_LENS_STILL_OPEN }
    Set-Location -LiteralPath (Split-Path -Parent $root)
    # Uninstall.exe first: if it cannot go yet, everything needed to run it again stays.
    $names = @('Uninstall.exe', 'desktop.ini', 'Thumbs.db', 'portable-manifest.json', 'uninstall-in-progress')
    # The ZIP's names exactly; Explorer's in any case.
    function Known([string]$leaf) { ($names -ccontains $leaf) -or (@('desktop.ini', 'Thumbs.db') -contains $leaf) }
    # Listed once: what is checked is exactly what is deleted, by its name on
    # disk, in the order of $names (case ignored). Anything that appears later
    # stays, and the folder is then kept.
    $entries = @([IO.Directory]::GetFileSystemEntries($root))
    foreach ($item in $entries) {
        $leaf = [IO.Path]::GetFileName($item)
        if (-not (Known $leaf) -or [IO.Directory]::Exists($item)) { throw ($env:MANGA_LENS_LEFT + $leaf) }
    }
    $order = @($names | ForEach-Object { $_.ToLowerInvariant() })
    $entries = $entries | Sort-Object { [array]::IndexOf($order, [IO.Path]::GetFileName($_).ToLowerInvariant()) }
    foreach ($path in $entries) {
        # Deleted straight away: a file gone meanwhile (Explorer's cache) is no
        # error, and one that cannot be looked at or deleted stops here, with
        # what comes after it (the mark last) still there.
        try { [IO.File]::Delete($path) }
        catch [UnauthorizedAccessException] {
            # Only a read-only file has its attribute cleared, and only then.
            if (([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReadOnly) -eq 0) { throw }
            [IO.File]::SetAttributes($path, [IO.File]::GetAttributes($path) -bxor [IO.FileAttributes]::ReadOnly)
            [IO.File]::Delete($path)
        }
        if ([IO.Path]::GetFileName($path) -ieq 'Uninstall.exe') { $selfGone = $true }
    }
    [IO.Directory]::Delete($root, $false)
    Say $env:MANGA_LENS_DONE
} catch {
    $text = $env:MANGA_LENS_FAILED + $_.Exception.Message
    if ($selfGone) { $text += $env:MANGA_LENS_BY_HAND }
    Say $text
    exit 1
}
";

/// The last step, started before anything is deleted and held at its door:
/// `go` lets it run once the main part is gone; dropping it without `go`
/// (the deletion stopped) closes its input and it ends quietly.
trait Handover {
    fn go(self: Box<Self>) -> Result<(), String>;
}

#[cfg(windows)]
struct PowerShell {
    // Kept so the process handle lives as long as the handover; never waited
    // for (it waits for this process to end) and never killed once ready.
    _process: std::process::Child,
    input: std::process::ChildStdin,
}

#[cfg(windows)]
impl Handover for PowerShell {
    fn go(self: Box<Self>) -> Result<(), String> {
        use std::io::Write as _;
        let Self { _process, mut input } = *self;
        input.write_all(b"go\n").and_then(|()| input.flush()).map_err(|error| error.to_string())
    }
}

/// Longest first line PowerShell may print before it counts as not ready.
const LINE_LIMIT: u64 = 4096;

/// The first line `reader` gives, only when it ends with a newline within
/// [`LINE_LIMIT`] bytes: a longer or unfinished line is no answer.
fn first_line(reader: impl std::io::Read) -> Option<String> {
    use std::io::BufRead as _;
    let mut line = String::new();
    std::io::BufReader::new(reader.take(LINE_LIMIT)).read_line(&mut line).ok()?;
    line.ends_with('\n').then_some(line)
}

fn ready_line(line: &str) -> bool {
    line.trim() == "ready"
}

/// Starts the last step and waits (at most 10 s) for it to say it is ready:
/// PowerShell runs in full language mode and nothing blocked it. None when it
/// cannot: the uninstall then ends with what to delete by hand.
#[cfg(windows)]
fn prepare_last_step(home: &Path) -> Option<Box<dyn Handover>> {
    use base64::Engine as _;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
    let utf16: Vec<u8> = REMOVE.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let parent = home.parent()?;
    let mut process = std::process::Command::new(powershell())
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded])
        .env("MANGA_LENS_REMOVE", home)
        .env("MANGA_LENS_WAIT", std::process::id().to_string())
        .env(
            "MANGA_LENS_DONE",
            say(&Text::MangaLensRemovedNNggufFiles),
        )
        .env("MANGA_LENS_FAILED", say(&Text::NotFullyRemoved))
        .env(
            "MANGA_LENS_STILL_OPEN",
            say(&Text::UninstallExeHadNotEndedAfter),
        )
        .env(
            "MANGA_LENS_BY_HAND",
            say(&Text::NNtheMainPartRemovedFolder),
        )
        .env("MANGA_LENS_LEFT", say(&Text::FolderStillHoldsSomethingNotPart))
        .current_dir(parent)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let (Some(input), Some(output)) = (process.stdin.take(), process.stdout.take()) else {
        process.kill().ok();
        return None;
    };
    let (said, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        said.send(first_line(output)).ok();
    });
    match heard.recv_timeout(LIMIT) {
        Ok(Some(line)) if ready_line(&line) => Some(Box::new(PowerShell { _process: process, input })),
        // Restricted, blocked or silent: not waited for (it may ignore the kill).
        _ => {
            process.kill().ok();
            None
        }
    }
}

#[cfg(not(windows))]
fn prepare_last_step(_home: &Path) -> Option<Box<dyn Handover>> {
    None
}

/// Read-only lookup of saved preferences inside `runtime`: v2 first, legacy
/// otherwise, `None` when neither exists. Never writes or creates a file.
fn read_preferences(runtime: &Path) -> Option<Preferences> {
    preferences::path_in(runtime).is_file().then(|| Store::open(runtime).0.get().preferences)
}

/// The saved interface language, or the default for the system language.
fn interface(chosen: Option<Interface>, windows_language: u16) -> Interface {
    chosen.unwrap_or_else(|| manga_lens_app::view::interface_for_system(windows_language))
}

fn tell(text: &str) {
    rfd::MessageDialog::new().set_title(say(&Text::UninstallMangaLens)).set_description(text).set_level(rfd::MessageLevel::Error).set_buttons(rfd::MessageButtons::Ok).show();
}

/// What the status window shows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Phase {
    heading: String,
    detail: String,
    /// Closing the window cancels (only while nothing is claimed or deleted).
    closable: bool,
}

fn checking() -> Phase {
    Phase {
        heading: say(&Text::CheckingMangaLensFolder),
        detail: say(&Text::NothingDeletedYetCloseWindowCancel),
        closable: true,
    }
}

fn deleting() -> Phase {
    Phase {
        heading: say(&Text::RemovingMangaLens),
        detail: say(&Text::DoNotTurnOffComputerWindow),
        closable: false,
    }
}

fn asking_heading() -> String {
    say(&Text::UninstallMangaLens2)
}

/// Who wins between the window's close button and the step past the point of
/// no return: one atomic change of state, so a close is either honoured
/// (nothing claimed is kept, nothing asked) or refused (the work goes on),
/// never both.
#[derive(Debug, Default)]
struct Gate(std::sync::atomic::AtomicU8);

impl Gate {
    const OPEN: u8 = 0;
    const CANCELLED: u8 = 1;
    const COMMITTED: u8 = 2;

    /// The close button: true when it cancels (before the commit).
    fn cancel(&self) -> bool {
        match self.0.compare_exchange(Self::OPEN, Self::CANCELLED, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => true,
            Err(now) => now == Self::CANCELLED,
        }
    }

    /// The worker, past the claim: true when the work goes on.
    fn commit(&self) -> bool {
        match self.0.compare_exchange(Self::OPEN, Self::COMMITTED, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => true,
            Err(now) => now == Self::COMMITTED,
        }
    }

    fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::CANCELLED
    }
}

/// How it ended: nothing to say, or a message to show once the window is gone.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Removed (the last step says so), or the user said no or closed the window,
    /// or another uninstall's window is already up.
    Quiet,
    Failed(String),
}

/// What `run` does outside the folder: the window, the question and the last
/// step. Real ones in `main`; tests give their own.
struct Hooks<'a> {
    show: &'a dyn Fn(Phase),
    ask: &'a dyn Fn(&str) -> bool,
    prepare: &'a dyn Fn(&Path) -> Option<Box<dyn Handover>>,
}

/// The whole uninstall after `--validate`'s checks: check, claim, ask, start
/// the last step, delete, hand over. Returns the claim to keep until the
/// process ends (the last step waits for that). The gate settles a close of
/// the window against the answer to the question: a close before it cancels,
/// a close after it is refused.
fn run(home: &Path, hooks: &Hooks<'_>, gate: &Gate) -> (Outcome, Option<Held>) {
    (hooks.show)(checking());
    // Another uninstall is at work and its window is up: nothing to add (a
    // message box here would hold this Uninstall.exe and stop its last step).
    if Claim::busy(home) {
        return (Outcome::Quiet, None);
    }
    if let Err(reason) = check_with(home, false, &|| gate.cancelled()) {
        return (if gate.cancelled() { Outcome::Quiet } else { Outcome::Failed(reason) }, None);
    }
    // Claimed before the app's lock is tried and before the question.
    let claim = match Claim::take(home) {
        Ok(claim) => claim,
        // Another uninstall won the race (its window is up), or the window was
        // closed meanwhile: nothing to say.
        Err(None) => return (Outcome::Quiet, None),
        Err(Some(_)) if gate.cancelled() => return (Outcome::Quiet, None),
        Err(Some(reason)) => return (Outcome::Failed(reason), None),
    };
    // Only the app's lock: the folder was walked a moment ago (a full walk
    // takes seconds on 25 000 files).
    if let Err(reason) = probe_app(home) {
        if gate.cancelled() {
            claim.release();
            return (Outcome::Quiet, None);
        }
        return (Outcome::Failed(reason), Some(Held::Untouched(claim)));
    }
    let question = say(&Text::DeleteMangaLensEverythingFolderN { folder: arg(&home.display()) });
    // Up to the answer the close button cancels (at the question it is No);
    // past it a close is refused. A close that came first wins.
    if !(hooks.ask)(&question) || !gate.commit() {
        claim.release();
        return (Outcome::Quiet, None);
    }
    (hooks.show)(deleting());
    // Started and ready before anything is deleted (at most 10 s), or known not to be.
    let handover = (hooks.prepare)(home);
    // No new walk: the deletion takes the app's lock itself (an app opened
    // while the question was up stops it before anything is deleted), checks
    // the top of the folder again, and never follows a link.
    if let Err(reason) = delete_contents(home, &claim) {
        // Not handed over: the last step ends quietly when its input closes.
        drop(handover);
        if home.join("MangaLens.exe").is_file() {
            // Nothing deleted yet: the app stays as it was.
            return (Outcome::Failed(reason), Some(Held::Untouched(claim)));
        }
        return (Outcome::Failed(reason), Some(Held::Started(claim)));
    }
    let outcome = match handover.map(Handover::go) {
        Some(Ok(())) => Outcome::Quiet,
        Some(Err(_)) | None => Outcome::Failed(finish_by_hand(home)),
    };
    (outcome, Some(Held::Started(claim)))
}

/// The claim while the outcome is said. Held through the message: a run
/// started meanwhile (the user closed the app and ran Uninstall.exe again)
/// leaves quietly, instead of deleting the main part and then finding this
/// Uninstall.exe still held by the message.
enum Held {
    /// Nothing was deleted: given back once the message is closed (a mark
    /// this run made goes).
    Untouched(Claim),
    /// The deletion started: kept until the process ends (the last step waits for that).
    Started(Claim),
}

impl Held {
    fn settle(self) {
        match self {
            Self::Untouched(claim) => claim.release(),
            Self::Started(claim) => drop(claim),
        }
    }
}

/// A close that cancelled (only possible before the answer, so before
/// anything was deleted) is the last word, even one that came just after the
/// worker found a reason to stop: nothing more is said.
fn closed_wins(outcome: Outcome, gate: &Gate) -> Outcome {
    if gate.cancelled() { Outcome::Quiet } else { outcome }
}

/// Says how it ended, after the window is gone, then lets the claim go.
fn finish(outcome: Outcome, held: Option<Held>) -> ExitCode {
    let code = match outcome {
        Outcome::Quiet => ExitCode::SUCCESS,
        Outcome::Failed(reason) => {
            tell(&reason);
            ExitCode::FAILURE
        }
    };
    if let Some(held) = held {
        held.settle();
    }
    code
}

/// Said when the window cannot open or stops: nothing was deleted (and no
/// advice to delete the folder, which was not checked yet).
fn no_window() -> String {
    say(&Text::UninstallWindowCouldNotOpenSo)
}

/// The window's answer to the question, while it is up: the buttons and the
/// close button send it once.
type Answer = Arc<std::sync::Mutex<Option<std::sync::mpsc::Sender<bool>>>>;

/// What the close button did.
#[derive(Debug, PartialEq, Eq)]
enum Close {
    /// At the question: the same as Cancel; the worker ends the window.
    Answered,
    /// Before the answer: the window and its event loop end now.
    Cancelled,
    /// Deleting: the window stays until the work ends.
    Refused,
}

/// A button at the question. Uninstall settles the gate there and then, on
/// the window's thread, so a close that follows the click is refused (the
/// worker's own commit then finds it settled).
fn choose(pending: &Answer, gate: &Gate, yes: bool) -> bool {
    match pending.lock().ok().and_then(|mut pending| pending.take()) {
        Some(sender) => {
            sender.send(yes && gate.commit()).ok();
            true
        }
        None => false,
    }
}

fn close_requested(pending: &Answer, gate: &Gate) -> Close {
    if answer(pending, false) {
        Close::Answered
    } else if gate.cancel() {
        Close::Cancelled
    } else {
        Close::Refused
    }
}

/// Puts the question up (`post`) and waits for the window's answer. No once
/// the window is gone (`ui_gone`, set when its event loop ended, before the
/// pending question is answered No) or it could not take the question.
fn wait_for_answer(pending: &Answer, ui_gone: &std::sync::atomic::AtomicBool, post: impl FnOnce() -> bool) -> bool {
    let (sender, received) = std::sync::mpsc::channel();
    if let Ok(mut slot) = pending.lock() {
        *slot = Some(sender);
    }
    if ui_gone.load(Ordering::Acquire) {
        return false;
    }
    post() && received.recv().unwrap_or(false)
}

fn answer(slot: &Answer, yes: bool) -> bool {
    match slot.lock().ok().and_then(|mut pending| pending.take()) {
        Some(sender) => {
            sender.send(yes).ok();
            true
        }
        None => false,
    }
}

fn main() -> ExitCode {
    let Some(home) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) else {
        return ExitCode::FAILURE;
    };
    // Read only: the app owns the file. Without it (never opened, or an
    // uninstall that stopped after deleting it) the app's first-start rule:
    // the language of Windows.
    let runtime = home.join("app").join(".runtime");
    let chosen = read_preferences(&runtime);
    i18n::set(i18n::Lang::from(interface(chosen.map(|chosen| chosen.interface), manga_lens_sys::ui_language())));
    if std::env::args().any(|argument| argument == "--validate") {
        // The structure only, read only, no window: what packaging checks.
        return if check(&home, false).is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    let Ok(window) = manga_lens_ui::UninstallWindow::new() else {
        // No window: nothing is deleted (the system Yes/No box would default to Yes).
        tell(&no_window());
        return ExitCode::FAILURE;
    };
    window.set_theme_mode(manga_lens_app::view::theme_index(chosen.map(|chosen| chosen.theme).unwrap_or_default()));
    window.set_keep_text(say(&Text::Cancel).into());
    window.set_remove_text(say(&Text::Uninstall).into());
    let phase = checking();
    window.set_heading(phase.heading.into());
    window.set_detail(phase.detail.into());
    let gate = Arc::new(Gate::default());
    let pending: Answer = Arc::default();
    // Set once the event loop stopped: a question asked after that is never shown.
    let ui_gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let pending = Arc::clone(&pending);
        let gate = Arc::clone(&gate);
        window.on_answer(move |yes| {
            choose(&pending, &gate, yes);
        });
    }
    {
        let (gate, pending) = (Arc::clone(&gate), Arc::clone(&pending));
        window.window().on_close_requested(move || match close_requested(&pending, &gate) {
            Close::Answered | Close::Refused => slint::CloseRequestResponse::KeepWindowShown,
            Close::Cancelled => {
                // The loop ends with the window (it would run on, hidden): the
                // worker's question, still to come, then gets No.
                slint::quit_event_loop().ok();
                slint::CloseRequestResponse::HideWindow
            }
        });
    }
    let weak = window.as_weak();
    let worker = {
        let (home, gate, pending, ui_gone) = (home.clone(), Arc::clone(&gate), Arc::clone(&pending), Arc::clone(&ui_gone));
        std::thread::spawn(move || {
            let show_weak = weak.clone();
            let show = move |phase: Phase| {
                // The window may already be gone (closed while checking).
                show_weak
                    .upgrade_in_event_loop(move |window| {
                        window.set_asking(false);
                        window.set_heading(phase.heading.into());
                        window.set_detail(phase.detail.into());
                    })
                    .ok();
            };
            let ask_in_window = move |question: &str| {
                let question = question.to_owned();
                wait_for_answer(&pending, &ui_gone, || {
                    weak.upgrade_in_event_loop(move |window| {
                        window.set_heading(asking_heading().into());
                        window.set_detail(question.into());
                        window.set_asking(true);
                    })
                    .is_ok()
                })
            };
            let hooks = Hooks { show: &show, ask: &ask_in_window, prepare: &prepare_last_step };
            let result = run(&home, &hooks, &gate);
            // Ends the event loop, the window with it; queued if it has not started yet.
            slint::invoke_from_event_loop(|| {
                slint::quit_event_loop().ok();
            })
            .ok();
            result
        })
    };
    // Returns when the worker is done (or the window failed).
    let shown = window.show().is_ok() && slint::run_event_loop_until_quit().is_ok();
    window.hide().ok();
    // A question pending or still to come gets No: nothing is deleted without an answer.
    ui_gone.store(true, Ordering::Release);
    answer(&pending, false);
    // Closed while checking: the walk stops at its next folder and nothing was claimed.
    match worker.join() {
        // The window failed before anything was deleted: said, not taken for Cancel.
        Ok((Outcome::Quiet, None)) if !shown => finish(Outcome::Failed(no_window()), None),
        Ok((outcome, held)) => finish(closed_wins(outcome, &gate), held),
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn portable() -> (tempfile::TempDir, PathBuf) {
        let folder = tempfile::tempdir().unwrap();
        let home = folder.path().join("Manga-Lens-Local");
        std::fs::create_dir_all(home.join("app").join("reader")).unwrap();
        std::fs::create_dir_all(home.join("runtimes").join("python")).unwrap();
        std::fs::write(home.join("MangaLens.exe"), b"MZ").unwrap();
        std::fs::write(home.join("portable-manifest.json"), br#"{"product":"manga-lens","platform":"windows-x64"}"#).unwrap();
        (folder, home)
    }

    #[test]
    fn a_clean_portable_passes() {
        let (_folder, home) = portable();
        assert_eq!(check(&home, true), Ok(()));
    }

    #[test]
    fn a_folder_that_is_not_manga_lens_is_never_removed() {
        let (_folder, home) = portable();
        std::fs::write(home.join("portable-manifest.json"), br#"{"product":"other","platform":"windows-x64"}"#).unwrap();
        assert!(check(&home, true).unwrap_err().contains("không giống"));
        let (_folder, home) = portable();
        std::fs::remove_file(home.join("MangaLens.exe")).unwrap();
        assert!(check(&home, true).is_err());
    }

    #[test]
    fn user_files_next_to_the_app_stop_the_removal() {
        let (_folder, home) = portable();
        std::fs::write(home.join("my-notes.txt"), b"keep me").unwrap();
        assert!(check(&home, true).unwrap_err().contains("my-notes.txt"));
    }

    #[test]
    fn a_running_app_stops_the_removal() {
        let (_folder, home) = portable();
        let runtime = home.join("app").join(".runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let held = File::options().create(true).truncate(false).write(true).open(runtime.join("app.lock")).unwrap();
        held.try_lock().unwrap();
        assert!(check(&home, true).unwrap_err().contains("đang mở"));
        drop(held);
        assert_eq!(check(&home, true), Ok(()));
    }

    /// Explorer writes `Desktop.ini` / `THUMBS.DB` in any case.
    #[test]
    fn explorer_files_in_any_case_are_allowed() {
        let (_folder, home) = portable();
        std::fs::write(home.join("Desktop.ini"), b"[.ShellClassInfo]").unwrap();
        std::fs::write(home.join("THUMBS.DB"), b"").unwrap();
        assert_eq!(check(&home, true), Ok(()));
    }

    /// The ZIP's names must match exactly: a renamed `Runtimes` is refused
    /// (on a case-sensitive folder the deletion would miss it).
    #[test]
    fn the_zip_names_must_match_exactly() {
        let (_folder, home) = portable();
        std::fs::rename(home.join("runtimes"), home.join("Runtimes")).unwrap();
        assert!(check(&home, false).is_err());
    }

    /// The chosen language, or without it the language of Windows (as the app's first start).
    #[test]
    fn the_language_follows_the_choice_then_windows() {
        assert_eq!(interface(Some(Interface::Vi), 0x0409), Interface::Vi);
        assert_eq!(interface(Some(Interface::En), 0x042A), Interface::En);
        assert_eq!(interface(None, 0x0409), Interface::En);
        assert_eq!(interface(None, 0x042A), Interface::Vi);
    }

    #[test]
    fn read_preferences_checks_v2_then_legacy_without_writing() {
        let folder = tempfile::tempdir().unwrap();
        let runtime = folder.path();
        assert_eq!(read_preferences(runtime), None);
        assert!(!runtime.join("preferences-v2.json").exists());

        std::fs::write(
            runtime.join("preferences.json"),
            br#"{"schemaVersion":1,"source":"ja","target":"vi","interface":"en","theme":"dark"}"#,
        )
        .unwrap();
        let legacy = read_preferences(runtime).unwrap();
        assert_eq!(legacy.interface, Interface::En);
        assert!(!runtime.join("preferences-v2.json").exists());

        std::fs::write(
            runtime.join("preferences-v2.json"),
            br#"{"schemaVersion":1,"source":"ja","target":"vi","interface":"vi","theme":"light","changedAt":{"languages":0,"interface":123}}"#,
        )
        .unwrap();
        let v2 = read_preferences(runtime).unwrap();
        assert_eq!(v2.interface, Interface::Vi);
    }

    /// A lock file that cannot be opened is not "the app is closed".
    #[test]
    fn a_lock_that_cannot_be_opened_stops_the_removal() {
        let (_folder, home) = portable();
        // A folder where the lock file should be: opening it for writing fails.
        std::fs::create_dir_all(home.join("app").join(".runtime").join("app.lock")).unwrap();
        assert!(check(&home, true).is_err());
    }

    /// An uninstall that stopped half way (the app and its program files
    /// already gone) can be run again to finish.
    #[test]
    fn an_interrupted_uninstall_can_be_finished() {
        let (_folder, home) = portable();
        std::fs::write(home.join("uninstall-in-progress"), b"").unwrap();
        std::fs::remove_file(home.join("MangaLens.exe")).unwrap();
        std::fs::remove_dir_all(home.join("app")).unwrap();
        assert_eq!(check(&home, true), Ok(()));
        // Without the mark it is not recognised: nothing is deleted.
        std::fs::remove_file(home.join("uninstall-in-progress")).unwrap();
        assert!(check(&home, true).is_err());
    }

    /// Checking writes nothing.
    #[test]
    fn checking_creates_nothing() {
        let (_folder, home) = portable();
        assert_eq!(check(&home, true), Ok(()));
        assert!(!home.join("app").join(".runtime").exists());
    }

    fn full(home: &Path) {
        std::fs::write(home.join("app").join("reader").join("service.py"), b"x").unwrap();
        std::fs::create_dir_all(home.join("app").join(".runtime").join("models")).unwrap();
        std::fs::write(home.join("app").join(".runtime").join("models").join("m.onnx"), b"x").unwrap();
        std::fs::write(home.join("runtimes").join("python").join("python.exe"), b"MZ").unwrap();
        for name in ["Uninstall.exe", "FILES-SHA256SUMS.txt", "START-HERE.html", "Desktop.ini"] {
            std::fs::write(home.join(name), b"x").unwrap();
        }
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// Everything but this program, the manifest and the mark goes here;
    /// PowerShell only has those three named files and an empty folder left.
    #[test]
    fn the_deletion_leaves_only_what_powershell_removes() {
        let (_folder, home) = portable();
        full(&home);
        assert_eq!(check(&home, true), Ok(()));
        assert!(delete_contents(&home, &Claim::take(&home).unwrap()).is_ok());
        assert_eq!(names(&home), [SELF, MANIFEST, MARK]);
    }

    /// Read-only files (the attribute stops `DeleteFile`, and std's removal on
    /// a FAT32 or exFAT stick) are deleted all the same. On NTFS std already
    /// ignores the attribute; `clear_read_only` is checked on its own below.
    #[cfg(windows)]
    #[test]
    fn read_only_files_are_deleted() {
        let (_folder, home) = portable();
        full(&home);
        let read_only = |path: PathBuf| {
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&path, permissions).unwrap();
        };
        for path in [home.join("MangaLens.exe"), home.join("START-HERE.html"), home.join("app").join("reader").join("service.py"), home.join("runtimes").join("python").join("python.exe")] {
            read_only(path);
        }
        assert!(delete_contents(&home, &Claim::take(&home).unwrap()).is_ok());
        assert_eq!(names(&home), [SELF, MANIFEST, MARK]);
    }

    /// Clearing the attribute never enters a junction: a read-only file behind
    /// one stays read-only.
    #[cfg(windows)]
    #[test]
    fn clearing_read_only_never_follows_a_junction() {
        let (folder, home) = portable();
        let outside = folder.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let precious = outside.join("precious.txt");
        std::fs::write(&precious, b"x").unwrap();
        let mut permissions = std::fs::metadata(&precious).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&precious, permissions).unwrap();
        let link = home.join("app").join("link");
        let made = std::process::Command::new(std::env::var_os("ComSpec").unwrap()).arg("/c").arg("mklink").arg("/J").arg(&link).arg(&outside).output().unwrap();
        assert!(made.status.success());
        let inside = home.join("app").join("reader").join("service.py");
        std::fs::write(&inside, b"x").unwrap();
        let deep = home.join("runtimes").join("python").join("python.exe");
        std::fs::write(&deep, b"MZ").unwrap();
        for path in [&inside, &deep] {
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(path, permissions).unwrap();
        }
        // Every read-only file inside is cleared; the one behind the junction is not.
        assert!(clear_read_only(&home));
        assert!(!std::fs::metadata(&inside).unwrap().permissions().readonly());
        assert!(!std::fs::metadata(&deep).unwrap().permissions().readonly());
        assert!(std::fs::metadata(&precious).unwrap().permissions().readonly());
        // Nothing left to clear.
        assert!(!clear_read_only(&home));
        std::fs::remove_dir(&link).unwrap();
    }

    /// When the app holds its lock, nothing at all is deleted.
    #[test]
    fn an_app_that_opens_before_the_deletion_stops_it() {
        let (_folder, home) = portable();
        full(&home);
        let runtime = home.join("app").join(".runtime");
        let held = File::options().create(true).truncate(false).write(true).open(runtime.join("app.lock")).unwrap();
        held.try_lock().unwrap();
        let claim = Claim::take(&home).unwrap();
        assert_eq!(delete_contents(&home, &claim).err(), Some(app_open()));
        assert!(home.join("MangaLens.exe").is_file());
        // Given back: the mark this run made goes again.
        claim.release();
        assert!(!home.join(MARK).exists());
    }

    /// Giving the claim back keeps a mark that was already there.
    #[test]
    fn releasing_keeps_an_older_mark() {
        let (_folder, home) = portable();
        std::fs::write(home.join(MARK), b"from an earlier run").unwrap();
        Claim::take(&home).unwrap().release();
        assert_eq!(std::fs::read(home.join(MARK)).unwrap(), b"from an earlier run");
    }

    /// A file held by another program stops the deletion half way; the
    /// lock is released, the folder is still recognised, and running again
    /// once the file is free finishes the job.
    #[cfg(windows)]
    #[test]
    fn a_deletion_stopped_half_way_can_be_finished() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_folder, home) = portable();
        full(&home);
        let busy = home.join("runtimes").join("python").join("python.exe");
        let holder = File::options().read(true).share_mode(0).open(&busy).unwrap();
        let error = delete_contents(&home, &Claim::take(&home).unwrap()).unwrap_err();
        // std's remove_dir_all names the folder it was deleting, not the file.
        assert!(error.contains(&home.join("runtimes").display().to_string()), "{error}");
        assert!(!home.join("MangaLens.exe").exists(), "the app goes first");
        assert_eq!(check(&home, true), Ok(()));
        drop(holder);
        assert!(delete_contents(&home, &Claim::take(&home).unwrap()).is_ok());
        assert_eq!(names(&home), [SELF, MANIFEST, MARK]);
    }

    /// A junction made AFTER the check is deleted itself, never its target.
    #[cfg(windows)]
    #[test]
    fn a_junction_made_after_the_check_is_not_followed() {
        let (folder, home) = portable();
        full(&home);
        assert_eq!(check(&home, true), Ok(()));
        let outside = folder.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious.txt"), b"x").unwrap();
        for link in [home.join("app").join(".runtime").join("models").join("link"), home.join("runtimes").join("link"), home.join("app").join("link")] {
            let made = std::process::Command::new(std::env::var_os("ComSpec").unwrap()).arg("/c").arg("mklink").arg("/J").arg(&link).arg(&outside).output().unwrap();
            assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        }
        assert!(delete_contents(&home, &Claim::take(&home).unwrap()).is_ok());
        assert!(outside.join("precious.txt").is_file());
        assert_eq!(names(&home), [SELF, MANIFEST, MARK]);
    }

    /// `--validate` does not touch the lock: an app starting meanwhile is not refused.
    #[test]
    fn validating_leaves_the_lock_alone() {
        let (_folder, home) = portable();
        let runtime = home.join("app").join(".runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let held = File::options().create(true).truncate(false).write(true).open(runtime.join("app.lock")).unwrap();
        held.try_lock().unwrap();
        assert_eq!(check(&home, false), Ok(()));
        assert_eq!(check(&home, true), Err(app_open()));
    }

    /// Only what the ZIP puts at the top is deleted: anything else (even a
    /// folder named like an Explorer file) stops the deletion before it starts.
    #[test]
    fn unknown_or_odd_entries_at_the_top_are_never_deleted() {
        let (_folder, home) = portable();
        full(&home);
        std::fs::remove_file(home.join("Desktop.ini")).unwrap();
        std::fs::create_dir(home.join("Desktop.ini")).unwrap();
        std::fs::write(home.join("Desktop.ini").join("photo.jpg"), b"x").unwrap();
        assert!(delete_contents(&home, &Claim::take(&home).unwrap()).err().is_some_and(|error| error.contains("Desktop.ini")));
        assert!(home.join("Desktop.ini").join("photo.jpg").is_file());
        assert!(home.join("MangaLens.exe").is_file(), "nothing was deleted");
        let (_folder, home) = portable();
        full(&home);
        assert_eq!(check(&home, true), Ok(()));
        // A file that arrives after the check (a sync tool, say).
        std::fs::write(home.join("notes.txt"), b"keep me").unwrap();
        assert!(delete_contents(&home, &Claim::take(&home).unwrap()).err().is_some_and(|error| error.contains("notes.txt")));
        assert!(home.join("notes.txt").is_file());
        assert!(home.join("MangaLens.exe").is_file(), "nothing was deleted");
    }

    /// `--validate` refuses what the uninstall itself would refuse.
    #[test]
    fn validating_refuses_a_layout_the_uninstall_would_refuse() {
        let (_folder, home) = portable();
        std::fs::remove_dir_all(home.join("runtimes")).unwrap();
        std::fs::write(home.join("runtimes"), b"not a folder").unwrap();
        assert!(check(&home, false).is_err());
    }

    /// A case-sensitive folder may hold `START-HERE.html` and a user's
    /// `start-here.html`: both match the allowed name, so nothing is deleted.
    /// (Plain NTFS folders cannot hold both; the rule is checked on names.)
    #[test]
    fn names_differing_only_in_case_stop_the_removal() {
        let names = |list: &[&str]| list.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        assert_eq!(same_but_case(&names(&["app", "START-HERE.html", "start-here.html"])), Some(OsStr::new("start-here.html")));
        assert_eq!(same_but_case(&names(&["app", "runtimes", "Desktop.ini"])), None);
    }

    /// The same on a real case-sensitive folder, where Windows allows it
    /// (`fsutil file setCaseSensitiveInfo`; skipped where it is not available).
    #[cfg(windows)]
    #[test]
    fn a_case_sensitive_folder_with_both_names_is_never_emptied() {
        let (_folder, home) = portable();
        let enabled = std::process::Command::new("fsutil").args(["file", "setCaseSensitiveInfo"]).arg(&home).arg("enable").output().is_ok_and(|out| out.status.success());
        if !enabled {
            eprintln!("case-sensitive folders not available here; skipped");
            return;
        }
        std::fs::write(home.join("START-HERE.html"), b"ours").unwrap();
        // Plain Win32 opens ignore case even here; WSL-style creation does not.
        {
            use std::io::Write as _;
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_POSIX_SEMANTICS: u32 = 0x0100_0000;
            let Ok(mut user) = File::options().write(true).create_new(true).custom_flags(FILE_FLAG_POSIX_SEMANTICS).open(home.join("start-here.html")) else {
                eprintln!("this system does not create names differing only in case through Win32; skipped");
                return;
            };
            user.write_all(b"the user's").unwrap();
        }
        assert_eq!(names(&home).iter().filter(|name| name.eq_ignore_ascii_case("start-here.html")).count(), 2, "both names exist");
        assert!(check(&home, true).is_err());
        assert!(delete_contents(&home, &Claim::take(&home).unwrap()).is_err());
        assert_eq!(names(&home).iter().filter(|name| name.eq_ignore_ascii_case("start-here.html")).count(), 2, "nothing deleted");
        assert!(home.join("MangaLens.exe").is_file());
    }

    /// Two Uninstall.exe at once: the second stops before deleting anything.
    #[test]
    fn a_second_uninstall_stops() {
        let (_folder, home) = portable();
        full(&home);
        let first = Claim::take(&home).unwrap();
        // The second asks nothing and creates nothing.
        assert!(Claim::busy(&home));
        assert_eq!(Claim::take(&home).err(), Some(None));
        assert!(home.join("MangaLens.exe").is_file());
        assert!(!home.join("app").join(".runtime").join("app.lock").exists(), "nothing created");
        // The first gives its claim back; the mark it made goes, deleted while locked.
        first.release();
        assert!(!home.join(MARK).exists());
        assert!(!Claim::busy(&home), "no mark, nothing created");
        assert!(!home.join(MARK).exists());
        assert!(Claim::take(&home).is_ok());
    }

    /// The mark is never written: an existing one keeps its bytes.
    #[test]
    fn an_existing_mark_keeps_its_content() {
        let (_folder, home) = portable();
        full(&home);
        std::fs::write(home.join(MARK), b"not ours to empty").unwrap();
        assert!(delete_contents(&home, &Claim::take(&home).unwrap()).is_ok());
        assert_eq!(std::fs::read(home.join(MARK)).unwrap(), b"not ours to empty");
    }

    /// Windows names ignore case: `.Runtime` and `APP.LOCK` are the app's own.
    #[test]
    fn the_runtime_folder_in_another_case_is_handled() {
        let (_folder, home) = portable();
        full(&home);
        std::fs::rename(home.join("app").join(".runtime"), home.join("app").join(".Runtime")).unwrap();
        std::fs::write(home.join("app").join(".Runtime").join("APP.LOCK"), b"").unwrap();
        assert!(delete_contents(&home, &Claim::take(&home).unwrap()).is_ok());
        assert_eq!(names(&home), [SELF, MANIFEST, MARK]);
    }

    /// In a case-sensitive `app` (copied from WSL, say), a `.Runtime` is not the
    /// app's `.runtime` (made to hold the lock): both are handled, and an
    /// `APP.LOCK` beside the lock too, so the folder empties.
    #[cfg(windows)]
    #[test]
    fn a_case_sensitive_app_folder_with_another_runtime_empties() {
        let (_folder, home) = portable();
        full(&home);
        let app = home.join("app");
        let enabled = std::process::Command::new("fsutil").args(["file", "setCaseSensitiveInfo"]).arg(&app).arg("enable").output().is_ok_and(|out| out.status.success());
        if !enabled {
            eprintln!("case-sensitive folders not available here; skipped");
            return;
        }
        std::fs::rename(app.join(".runtime"), app.join(".Runtime")).unwrap();
        if app.join(".runtime").exists() {
            eprintln!("Win32 ignores case in case-sensitive folders here; skipped");
            return;
        }
        // And inside the app's own `.runtime`, an `APP.LOCK` that is not its lock.
        std::fs::create_dir(app.join(".runtime")).unwrap();
        let enabled = std::process::Command::new("fsutil").args(["file", "setCaseSensitiveInfo"]).arg(app.join(".runtime")).arg("enable").output().is_ok_and(|out| out.status.success());
        assert!(enabled);
        std::fs::write(app.join(".runtime").join("APP.LOCK"), b"").unwrap();
        assert_eq!(delete_contents(&home, &Claim::take(&home).unwrap()), Ok(()));
        assert_eq!(names(&home), [SELF, MANIFEST, MARK]);
    }

    /// The rule behind it: a lone name in another case is the app's; among
    /// several, only the exact one.
    #[test]
    fn the_kept_entry_is_the_lone_one_or_the_exact_one() {
        let names = |list: &[&str]| list.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        let lone = names(&[".Runtime", "reader"]);
        assert!(the_one(OsStr::new(".Runtime"), &lone, ".runtime"));
        assert!(!the_one(OsStr::new("reader"), &lone, ".runtime"));
        let both = names(&[".Runtime", ".runtime", "reader"]);
        assert!(the_one(OsStr::new(".runtime"), &both, ".runtime"));
        assert!(!the_one(OsStr::new(".Runtime"), &both, ".runtime"));
        let locks = names(&["APP.LOCK", "app.lock"]);
        assert!(!the_one(OsStr::new("APP.LOCK"), &locks, "app.lock"));
        assert!(the_one(OsStr::new("app.lock"), &locks, "app.lock"));
    }

    /// The last step says it is ready with one line.
    #[test]
    fn only_a_ready_line_hands_over() {
        assert!(ready_line("ready\r\n"));
        assert!(!ready_line(""));
        assert!(!ready_line("restricted"));
    }

    /// The hooks a test gives `run`: what was shown and asked, and what to answer.
    struct Script {
        shown: std::cell::RefCell<Vec<Phase>>,
        asked: std::cell::Cell<u32>,
        handed: std::rc::Rc<std::cell::Cell<u32>>,
        yes: bool,
        ready: bool,
    }

    /// A last step that counts its go.
    struct Counted(std::rc::Rc<std::cell::Cell<u32>>);

    impl Handover for Counted {
        fn go(self: Box<Self>) -> Result<(), String> {
            self.0.set(self.0.get() + 1);
            Ok(())
        }
    }

    impl Script {
        fn new(yes: bool, ready: bool) -> Self {
            Self { shown: std::cell::RefCell::default(), asked: std::cell::Cell::new(0), handed: std::rc::Rc::default(), yes, ready }
        }

        fn run(&self, home: &Path, gate: &Gate) -> (Outcome, Option<Held>) {
            let show = |phase: Phase| self.shown.borrow_mut().push(phase);
            let ask = |_: &str| {
                self.asked.set(self.asked.get() + 1);
                self.yes
            };
            let prepare = |_: &Path| -> Option<Box<dyn Handover>> {
                if self.ready { Some(Box::new(Counted(std::rc::Rc::clone(&self.handed)))) } else { None }
            };
            run(home, &Hooks { show: &show, ask: &ask, prepare: &prepare }, gate)
        }

        fn headings(&self) -> Vec<String> {
            self.shown.borrow().iter().map(|phase| phase.heading.clone()).collect()
        }
    }

    /// Yes: checking, then deleting (not closable), then the last step goes.
    #[test]
    fn a_full_run_shows_each_phase_and_hands_over() {
        let (_folder, home) = portable();
        full(&home);
        let script = Script::new(true, true);
        let (outcome, claim) = script.run(&home, &Gate::default());
        assert_eq!(outcome, Outcome::Quiet);
        assert!(matches!(claim, Some(Held::Started(_))), "kept for the last step");
        assert_eq!(script.headings(), [checking().heading, deleting().heading]);
        assert_eq!(script.shown.borrow().iter().map(|phase| phase.closable).collect::<Vec<_>>(), [true, false]);
        assert_eq!((script.asked.get(), script.handed.get()), (1, 1));
        assert_eq!(names(&home), [SELF, MANIFEST, MARK]);
    }

    /// No: nothing deleted, the mark this run made is gone again.
    #[test]
    fn answering_no_leaves_everything() {
        let (_folder, home) = portable();
        full(&home);
        let script = Script::new(false, true);
        let (outcome, claim) = script.run(&home, &Gate::default());
        assert_eq!(outcome, Outcome::Quiet);
        assert!(claim.is_none());
        assert!(home.join("MangaLens.exe").is_file() && !home.join(MARK).exists());
        assert_eq!(script.handed.get(), 0);
    }

    /// Closed while checking, and the check fails anyway: quiet, as asked (the
    /// same rule holds when taking the claim fails after a close).
    #[test]
    fn a_cancelled_run_says_nothing_even_when_a_step_fails() {
        let (_folder, home) = portable();
        full(&home);
        std::fs::write(home.join("notes.txt"), b"keep me").unwrap();
        let gate = Gate::default();
        assert!(gate.cancel());
        let script = Script::new(true, true);
        let (outcome, claim) = script.run(&home, &gate);
        assert_eq!(outcome, Outcome::Quiet);
        assert!(claim.is_none());
        assert!(home.join("notes.txt").is_file() && home.join("MangaLens.exe").is_file());
    }

    /// Closing the window while checking: nothing claimed, nothing asked.
    #[test]
    fn closing_while_checking_cancels() {
        let (_folder, home) = portable();
        full(&home);
        let script = Script::new(true, true);
        let gate = Gate::default();
        assert!(gate.cancel());
        let (outcome, claim) = script.run(&home, &gate);
        assert_eq!(outcome, Outcome::Quiet);
        assert!(claim.is_none());
        assert_eq!(script.asked.get(), 0);
        assert!(home.join("MangaLens.exe").is_file() && !home.join(MARK).exists());
    }

    /// The app is open: said, nothing asked. The claim is held while that is
    /// said (a run started meanwhile leaves quietly), then the mark this run
    /// made goes.
    #[test]
    fn an_open_app_is_said_before_the_question() {
        let (_folder, home) = portable();
        full(&home);
        let runtime = home.join("app").join(".runtime");
        let app = File::options().create(true).truncate(false).write(true).open(runtime.join("app.lock")).unwrap();
        app.try_lock().unwrap();
        let script = Script::new(true, true);
        let (outcome, held) = script.run(&home, &Gate::default());
        assert_eq!(outcome, Outcome::Failed(app_open()));
        assert_eq!(script.asked.get(), 0);
        assert!(Claim::busy(&home), "held while the message is up");
        drop(app);
        let again = Script::new(true, true);
        assert_eq!(again.run(&home, &Gate::default()).0, Outcome::Quiet);
        assert_eq!(again.asked.get(), 0);
        assert!(home.join("MangaLens.exe").is_file());
        held.unwrap().settle();
        assert!(!home.join(MARK).exists() && !Claim::busy(&home));
    }

    /// The app opened while the question was up: the deletion stops before
    /// anything goes, the claim is held while that is said, then given back.
    #[test]
    fn an_app_opened_at_the_question_stops_the_deletion_untouched() {
        let (_folder, home) = portable();
        full(&home);
        let lock = home.join("app").join(".runtime").join("app.lock");
        let app = std::cell::RefCell::new(None);
        let show = |_: Phase| {};
        let ask = |_: &str| {
            let file = File::options().create(true).truncate(false).write(true).open(&lock).unwrap();
            file.try_lock().unwrap();
            *app.borrow_mut() = Some(file);
            true
        };
        let handed = std::rc::Rc::default();
        let prepare = |_: &Path| -> Option<Box<dyn Handover>> { Some(Box::new(Counted(std::rc::Rc::clone(&handed)))) };
        let (outcome, held) = run(&home, &Hooks { show: &show, ask: &ask, prepare: &prepare }, &Gate::default());
        assert_eq!(outcome, Outcome::Failed(app_open()));
        assert!(matches!(held, Some(Held::Untouched(_))));
        assert_eq!(handed.get(), 0);
        assert!(home.join("MangaLens.exe").is_file() && Claim::busy(&home));
        held.unwrap().settle();
        assert!(!home.join(MARK).exists());
    }

    /// Another uninstall at work: its window is up, so this one leaves quietly
    /// and at once (a message box here would hold Uninstall.exe and stop the
    /// other's last step).
    #[test]
    fn another_uninstall_leaves_quietly() {
        let (_folder, home) = portable();
        full(&home);
        let first = Claim::take(&home).unwrap();
        let script = Script::new(true, true);
        let (outcome, claim) = script.run(&home, &Gate::default());
        assert_eq!(outcome, Outcome::Quiet);
        assert!(claim.is_none());
        assert_eq!(script.asked.get(), 0);
        drop(first);
    }

    /// While a claim is held no other process can open the mark, so none is
    /// left holding a mark that `release` deletes (and losing the way to run
    /// again after a deletion that stops half way).
    #[cfg(windows)]
    #[test]
    fn a_held_mark_cannot_be_opened_elsewhere() {
        let (_folder, home) = portable();
        let first = Claim::take(&home).unwrap();
        let opened = File::options().read(true).open(home.join(MARK)).unwrap_err();
        assert_eq!(opened.raw_os_error(), Some(32));
        assert!(Claim::busy(&home));
        assert!(matches!(Claim::take(&home), Err(None)));
        first.release();
        assert!(!home.join(MARK).exists() && !Claim::busy(&home));
        let second = Claim::take(&home).unwrap();
        assert!(second.created && home.join(MARK).is_file());
        second.release();
    }

    /// The close button before the answer ends the window's loop; the question
    /// still to come (or already waiting) then gets No from the clean-up after
    /// the loop, so no hidden run keeps the mark.
    #[test]
    fn a_close_before_the_question_ends_the_wait() {
        let (gate, pending) = (Gate::default(), Answer::default());
        assert_eq!(close_requested(&pending, &gate), Close::Cancelled);
        let ui_gone = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| wait_for_answer(&pending, &ui_gone, || true));
            // The clean-up after the loop, racing the question.
            ui_gone.store(true, Ordering::Release);
            answer(&pending, false);
            assert!(!waiting.join().unwrap());
        });
        // Asked after the clean-up: never posted.
        assert!(!wait_for_answer(&pending, &ui_gone, || panic!("posted to a gone window")));
        // At the question the close is Cancel; while deleting it is refused.
        let (gate, pending) = (Gate::default(), Answer::default());
        let (sender, received) = std::sync::mpsc::channel();
        *pending.lock().unwrap() = Some(sender);
        assert_eq!(close_requested(&pending, &gate), Close::Answered);
        assert_eq!(received.recv(), Ok(false));
        assert!(gate.commit());
        assert_eq!(close_requested(&pending, &gate), Close::Refused);
        // Uninstall clicked, then the close button before the worker goes on:
        // the click settled it, the close is refused.
        let (gate, pending) = (Gate::default(), Answer::default());
        let (sender, received) = std::sync::mpsc::channel();
        *pending.lock().unwrap() = Some(sender);
        assert!(choose(&pending, &gate, true));
        assert_eq!(close_requested(&pending, &gate), Close::Refused);
        assert_eq!(received.recv(), Ok(true));
        assert!(gate.commit(), "the worker's commit finds it settled");
        // Cancel settles nothing; a click with no question waiting does nothing.
        let (gate, pending) = (Gate::default(), Answer::default());
        let (sender, received) = std::sync::mpsc::channel();
        *pending.lock().unwrap() = Some(sender);
        assert!(choose(&pending, &gate, false));
        assert_eq!(received.recv(), Ok(false));
        assert!(!choose(&pending, &gate, true));
        assert_eq!(close_requested(&pending, &gate), Close::Cancelled);
    }

    /// The app was found open, then the window closed before that was said:
    /// nothing is said, and the mark this run made still goes.
    #[test]
    fn a_close_after_a_failure_found_is_quiet() {
        let (_folder, home) = portable();
        full(&home);
        let lock = home.join("app").join(".runtime").join("app.lock");
        let app = File::options().create(true).truncate(false).write(true).open(&lock).unwrap();
        app.try_lock().unwrap();
        let gate = Gate::default();
        let (outcome, held) = Script::new(true, true).run(&home, &gate);
        assert_eq!(outcome, Outcome::Failed(app_open()));
        assert_eq!(close_requested(&Answer::default(), &gate), Close::Cancelled);
        assert_eq!(closed_wins(outcome, &gate), Outcome::Quiet);
        held.unwrap().settle();
        assert!(!home.join(MARK).exists());
        // Not closed: said.
        assert_eq!(closed_wins(Outcome::Failed(app_open()), &Gate::default()), Outcome::Failed(app_open()));
    }

    /// A close at the question, even one that comes before it shows (or just
    /// after Yes), cancels: nothing is deleted and the mark goes again.
    #[test]
    fn a_close_before_the_answer_cancels() {
        let (_folder, home) = portable();
        full(&home);
        let gate = Gate::default();
        let handed = std::rc::Rc::default();
        let show = |_: Phase| {};
        let ask = |_: &str| {
            assert!(gate.cancel(), "the close button still cancels");
            true
        };
        let prepare = |_: &Path| -> Option<Box<dyn Handover>> { Some(Box::new(Counted(std::rc::Rc::clone(&handed)))) };
        let (outcome, claim) = run(&home, &Hooks { show: &show, ask: &ask, prepare: &prepare }, &gate);
        assert_eq!(outcome, Outcome::Quiet);
        assert!(claim.is_none());
        assert_eq!(handed.get(), 0);
        assert!(home.join("MangaLens.exe").is_file() && !home.join(MARK).exists());
    }

    /// The deletion stops half way: the last step was started but never told to go.
    #[cfg(windows)]
    #[test]
    fn a_deletion_that_stops_never_hands_over() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_folder, home) = portable();
        full(&home);
        let busy = home.join("runtimes").join("python").join("python.exe");
        let holder = File::options().read(true).share_mode(0).open(&busy).unwrap();
        let script = Script::new(true, true);
        let (outcome, claim) = script.run(&home, &Gate::default());
        assert!(matches!(outcome, Outcome::Failed(_)));
        assert!(matches!(claim, Some(Held::Started(_))), "the app is gone: kept until the process ends");
        assert_eq!(script.handed.get(), 0);
        drop(holder);
    }

    /// PowerShell restricted: the main part is removed, the rest is said, no hand-over.
    #[test]
    fn a_restricted_powershell_ends_with_what_to_delete_by_hand() {
        let (_folder, home) = portable();
        full(&home);
        let script = Script::new(true, false);
        let (outcome, claim) = script.run(&home, &Gate::default());
        assert_eq!(outcome, Outcome::Failed(finish_by_hand(&home)));
        assert!(matches!(claim, Some(Held::Started(_))));
        assert_eq!(script.handed.get(), 0);
        assert_eq!(names(&home), [SELF, MANIFEST, MARK]);
    }

    /// The PowerShell step deletes nothing recursively.
    #[test]
    fn the_powershell_step_deletes_nothing_recursively() {
        let lower = REMOVE.to_lowercase();
        assert!(!lower.contains("recurse") && !lower.contains("remove-item"), "{REMOVE}");
        assert!(REMOVE.contains("[IO.Directory]::Delete($root, $false)"));
        assert!(REMOVE.contains("WaitForExit(30000)") && REMOVE.contains("GetFileSystemEntries"));
        // Read-only files are cleared first; a failure after this program is
        // gone says the rest can be deleted by hand.
        assert!(REMOVE.contains("SetAttributes") && REMOVE.contains("MANGA_LENS_BY_HAND"));
        // Ready is said, then nothing happens until go; restricted PowerShell says nothing.
        let at = |text: &str| REMOVE.find(text).unwrap();
        assert!(at("LanguageMode") < at("WriteLine('ready')") && at("WriteLine('ready')") < at("ReadLine() -ne 'go'"));
        assert!(at("ReadLine() -ne 'go'") < at("WaitForExit(30000)"));
        // No Windows Forms needed before the work: a missing dialog never stops it.
        assert!(REMOVE.find("Add-Type").unwrap() > REMOVE.find("function Say").unwrap());
        // This program goes first and the mark last: a failure in between keeps the way to run again.
        let order = |name: &str| REMOVE.find(&format!("'{name}'")).unwrap();
        assert!(order(SELF) < order(MANIFEST) && order(MANIFEST) < order(MARK));
        // Deleted by the names on disk, from the one listing that was checked.
        assert!(REMOVE.contains("Sort-Object") && !REMOVE.contains("Join-Path $root $name"));
        assert_eq!(REMOVE.matches("GetFileSystemEntries").count(), 1);
        for name in [SELF, MANIFEST, MARK, "desktop.ini", "Thumbs.db"] {
            assert!(REMOVE.contains(&format!("'{name}'")), "{name}");
        }
    }

    /// A junction inside would make the deletion follow it into its target.
    #[cfg(windows)]
    #[test]
    fn a_junction_inside_stops_the_removal() {
        let (folder, home) = portable();
        let outside = folder.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious.txt"), b"x").unwrap();
        let link = home.join("app").join("link");
        let made = std::process::Command::new(std::env::var_os("ComSpec").unwrap()).arg("/c").arg("mklink").arg("/J").arg(&link).arg(&outside).output().unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        assert_eq!(check(&home, true), Err(linked()));
        assert!(outside.join("precious.txt").exists());
        std::fs::remove_dir(&link).unwrap();
    }

    /// An oversized `portable-manifest.json` (> 64 KiB) is refused with the
    /// "does not look like a portable Manga Lens" message and nothing is deleted,
    /// while a small manifest with a UTF-8 BOM is accepted.
    #[test]
    fn oversized_manifest_is_refused_and_bom_manifest_is_accepted() {
        let (_folder, home) = portable();
        let mut oversized = br#"{"product":"manga-lens","platform":"windows-x64"}"#.to_vec();
        oversized.extend(std::iter::repeat_n(b' ', 70 * 1024));
        std::fs::write(home.join(MANIFEST), oversized).unwrap();
        let err = check(&home, true).unwrap_err();
        assert!(err.contains("không giống") || err.contains("does not look like"), "{err}");
        assert!(home.join("MangaLens.exe").is_file());

        // Control: UTF-8 BOM + small valid manifest -> accepted.
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(br#"{"product":"manga-lens","platform":"windows-x64"}"#);
        std::fs::write(home.join(MANIFEST), with_bom).unwrap();
        assert_eq!(check(&home, true), Ok(()));
    }

    /// `first_line` reads at most 4096 bytes and returns `Some` only when
    /// a `\n` occurs within that bound.
    #[test]
    fn first_line_requires_newline_within_bound() {
        let line = first_line(std::io::Cursor::new(b"ready\n")).unwrap();
        assert!(ready_line(&line), "got {line:?}");

        let mut long_line = b"ready".to_vec();
        long_line.extend(std::iter::repeat_n(b' ', 5000));
        long_line.push(b'\n');
        assert_eq!(first_line(std::io::Cursor::new(long_line)), None);

        assert_eq!(first_line(std::io::Cursor::new(b"ready")), None);
        assert_eq!(first_line(std::io::Cursor::new(b"")), None);
    }
}
