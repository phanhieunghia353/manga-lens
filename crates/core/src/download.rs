//! The default translation model: the one network transfer the app makes, and
//! only when the user presses "Tải model mặc định".
//!
//! The file and its sha256 are pinned in `reader/translator-lock.json`. The
//! transfer runs through the operating system's own `curl` (Windows 10+ ships
//! it in System32, with the system's TLS and certificate store): no TLS stack in
//! the app. Rules: HTTPS only, redirects included; resume into a `.partial`
//! file; the result is used only once its size and sha256 match the pin.

use crate::text::{Text, arg, say};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::fsx;
use crate::gguf;
use crate::paths::Layout;

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("{}", say(&Text::ReaderTranslatorLockJsonMissingBroken))]
    Lock,
    #[error("{}", say(&Text::SystemSCurlNotFound { e0: arg(&.0) }))]
    NoCurl(String),
    #[error("{}", say(&Text::DownloadFailedCodeCheckConnectionDownload { e0: arg(&.0) }))]
    Transfer(i32),
    #[error("{}", say(&Text::DownloadServerHasProblemHttpTry { e0: arg(&.0) }))]
    Server(u16),
    /// The pinned file is gone or no longer public: retrying cannot help.
    #[error("{}", say(&Text::DownloadSourceNoLongerOffersDefault { e0: arg(&.0) }))]
    Unavailable(u16),
    #[error("{}", say(&Text::ServerSentMoreThanPinnedSize))]
    TooLarge,
    #[error("{}", say(&Text::DownloadedFileHadWrongSizeChecksum))]
    Corrupt,
    #[error("{}", say(&Text::CouldNotWriteModelFile { e0: arg(&.0) }))]
    Io(#[from] std::io::Error),
    #[error("{}", say(&Text::DownloadCancelledWhatAlreadyDownloadedKept))]
    Cancelled,
}

/// A pinned file to fetch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pinned {
    pub url: String,
    pub file: String,
    pub sha256: String,
    pub bytes: u64,
    /// For the window: the source model's name, "Huihui-Qwen3.5-9B-abliterated".
    pub name: String,
}

#[derive(Deserialize)]
struct Lock {
    model: Model,
}

#[derive(Deserialize)]
struct Model {
    repository: String,
    revision: String,
    file: String,
    sha256: String,
    bytes: u64,
    source: String,
}

fn safe_part(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/')) && !text.contains("..")
}

/// The default model of this release.
///
/// # Errors
/// The lock file is missing or does not describe a safe Hugging Face file.
pub fn default_model(layout: &Layout) -> Result<Pinned, DownloadError> {
    let bytes = fsx::read_limited(&layout.lock("translator-lock.json"), 64 * 1024).ok().flatten().ok_or(DownloadError::Lock)?;
    let lock: Lock = serde_json::from_slice(fsx::strip_bom(&bytes)).map_err(|_| DownloadError::Lock)?;
    let model = lock.model;
    let hex = model.sha256.len() == 64 && model.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !hex || !safe_part(&model.repository) || !safe_part(&model.revision) || !safe_part(&model.file) || model.file.contains('/') || model.bytes == 0 {
        return Err(DownloadError::Lock);
    }
    let name = model.source.rsplit('/').next().unwrap_or(&model.file).to_owned();
    Ok(Pinned {
        url: format!("https://huggingface.co/{}/resolve/{}/{}", model.repository, model.revision, model.file),
        file: model.file,
        sha256: model.sha256,
        bytes: model.bytes,
        name,
    })
}

/// The system `curl`, by absolute path: never one found through `PATH`.
fn curl() -> Result<PathBuf, DownloadError> {
    let path = if cfg!(windows) {
        let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        system.join("System32").join("curl.exe")
    } else {
        PathBuf::from("/usr/bin/curl")
    };
    if path.is_file() { Ok(path) } else { Err(DownloadError::NoCurl(path.display().to_string())) }
}

const POLL: Duration = Duration::from_millis(500);

async fn blocking_io<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, DownloadError> + Send + 'static,
) -> Result<T, DownloadError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| DownloadError::Io(std::io::Error::other(error)))?
}

/// Fetches `pinned` into `folder`, reporting `(bytes on disk, total)`.
/// Returns the verified file; an already complete, verified file is reused.
///
/// Cancellation is checked before and after every blocking verification or
/// filesystem step, including immediately before renaming `.partial` into
/// place, so a cancelled download never renames or returns the target file.
///
/// # Errors
/// [`DownloadError`]. A partial file is kept on transfer errors and cancel, and
/// deleted when it turns out corrupt.
pub async fn fetch(pinned: &Pinned, folder: &Path, log: &Path, cancel: &CancellationToken, progress: impl Fn(u64, u64) + Send) -> Result<PathBuf, DownloadError> {
    fetch_with_hook(pinned, folder, log, cancel, progress, || {}).await
}

