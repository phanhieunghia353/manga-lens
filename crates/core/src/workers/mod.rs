//! The model workers: three Python services and llama-server, owned by the app.
//!
//! - Each worker is started only if its port is free; a process the app did not
//!   start is never adopted or stopped.
//! - Each runs in a job object (Windows) or process group (Unix) that is killed
//!   as a whole on stop, on drop, and on Windows when the app itself dies.
//! - A secret made for this app run is passed to the Python workers through the
//!   environment (never the command line, which other users can list) and sent
//!   back on every request. llama-server gets its own key through `--api-key-file`.
//! - stdout is discarded and stderr goes to `.runtime/logs/<worker>.stderr.log`.

mod client;
pub mod proof;
mod supervisor;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use crate::i18n::Msg;
use crate::text::{Text, arg, say};
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

/// A command in its own job object (Windows) or process group (Unix), without a
/// console window, killed with its whole tree on drop. Also used for downloads.
pub(crate) fn contained(command: Command) -> process_wrap::tokio::CommandWrap {
    platform::wrap(command)
}

use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use process_wrap::tokio::ChildWrapper;
use serde_json::Value;
use thiserror::Error;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub use client::{HttpError, LlamaBackend, PostTarget, SECRET_HEADER, WorkerClient};
pub use supervisor::{Bundled, Load, MODEL_ALIAS, Observer, Plan, RESTORER_DEVICE, Supervisor, TranslatorDevice, translator_device};

/// Environment variable read once by `reader/service.py`.
pub const SECRET_ENV: &str = "MANGA_LENS_WORKER_SECRET";

/// A random value for one app run: 244 random bits from the OS generator (two UUID v4).
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn new() -> Self {
        Self(format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()))
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Default for Secret {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(…)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkerId {
    Detector,
    Ocr,
    Restorer,
    Translator,
}

/// The workers whose GPU failed in use since the last start: they stay on the CPU
/// until the next one. Pages set it, the app reads it to say so.
#[derive(Debug, Default)]
pub struct LostGpu(AtomicU8);

impl LostGpu {
    const fn bit(worker: WorkerId) -> u8 {
        match worker {
            WorkerId::Detector => 1,
            WorkerId::Ocr => 2,
            WorkerId::Restorer => 4,
            WorkerId::Translator => 8,
        }
    }

    pub fn mark(&self, worker: WorkerId) {
        self.0.fetch_or(Self::bit(worker), Ordering::Relaxed);
    }

    #[must_use]
    pub fn lost(&self, worker: WorkerId) -> bool {
        self.bits() & Self::bit(worker) != 0
    }

    /// All of them as one value: 0 when no GPU was lost.
    #[must_use]
    pub fn bits(&self) -> u8 {
        self.0.load(Ordering::Relaxed)
    }
}

impl WorkerId {
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::Detector => say(&Text::TextDetection2),
            Self::Ocr => "OCR".to_owned(),
            Self::Restorer => say(&Text::BackgroundRestoration2),
            Self::Translator => say(&Text::TranslationModel3),
        }
    }

    #[must_use]
    pub const fn log_name(self) -> &'static str {
        match self {
            Self::Detector => "detector",
            Self::Ocr => "ocr",
            Self::Restorer => "restorer",
            Self::Translator => "translator",
        }
    }

    /// Fixed internal ports.
    #[must_use]
    pub const fn port(self) -> u16 {
        match self {
            Self::Detector => 18872,
            Self::Ocr => 18873,
            Self::Restorer => 18874,
            Self::Translator => 18881,
        }
    }
}

/// The worker's name in the language of the moment it is shown, so an error
/// that names a worker is shown in the language chosen since.
impl fmt::Display for WorkerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

/// How to start one worker. `Debug` hides environment values: they carry the secret.
#[derive(Clone)]
pub struct Spec {
    pub id: WorkerId,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub port: u16,
    pub log: PathBuf,
    pub ready_timeout: Duration,
}