async fn fetch_with_hook(
    pinned: &Pinned,
    folder: &Path,
    log: &Path,
    cancel: &CancellationToken,
    progress: impl Fn(u64, u64) + Send,
    after_verify: impl FnOnce() + Send,
) -> Result<PathBuf, DownloadError> {
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    let mut after_verify = Some(after_verify);
    let target = folder.join(&pinned.file);
    let (folder_bg, target_bg, expected_bytes) = (folder.to_path_buf(), target.clone(), pinned.bytes);
    let target_complete = blocking_io(move || {
        std::fs::create_dir_all(&folder_bg)?;
        Ok(std::fs::metadata(&target_bg).is_ok_and(|m| m.len() == expected_bytes))
    })
    .await?;
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    if target_complete {
        // A complete file is only checked: show it as fully there, not as 0 %.
        progress(pinned.bytes, pinned.bytes);
        let matched = verify(&target, pinned, cancel).await?;
        if let Some(hook) = after_verify.take() {
            hook();
        }
        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        if matched {
            return Ok(target);
        }
    }
    let partial = folder.join(format!("{}.partial", pinned.file));
    let (partial_bg, expected_bytes) = (partial.clone(), pinned.bytes);
    let needs_transfer = blocking_io(move || {
        let size = std::fs::metadata(&partial_bg).map_or(0, |m| m.len());
        if size > expected_bytes {
            fsx::remove_if_exists(&partial_bg)?;
            Ok(true)
        } else {
            Ok(size < expected_bytes)
        }
    })
    .await?;
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    if needs_transfer {
        transfer(pinned, &partial, log, cancel, &progress).await?;
    }
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    progress(pinned.bytes, pinned.bytes);
    let matched = verify(&partial, pinned, cancel).await?;
    if let Some(hook) = after_verify.take() {
        hook();
    }
    if !matched {
        let partial_bg = partial.clone();
        blocking_io(move || {
            fsx::remove_if_exists(&partial_bg)?;
            Ok(())
        })
        .await?;
        return Err(DownloadError::Corrupt);
    }
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    let (from, to, cancel_rename) = (partial, target.clone(), cancel.clone());
    blocking_io(move || {
        if cancel_rename.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        std::fs::rename(&from, &to)?;
        Ok(())
    })
    .await?;
    // A cancel that landed during the rename still wins; the verified file stays
    // in place and a later download reuses it after checking it again.
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    Ok(target)
}

/// curl's exit code when `--max-filesize` stops a transfer.
const CURL_TOO_LARGE: i32 = 63;

/// What a failed curl run means for the user. `http` is the last status code
/// curl saw (`--write-out %{http_code}`), when it saw one.
fn failure(exit: Option<i32>, http: Option<u16>) -> DownloadError {
    match (exit, http) {
        (Some(CURL_TOO_LARGE), _) => DownloadError::TooLarge,
        // Hugging Face answers 401 for a repository that no longer exists.
        (_, Some(code @ (401 | 403 | 404 | 410 | 451))) => DownloadError::Unavailable(code),
        (_, Some(code @ 500..=599)) => DownloadError::Server(code),
        (exit, _) => DownloadError::Transfer(exit.unwrap_or(-1)),
    }
}

/// The HTTP status curl wrote with `--write-out`, read with a small bound:
/// anything longer, unreadable or not a positive number means none.
fn http_status(path: &Path) -> Option<u16> {
    let bytes = fsx::read_limited(path, 64).ok().flatten()?;
    std::str::from_utf8(&bytes).ok()?.trim().parse::<u16>().ok().filter(|code| *code > 0)
}

async fn transfer(pinned: &Pinned, partial: &Path, log: &Path, cancel: &CancellationToken, progress: &(impl Fn(u64, u64) + Send)) -> Result<(), DownloadError> {
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    let log_bg = log.to_path_buf();
    let status_file = log.with_file_name("download.status");
    let status_bg = status_file.clone();
    let (curl_path, stdout, stderr) = blocking_io(move || {
        if let Some(parent) = log_bg.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let stderr = std::fs::File::create(&log_bg)?;
        let stdout = std::fs::File::create(&status_bg)?;
        let curl_path = curl()?;
        Ok((curl_path, stdout, stderr))
    })
    .await?;
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    let mut command = Command::new(curl_path);
    command
        // First, so that no curlrc file of the account changes what follows.
        .arg("--disable")
        .args(["--fail", "--silent", "--show-error", "--location", "--max-redirs", "10", "--proto", "=https", "--proto-redir", "=https"])
        // A server that stops sending ends the try instead of holding it for ever.
        .args(["--retry", "3", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "--continue-at", "-"])
        // Never more than the pinned file, whatever a server claims or sends.
        .args(["--max-filesize", &pinned.bytes.to_string(), "--write-out", "%{http_code}", "--output"])
        .arg(partial)
        .arg(&pinned.url)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    let mut child = crate::workers::contained(command).spawn()?;
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                crate::workers::end(child.as_mut()).await?;
                return Err(DownloadError::Cancelled);
            }
            () = tokio::time::sleep(POLL) => {}
        }
        let partial_bg = partial.to_path_buf();
        let size = blocking_io(move || Ok(std::fs::metadata(&partial_bg).map_or(0, |m| m.len()))).await?;
        if cancel.is_cancelled() {
            crate::workers::end(child.as_mut()).await?;
            return Err(DownloadError::Cancelled);
        }
        // curl's cap counts this transfer only; a resumed file is checked here too.
        if size > pinned.bytes {
            crate::workers::end(child.as_mut()).await?;
            let partial_bg = partial.to_path_buf();
            blocking_io(move || {
                fsx::remove_if_exists(&partial_bg)?;
                Ok(())
            })
            .await?;
            return Err(DownloadError::TooLarge);
        }
        progress(size, pinned.bytes);
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            let status_bg = status_file;
            let http = blocking_io(move || Ok(http_status(&status_bg)))
            .await?;
            let error = failure(status.code(), http);
            if matches!(error, DownloadError::TooLarge) {
                let partial_bg = partial.to_path_buf();
                blocking_io(move || {
                    fsx::remove_if_exists(&partial_bg)?;
                    Ok(())
                })
                .await?;
            }
            return Err(error);
        }
    }
}