impl fmt::Debug for Spec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&OsString> = self.env.iter().map(|(name, _)| name).collect();
        f.debug_struct("Spec")
            .field("id", &self.id)
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &names)
            .field("port", &self.port)
            .field("log", &self.log)
            .field("ready_timeout", &self.ready_timeout)
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum WorkerError {
    #[error("{}", say(&Text::InternalPortUsedByAnotherProgram { port: arg(&.port), name: arg(&.name) }))]
    PortBusy { name: WorkerId, port: u16 },
    #[error("{}", say(&Text::CouldNotRunExtractWholeManga { name: arg(&.name), reason: arg(&.reason) }))]
    Spawn { name: WorkerId, reason: String },
    /// `reason` is what the worker itself said last ([`exit_reason`]), when it said anything.
    #[error("{}", exited_message(*.name, .reason.as_deref(), .log))]
    Exited { name: WorkerId, log: String, reason: Option<String> },
    #[error("{}", say(&Text::NotReadyAfterSecondsSee { name: arg(&.name), seconds: arg(&.seconds), log: arg(&.log) }))]
    Timeout { name: WorkerId, seconds: u64, log: String },
    #[error("{}", say(&Text::CouldNotStop { name: arg(&.name), reason: arg(&.reason) }))]
    Stop { name: WorkerId, reason: Msg },
    #[error("{}", say(&Text::InternalPortAnsweredByAnotherProgram { port: arg(&.port), name: arg(&.name) }))]
    Impostor { name: WorkerId, port: u16 },
    #[error("{}", say(&Text::CouldNotVerifyWhichProgramHolds2 { port: arg(&.port), name: arg(&.name) }))]
    OwnerUnknown { name: WorkerId, port: u16 },
    #[error("{}", say(&Text::NoUsableGpuChooseAutomaticCpu { name: arg(&.name) }))]
    NoGpu { name: WorkerId },
    #[error("{}", say(&Text::CouldNotConfirmRunningGpuDevice { name: arg(&.name) }))]
    GpuUnconfirmed { name: WorkerId },
    #[error("{}", say(&Text::CouldNotConfirmRunningGpuChoose { name: arg(&.name) }))]
    StageGpuUnconfirmed { name: WorkerId },
    #[error("{}", say(&Text::TranslationModelFileChangedGoneSince))]
    StaleGguf,
    #[error("{}", say(&Text::TranslationModelFileOpenWritingAnother))]
    GgufBusy,
    #[error("{0}")]
    Setup(Msg),
    #[error("{}", say(&Text::Cancelled))]
    Cancelled,
}

pub(crate) const POLL: Duration = Duration::from_millis(150);
const PORT_RELEASE: Duration = Duration::from_secs(5);

/// Whether something listens on a loopback port. A listener accepts within well
/// under a millisecond; a closed port is not refused at once on Windows, which
/// retries the connection for about two seconds. A short wait tells them apart
/// without paying those seconds on every check.
pub async fn port_open(port: u16) -> bool {
    matches!(tokio::time::timeout(Duration::from_millis(150), tokio::net::TcpStream::connect(("127.0.0.1", port))).await, Ok(Ok(_)))
}

/// A started, ready worker. Dropping it kills the worker and its children.
#[derive(Debug)]
pub struct Process {
    id: WorkerId,
    port: u16,
    log: PathBuf,
    child: Box<dyn ChildWrapper>,
    health: Value,
}