async fn verify(file: &Path, pinned: &Pinned, cancel: &CancellationToken) -> Result<bool, DownloadError> {
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    let (path, expected_bytes, expected_sha, cancel_bg) = (
        file.to_path_buf(),
        pinned.bytes,
        pinned.sha256.clone(),
        cancel.clone(),
    );
    blocking_io(move || {
        if cancel_bg.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        if std::fs::metadata(&path).map_or(0, |m| m.len()) != expected_bytes {
            return Ok(false);
        }
        let hashed = gguf::sha256_file(&path, &cancel_bg);
        if cancel_bg.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        match hashed {
            Ok(sha256) => Ok(sha256 == expected_sha),
            Err(gguf::GgufError::Cancelled) => Err(DownloadError::Cancelled),
            Err(error) => Err(DownloadError::Io(std::io::Error::other(error.to_string()))),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::tests::layout;

    #[test]
    fn the_pinned_default_model_is_an_https_hugging_face_file() {
        let (_folder, layout) = layout();
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reader/translator-lock.json"), layout.lock("translator-lock.json")).unwrap();
        let pinned = default_model(&layout).unwrap();
        assert_eq!(pinned.url, "https://huggingface.co/mradermacher/Huihui-Qwen3.5-9B-abliterated-GGUF/resolve/9f646d7eda193ddf2348134f3bff3d49eed7a2c6/Huihui-Qwen3.5-9B-abliterated.Q4_K_M.gguf");
        assert_eq!((pinned.bytes, pinned.name.as_str()), (5_627_045_248, "Huihui-Qwen3.5-9B-abliterated"));
    }

    #[test]
    fn a_lock_pointing_elsewhere_is_refused() {
        let (_folder, layout) = layout();
        for bad in [r#"{"model":{"repository":"a/../b","revision":"r","file":"m.gguf","sha256":"0","bytes":1,"source":"s"}}"#, r#"{"model":{"repository":"a/b","revision":"r","file":"../m.gguf","sha256":"0000000000000000000000000000000000000000000000000000000000000000","bytes":1,"source":"s"}}"#] {
            std::fs::write(layout.lock("translator-lock.json"), bad).unwrap();
            assert!(matches!(default_model(&layout), Err(DownloadError::Lock)), "{bad}");
        }
    }

    /// Exit codes and statuses seen from Windows curl 8.22 against Hugging Face:
    /// a missing file is 22 + 404, a missing repository is 22 + 401, and the
    /// size cap is 63.
    #[test]
    fn a_failure_says_whether_retrying_can_help() {
        assert!(matches!(failure(Some(22), Some(404)), DownloadError::Unavailable(404)));
        assert!(matches!(failure(Some(22), Some(401)), DownloadError::Unavailable(401)));
        assert!(matches!(failure(Some(22), Some(410)), DownloadError::Unavailable(410)));
        assert!(matches!(failure(Some(63), Some(200)), DownloadError::TooLarge));
        assert!(matches!(failure(Some(22), Some(503)), DownloadError::Server(503)));
        assert!(matches!(failure(Some(6), None), DownloadError::Transfer(6)), "no answer at all: a network problem");
        assert!(matches!(failure(Some(28), Some(200)), DownloadError::Transfer(28)), "timed out mid-transfer");
        assert!(DownloadError::Unavailable(404).to_string().contains("Chọn file GGUF có sẵn"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_complete_verified_file_is_reused_and_a_corrupt_one_is_not_kept() {
        let folder = tempfile::tempdir().unwrap();
        let content = b"gguf bytes";
        let sha256 = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(content));
        let pinned = Pinned { url: "https://example.invalid/m.gguf".into(), file: "m.gguf".into(), sha256, bytes: 10, name: "m".into() };
        std::fs::write(folder.path().join("m.gguf"), content).unwrap();
        let log = folder.path().join("log");
        let found = fetch(&pinned, folder.path(), &log, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert_eq!(found, folder.path().join("m.gguf"));

        // A partial of the right size but wrong content: verified, rejected, deleted.
        let other = Pinned { file: "n.gguf".into(), ..pinned };
        std::fs::write(folder.path().join("n.gguf.partial"), b"0123456789").unwrap();
        assert!(matches!(fetch(&other, folder.path(), &log, &CancellationToken::new(), |_, _| {}).await, Err(DownloadError::Corrupt)));
        assert!(!folder.path().join("n.gguf.partial").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_after_verify_before_rename_returns_cancelled_and_keeps_partial() {
        let folder = tempfile::tempdir().unwrap();
        let content = b"gguf bytes";
        let sha256 = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(content));
        let pinned = Pinned {
            url: "https://example.invalid/m.gguf".into(),
            file: "m.gguf".into(),
            sha256,
            bytes: 10,
            name: "m".into(),
        };
        std::fs::write(folder.path().join("m.gguf.partial"), content).unwrap();
        let log = folder.path().join("log");
        let cancel = CancellationToken::new();
        let hook_cancel = cancel.clone();

        let result = fetch_with_hook(&pinned, folder.path(), &log, &cancel, |_, _| {}, move || {
            hook_cancel.cancel();
        })
        .await;

        assert!(matches!(result, Err(DownloadError::Cancelled)), "expected Cancelled, got {result:?}");
        assert!(folder.path().join("m.gguf.partial").exists(), "partial file must remain for resume");
        assert!(!folder.path().join("m.gguf").exists(), "target file must not be renamed after cancel");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_after_verifying_existing_target_returns_cancelled() {
        let folder = tempfile::tempdir().unwrap();
        let content = b"gguf bytes";
        let sha256 = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(content));
        let pinned = Pinned {
            url: "https://example.invalid/m.gguf".into(),
            file: "m.gguf".into(),
            sha256,
            bytes: 10,
            name: "m".into(),
        };
        std::fs::write(folder.path().join("m.gguf"), content).unwrap();
        let log = folder.path().join("log");
        let cancel = CancellationToken::new();
        let hook_cancel = cancel.clone();

        let result = fetch_with_hook(&pinned, folder.path(), &log, &cancel, |_, _| {}, move || {
            hook_cancel.cancel();
        })
        .await;

        assert!(matches!(result, Err(DownloadError::Cancelled)), "expected Cancelled, got {result:?}");
    }

    /// `http_status` reads a bounded status file (<= 64 bytes) and parses
    /// a positive `u16`, returning `None` for oversized, zero, invalid, or
    /// missing files.
    #[test]
    fn http_status_reads_bounded_positive_status_code() {
        let folder = tempfile::tempdir().unwrap();
        let ok_path = folder.path().join("ok.status");
        std::fs::write(&ok_path, "404\n").unwrap();
        assert_eq!(http_status(&ok_path), Some(404));

        let padded_path = folder.path().join("padded.status");
        let mut padded = b"404".to_vec();
        padded.extend(std::iter::repeat_n(b' ', 100));
        std::fs::write(&padded_path, padded).unwrap();
        assert_eq!(http_status(&padded_path), None);

        let zero_path = folder.path().join("zero.status");
        std::fs::write(&zero_path, "0").unwrap();
        assert_eq!(http_status(&zero_path), None);

        let abc_path = folder.path().join("abc.status");
        std::fs::write(&abc_path, "abc").unwrap();
        assert_eq!(http_status(&abc_path), None);

        let missing_path = folder.path().join("missing.status");
        assert_eq!(http_status(&missing_path), None);
    }
}