impl Process {
    #[must_use]
    pub const fn id(&self) -> WorkerId {
        self.id
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Where this worker writes its stderr log.
    #[must_use]
    pub fn log(&self) -> &Path {
        &self.log
    }

    /// The process ended on its own (crash, killed from outside).
    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// The `/health` answer that reported it ready.
    #[must_use]
    pub const fn health(&self) -> &Value {
        &self.health
    }

    /// Kills the worker with its whole process tree and waits until its port is free.
    ///
    /// # Errors
    /// The process tree could not be ended, or the port stayed open.
    pub async fn stop(mut self) -> Result<(), WorkerError> {
        let name = self.id;
        end(self.child.as_mut()).await.map_err(|error| WorkerError::Stop { name, reason: Msg::capture(|| error.to_string()) })?;
        let deadline = Instant::now() + PORT_RELEASE;
        while port_open(self.port).await {
            if Instant::now() >= deadline {
                return Err(WorkerError::Stop { name, reason: Msg::capture(|| say(&Text::PortStillOpen { port: arg(&self.port) })) });
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        Ok(())
    }
}

/// Who listens on a worker's port, as far as the system can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Listener {
    /// Only the process this app started.
    Ours,
    /// Some other process: never send it anything.
    Other,
    /// Windows could not read its listener table, or nobody listens right now:
    /// nothing is sent, and the caller may ask again.
    Unknown,
}

/// Who listens on `port`, expecting `pid`. Windows names the owning process;
/// systems without that table rely on the proof and start checks.
pub(crate) fn listener(port: u16, pid: u32) -> Listener {
    classify(manga_lens_sys::tcp_listeners(port), pid, cfg!(windows))
}

fn classify(owners: Option<Vec<u32>>, pid: u32, table_expected: bool) -> Listener {
    match owners {
        Some(owners) if owners.is_empty() => Listener::Unknown,
        Some(owners) if owners.iter().all(|owner| *owner == pid) => Listener::Ours,
        Some(_) => Listener::Other,
        // Fail closed where the table should exist: a program flooding it must not get through.
        None if table_expected => Listener::Unknown,
        None => Listener::Ours,
    }
}

fn ready(id: WorkerId, health: &Value) -> bool {
    let ok = health.get("ready").and_then(Value::as_bool) == Some(true) || health.get("status").and_then(Value::as_str) == Some("ok");
    // The restorer service answers ready even when LaMa failed to load.
    ok && (id != WorkerId::Restorer || health.pointer("/restoration/ready").and_then(Value::as_bool) == Some(true))
}

/// Starts a worker and waits until `/health` reports it ready.
///
/// # Errors
/// [`WorkerError`]; the worker is killed again on every error.
pub async fn launch(spec: &Spec, client: &WorkerClient, cancel: &CancellationToken) -> Result<Process, WorkerError> {
    let name = spec.id;
    if port_open(spec.port).await {
        return Err(WorkerError::PortBusy { name, port: spec.port });
    }
    let shown_log = spec.log.display().to_string();
    let spawn_error = |reason: String| WorkerError::Spawn { name, reason };
    if let Some(folder) = spec.log.parent() {
        std::fs::create_dir_all(folder).map_err(|error| spawn_error(error.to_string()))?;
    }
    crate::fsx::remove_if_exists(&spec.log).map_err(|error| spawn_error(error.to_string()))?;
    let log = crate::fsx::create_new_private(&spec.log).map_err(|error| spawn_error(error.to_string()))?;

    let mut command = Command::new(&spec.program);
    command.args(&spec.args).current_dir(&spec.cwd).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(log));
    // The secret is for the Python workers alone; never inherit one from outside.
    command.env_remove(SECRET_ENV);
    command.envs(spec.env.iter().map(|(key, value)| (key, value)));
    // The port probe and the log file can take a while: a cancel that came
    // meanwhile must not start a worker (llama-server may map a multi-GB model).
    if cancel.is_cancelled() {
        return Err(WorkerError::Cancelled);
    }
    let mut child = contained(command).spawn().map_err(|error| spawn_error(error.to_string()))?;

    let deadline = Instant::now() + spec.ready_timeout;
    // The last look at the port could not tell who holds it.
    let mut unverified;
    let failure = loop {
        if cancel.is_cancelled() {
            break WorkerError::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => {
                // The reason goes first: the window may cut the long log path short.
                let reason = log_reason(&spec.log).await;
                break WorkerError::Exited { name, log: shown_log, reason };
            }
            Ok(None) => {}
        }
        // Ask only once the port listens: a refused connect costs seconds on Windows.
        // Who listens is checked first, and again by `health` itself: the
        // translator's health request carries its key, which a program that raced
        // llama-server to the port must never see.
        unverified = false;
        if port_open(spec.port).await {
            let Some(pid) = child.id() else {
                let reason = log_reason(&spec.log).await;
                break WorkerError::Exited { name, log: shown_log, reason };
            };
            match listener(spec.port, pid) {
                Listener::Other => break WorkerError::Impostor { name, port: spec.port },
                Listener::Unknown => unverified = true,
                Listener::Ours => {
                    client.register(spec.port, pid);
                    match client.health(spec.id, spec.port).await {
                        // Still the same live process: it may have exited while answering.
                        Ok(health) if ready(spec.id, &health) && matches!(child.try_wait(), Ok(None)) => {
                            return Ok(Process { id: spec.id, port: spec.port, log: spec.log.clone(), child, health });
                        }
                        // It answered and exited: the top of the loop reports that, before any deadline.
                        Ok(health) if ready(spec.id, &health) => continue,
                        Err(HttpError::Unproven) => break WorkerError::Impostor { name, port: spec.port },
                        Err(HttpError::OwnerUnknown) => unverified = true,
                        _ => {}
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            break if unverified {
                WorkerError::OwnerUnknown { name, port: spec.port }
            } else {
                WorkerError::Timeout { name, seconds: spec.ready_timeout.as_secs(), log: shown_log }
            };
        }
        tokio::select! {
            () = cancel.cancelled() => {}
            () = tokio::time::sleep(POLL) => {}
        }
    };
    client.unregister(spec.port);
    if let Err(error) = end(child.as_mut()).await {
        tracing::warn!(%error, worker = spec.id.log_name(), "worker that failed to start was not killed cleanly");
    }
    Err(failure)
}

/// The end of a worker log is enough for its last words; logs at llama.cpp's
/// verbosity 4 run to megabytes.
const LOG_TAIL: u64 = 16 * 1024;
/// Longest reason shown in the window.
const REASON_CHARS: usize = 240;

fn exited_message(name: WorkerId, reason: Option<&str>, log: &str) -> String {
    match reason {
        Some(reason) => say(&Text::CouldNotLoadDetails { name: arg(&name), reason: arg(&reason), log: arg(&log) }),
        None => say(&Text::StoppedWhileLoadingSee { name: arg(&name), log: arg(&log) }),
    }
}

/// What a worker said last before it stopped, for the window: the message of
/// its last Python exception (`ValueError: Manga OCR chưa có GPU…` gives the
/// text after the colon), or else its last line that names an error and says
/// what it was (how llama-server reports a model it cannot load). `None` when the log says
/// neither, as when a process is killed.
#[must_use]
pub fn exit_reason(log: &str) -> Option<String> {
    let lines: Vec<&str> = log.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let python = lines.iter().rev().find_map(|line| {
        let (kind, message) = line.split_once(": ")?;
        let named = !kind.is_empty() && kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
        (named && (kind.ends_with("Error") || kind.ends_with("Exception"))).then_some(message)
    });
    let reason = python.or_else(|| {
        lines.iter().rev().find_map(|line| {
            // "llama_model_load: error loading model: …" -> "error loading model: …".
            // ASCII lowercasing keeps every byte offset.
            // Only a line that goes on to say what failed: "…loading error" alone does not.
            let at = line.to_ascii_lowercase().find("error")?;
            line.get(at..).filter(|rest| rest.contains(": "))
        })
    })?;
    let reason = reason.trim().trim_end_matches(['.', '。']).trim_end();
    if reason.is_empty() {
        return None;
    }
    let mut shown: String = reason.chars().take(REASON_CHARS).collect();
    if reason.chars().nth(REASON_CHARS).is_some() {
        shown.push('…');
    }
    Some(shown)
}

/// The tail of a worker log, read off the async runtime.
pub(crate) async fn log_reason(log: &Path) -> Option<String> {
    let path = log.to_path_buf();
    let tail = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        let mut file = std::fs::File::open(&path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(LOG_TAIL)))?;
        let mut bytes = Vec::new();
        file.take(LOG_TAIL).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    });
    match tail.await {
        Ok(Ok(text)) => exit_reason(&text),
        Ok(Err(error)) => {
            tracing::warn!(%error, "worker log could not be read for its exit reason");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "reading the worker log did not finish");
            None
        }
    }
}

/// How long ending a process tree may take before it counts as failed.
const END_TIMEOUT: Duration = Duration::from_secs(10);

/// Ends a contained process with its whole tree, and returns once it is gone.
///
/// Never `ChildWrapper::kill`/`wait`: on Windows, process-wrap's `try_wait`
/// drains the job object's completion port, so once a process was polled (the
/// app polls workers every second, and downloads and launches poll too) `wait`
/// can block forever on an "all processes ended" message that was already
/// consumed (which would otherwise hang restarts after a worker crash).
///
/// # Errors
/// The tree could not be ended, or the process was still there after [`END_TIMEOUT`].
pub(crate) async fn end(child: &mut dyn ChildWrapper) -> std::io::Result<()> {
    if let Err(error) = child.start_kill() {
        // Nothing left to end is fine; a live process that cannot be ended is not.
        if child.try_wait()?.is_none() {
            return Err(error);
        }
    }
    let deadline = Instant::now() + END_TIMEOUT;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, say(&Text::ProcessStillRunningAfterSeconds { seconds: arg(&END_TIMEOUT.as_secs()) })));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Who listens, decided from what the system reports.
    #[test]
    fn an_owner_that_cannot_be_verified_is_never_trusted_where_it_should_be() {
        use super::{Listener, classify};
        assert_eq!(classify(Some(vec![7]), 7, true), Listener::Ours);
        assert_eq!(classify(Some(vec![7, 7]), 7, true), Listener::Ours, "IPv4 on two addresses");
        assert_eq!(classify(Some(vec![7, 8]), 7, true), Listener::Other, "a second program on the port");
        assert_eq!(classify(Some(vec![8]), 7, true), Listener::Other);
        assert_eq!(classify(Some(vec![]), 7, true), Listener::Unknown, "nobody listens right now");
        assert_eq!(classify(None, 7, true), Listener::Unknown, "the table could not be read");
        assert_eq!(classify(None, 7, false), Listener::Ours, "no table on this system");
    }

    use super::*;

    /// The OCR worker's log when GPU was chosen for Manga OCR on a machine
    /// without CUDA, and llama.cpp's log for a bad GGUF.
    const PYTHON: &str = "Loading weights: 100%|##########| 271/271\nTraceback (most recent call last):\n  File \"C:\\Example\\app\\reader\\launch_local.py\", line 6, in <module>\n    runpy.run_path(str(script),run_name='__main__')\n  File \"C:\\Example\\app\\reader\\service.py\", line 71, in __init__\n    if component=='ocr' and selected['device']=='gpu' and self.device=='cpu':raise ValueError('Manga OCR chưa có GPU tương thích trong bộ chạy này. Chọn CPU hoặc OCR khác.')\n                                                                             ^^^^^^^^^^^^^^^^\nValueError: Manga OCR chưa có GPU tương thích trong bộ chạy này. Chọn CPU hoặc OCR khác.\n";
    const LLAMA: &str = "llama_model_loader: loaded meta data with 40 key-value pairs\nllama_model_load: error loading model: tensor 'blk.3.ffn_up.weight' data is not within the file bounds, model is corrupted or incomplete\nllama_model_load_from_file_impl: failed to load model\nmain: exiting due to model loading error\n";

    #[test]
    fn a_worker_that_stops_says_why() {
        assert_eq!(exit_reason(PYTHON).as_deref(), Some("Manga OCR chưa có GPU tương thích trong bộ chạy này. Chọn CPU hoặc OCR khác"));
        assert_eq!(exit_reason(LLAMA).as_deref(), Some("error loading model: tensor 'blk.3.ffn_up.weight' data is not within the file bounds, model is corrupted or incomplete"));
        assert_eq!(exit_reason("Loading weights: 100%\nUserWarning: something is deprecated\n"), None);
        assert_eq!(exit_reason(""), None);
        let long = format!("RuntimeError: {}", "x".repeat(400));
        let shown = exit_reason(&long).unwrap();
        assert_eq!((shown.chars().count(), shown.ends_with('…')), (REASON_CHARS + 1, true));
        let message = WorkerError::Exited { name: WorkerId::Ocr, log: "C:\\x\\ocr.stderr.log".into(), reason: exit_reason(PYTHON) }.to_string();
        assert!(message.starts_with("OCR không nạp được: Manga OCR chưa có GPU tương thích"), "{message}");
        assert!(message.ends_with("OCR khác. Chi tiết trong C:\\x\\ocr.stderr.log."), "{message}");
        assert_eq!(WorkerError::Exited { name: WorkerId::Ocr, log: "l".into(), reason: None }.to_string(), "OCR dừng trong lúc nạp. Xem l.");
    }

    /// A command that exits at once, and one that keeps running (no network: a pause).
    fn quick() -> Command {
        if cfg!(windows) {
            let mut command = Command::new(std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from).join(r"System32\cmd.exe"));
            command.args(["/d", "/c", "exit 0"]);
            command
        } else {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "exit 0"]);
            command
        }
    }

    fn slow() -> Command {
        if cfg!(windows) {
            // timeout.exe quits at once without a console; Start-Sleep does not.
            let mut command = Command::new(std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
            command.args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 60"]).stdin(Stdio::null()).stdout(Stdio::null());
            command
        } else {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "sleep 60"]);
            command
        }
    }

    #[tokio::test]
    async fn ending_a_process_that_already_exited_and_was_polled_returns() {
        let mut child = contained(quick()).spawn().expect("spawn");
        // Poll the way the app watches its workers: this drains the job's messages.
        let started = Instant::now();
        while child.try_wait().expect("try_wait").is_none() {
            assert!(started.elapsed() < Duration::from_secs(10), "the quick command never ended");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for _ in 0..5 {
            assert!(child.try_wait().expect("try_wait").is_some());
        }
        let ended = tokio::time::timeout(Duration::from_secs(5), end(child.as_mut())).await;
        assert!(matches!(ended, Ok(Ok(()))), "end() must not wait on a drained job: {ended:?}");
    }

    #[tokio::test]
    async fn ending_a_running_process_stops_it() {
        let mut child = contained(slow()).spawn().expect("spawn");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(child.try_wait().expect("try_wait").is_none(), "the slow command must still run");
        let ended = tokio::time::timeout(Duration::from_secs(15), end(child.as_mut())).await;
        assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
        assert!(child.try_wait().expect("try_wait").is_some());
    }
}
