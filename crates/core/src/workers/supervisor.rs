//! Starts and stops the workers a configuration needs, and tests changed stages
//! for the Save transaction ([`crate::save::Runtime`]).

use crate::text::{Text, arg, say};
use crate::i18n::Msg;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{LlamaBackend, LostGpu, Process, SECRET_ENV, Secret, Spec, WorkerClient, WorkerError, WorkerId, launch};
use crate::gguf::{self, Freshness, Gguf, GgufError};
use crate::identity::{Actual, Running};
use crate::jobs::Generation;
use crate::paths::Layout;
use crate::save::{Runtime, RuntimeError, Target, Verify};
use crate::settings::{Device, Translator};
use crate::translator;

const PYTHON_READY: Duration = Duration::from_secs(180);
/// A multi-GB GGUF can take minutes to map from a slow disk.
const LLAMA_READY: Duration = Duration::from_secs(300);
/// The model name sent in chat requests; llama-server serves one model under it.
pub const MODEL_ALIAS: &str = "manga-lens";

/// What to run for a configuration. [`Bundled`] is the real one; tests supply fakes.
pub trait Plan: Send + Sync + 'static {
    /// Workers in start order. Only a local target has a llama worker.
    ///
    /// # Errors
    /// A bundled program is missing.
    fn specs(&self, target: &Target, client: &WorkerClient) -> Result<Vec<Spec>, WorkerError>;
}

/// The workers of a portable installation.
pub struct Bundled {
    pub layout: Layout,
}

impl Bundled {
    fn python(&self, id: WorkerId, script: &str, component: &str, client: &WorkerClient) -> Result<Spec, WorkerError> {
        let layout = &self.layout;
        let python = layout.python();
        if !python.is_file() {
            return Err(WorkerError::Setup(Msg::capture(|| say(&Text::BundledPythonRuntimeMissingExtractWhole))));
        }
        let libraries = serde_json::to_string(&[layout.site_packages()]).map_err(|error| WorkerError::Setup(Msg::capture(|| error.to_string())))?;
        // -I: ignore PYTHON* variables and the user's site-packages; launch_local.py
        // adds the bundled libraries itself. -X utf8 replaces PYTHONUTF8.
        let mut args: Vec<OsString> = ["-I", "-B", "-u", "-X", "utf8"].map(OsString::from).into();
        args.extend([layout.reader("launch_local.py").into_os_string(), libraries.into(), layout.reader(script).into_os_string()]);
        args.extend(["--port".into(), id.port().to_string().into(), "--component".into(), component.into()]);
        Ok(Spec {
            id,
            program: python,
            args,
            cwd: layout.root().to_path_buf(),
            env: vec![(SECRET_ENV.into(), client.secret().expose().into())],
            port: id.port(),
            log: layout.logs().join(format!("{}.stderr.log", id.log_name())),
            ready_timeout: PYTHON_READY,
        })
    }

    fn llama(&self, translator: &Translator, client: &WorkerClient) -> Result<Spec, WorkerError> {
        let layout = &self.layout;
        let server = find_llama(&layout.llama())?;
        let key_file = layout.runtime().join("translator").join("auth-token");
        crate::fsx::write_atomic(&key_file, format!("{}\n", client.llama_key().expose()).as_bytes())
            .map_err(|error| WorkerError::Setup(Msg::capture(|| say(&Text::CouldNotWriteKeyTranslationModel { error: arg(&error) }))))?;
        let options = translator.options;
        let gpu_layers = if options.device == Device::Cpu { "0" } else { "99" };
        let port = WorkerId::Translator.port().to_string();
        let context = options.context_size.to_string();
        let mut args: Vec<OsString> = vec!["--model".into(), translator.gguf.path.clone().into_os_string(), "--alias".into(), MODEL_ALIAS.into()];
        args.extend(["--host", "127.0.0.1", "--port", &port, "--ctx-size", &context].map(OsString::from));
        args.extend(["--api-key-file".into(), key_file.into_os_string()]);
        // Inference tuning arguments for llama-server.
        let tuning = ["--parallel", "1", "--threads", "6", "--threads-batch", "8", "--batch-size", "512", "--ubatch-size", "256", "--gpu-layers", gpu_layers];
        args.extend(tuning.map(OsString::from));
        args.extend(["--jinja", "--reasoning", "off", "--offline", "--no-webui"].map(OsString::from));
        // Level 4 adds the load lines that say which device holds the model
        // ([`translator_device`]). The log never
        // holds the text to translate nor the answer, about 2.7 KB per request,
        // and it is recreated at each start.
        args.extend(["--log-verbosity", "4"].map(OsString::from));
        Ok(Spec {
            id: WorkerId::Translator,
            program: server,
            args,
            cwd: layout.root().to_path_buf(),
            env: Vec::new(),
            port: WorkerId::Translator.port(),
            log: layout.logs().join("translator.stderr.log"),
            ready_timeout: LLAMA_READY,
        })
    }
}

/// Where the restorer's `/health` names the device it runs on.
pub const RESTORER_DEVICE: &str = "/restoration/execution/device";

/// Exactly one `llama-server` in the bundled folder, at most three levels deep.
fn find_llama(folder: &Path) -> Result<PathBuf, WorkerError> {
    let missing = || WorkerError::Setup(Msg::capture(|| say(&Text::ExactlyOneBundledLlamaServerExpected)));
    let mut found = Vec::new();
    let mut folders = vec![(folder.to_path_buf(), 0)];
    while let Some((current, depth)) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let name = entry.file_name();
            if kind.is_dir() && depth < 3 {
                folders.push((entry.path(), depth + 1));
            } else if kind.is_file() && (name == "llama-server.exe" || name == "llama-server") {
                found.push(entry.path());
            }
        }
    }
    match found.as_slice() {
        [one] => Ok(one.clone()),
        _ => Err(missing()),
    }
}

impl Plan for Bundled {
    fn specs(&self, target: &Target, client: &WorkerClient) -> Result<Vec<Spec>, WorkerError> {
        let mut specs = vec![
            self.python(WorkerId::Detector, "ctd_service.py", "detector", client)?,
            self.python(WorkerId::Ocr, "service.py", "ocr", client)?,
        ];
        if target.settings.restoration {
            let mut spec = self.python(WorkerId::Restorer, "ctd_service.py", "restorer", client)?;
            spec.args.extend(["--restorer-device", target.settings.restorer_device.id()].map(OsString::from));
            specs.push(spec);
        }
        if let Some(translator) = target.local() {
            specs.push(self.llama(translator, client)?);
        }
        Ok(specs)
    }
}

/// Where llama-server put the model, read from its load log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslatorDevice {
    /// Layers on the GPU, of `layers`.
    pub offloaded: u32,
    pub layers: u32,
    /// The GPU's name, when some layers are on it.
    pub name: Option<String>,
}

impl TranslatorDevice {
    #[must_use]
    pub const fn actual(&self) -> Actual {
        if self.offloaded > 0 { Actual::Gpu } else { Actual::Cpu }
    }
}

/// Maximum prefix of llama-server's stderr log read to determine the device
/// (the model load lines are at the beginning of the file).
const TRANSLATOR_LOG_HEAD: u64 = 16 * 1024 * 1024;

/// Recognized GPU backend prefixes reported by llama.cpp.
/// Host-pinned variants (`*_Host`) are counted as CPU/host buffers, not GPU.
fn is_gpu_backend(id: &str) -> bool {
    const BACKENDS: [&str; 6] = ["Vulkan", "CUDA", "ROCm", "SYCL", "Metal", "OpenCL"];
    !id.ends_with("_Host") && BACKENDS.iter().any(|prefix| id.starts_with(prefix))
}

fn is_cpu_buffer(id: &str) -> bool {
    id.starts_with("CPU") || id.ends_with("_Host")
}

/// Parses `<ID> (<name>)...` after `"using device "`.
fn parse_device_line(rest: &str) -> Option<(&str, String)> {
    let (before, _) = rest.split_once('(')?;
    let id = before.trim();
    if id.is_empty() || id.chars().any(char::is_whitespace) {
        return None;
    }
    Some((id, parenthesized(rest)?))
}

/// Parses `= <size> ...` after `" model buffer size"`.
/// `Some(true)` = positive buffer, `Some(false)` = zero-sized (ignored),
/// `None` = missing, malformed, non-finite, or negative.
fn parse_buffer_positive(after: &str) -> Option<bool> {
    let (_, rhs) = after.split_once('=')?;
    let size: f64 = rhs.split_whitespace().next()?.parse().ok()?;
    if !size.is_finite() || size < 0.0 {
        return None;
    }
    Some(size > 0.0)
}

enum Counts {
    Missing,
    Invalid,
    Valid(u32, u32),
}

enum LogAnalysis {
    /// Confirmed GPU (`offloaded > 0`) or CPU (`offloaded == 0`).
    Confirmed(TranslatorDevice),
    /// No layer count line and no contradicting GPU/unknown/invalid buffer lines.
    Missing,
    /// Contradictory, malformed, incomplete, or unknown-backend lines.
    Unclear,
}

fn analyze_translator_log(log: &str) -> LogAnalysis {
    let mut devices: HashMap<&str, String> = HashMap::new();
    let mut counts = Counts::Missing;
    let mut gpu_buffers: HashSet<&str> = HashSet::new();
    let mut has_cpu_buffer = false;
    let mut has_unknown_buffer = false;
    let mut invalid_buffer = false;

    for line in log.lines() {
        if let Some((_, rest)) = line.split_once("using device ") {
            if let Some((id, name)) = parse_device_line(rest) {
                devices.insert(id, name);
            }
        } else if let Some((_, rest)) = line.split_once("offloaded ")
            && let Some((numbers, _)) = rest.split_once(" layers to GPU")
        {
            let parsed = numbers
                .split_once('/')
                .and_then(|(done, total)| done.trim().parse::<u32>().ok().zip(total.trim().parse::<u32>().ok()))
                .filter(|&(done, total)| total > 0 && done <= total);
            counts = match (counts, parsed) {
                (Counts::Missing, Some((done, total))) => Counts::Valid(done, total),
                (Counts::Valid(prev_done, prev_total), Some((done, total))) if (prev_done, prev_total) == (done, total) => Counts::Valid(done, total),
                _ => Counts::Invalid,
            };
        } else if let Some((before, after)) = line.split_once(" model buffer size") {
            match (before.split_whitespace().last(), parse_buffer_positive(after)) {
                (Some(id), Some(true)) => {
                    if is_cpu_buffer(id) {
                        has_cpu_buffer = true;
                    } else if is_gpu_backend(id) {
                        gpu_buffers.insert(id);
                    } else {
                        has_unknown_buffer = true;
                    }
                }
                (Some(_), Some(false)) => {}
                _ => invalid_buffer = true,
            }
        }
    }

    if invalid_buffer || has_unknown_buffer {
        return LogAnalysis::Unclear;
    }
    match counts {
        Counts::Invalid => LogAnalysis::Unclear,
        Counts::Missing => {
            if gpu_buffers.is_empty() { LogAnalysis::Missing } else { LogAnalysis::Unclear }
        }
        Counts::Valid(0, layers) => {
            if gpu_buffers.is_empty() {
                LogAnalysis::Confirmed(TranslatorDevice { offloaded: 0, layers, name: None })
            } else {
                LogAnalysis::Unclear
            }
        }
        Counts::Valid(offloaded, layers) => {
            if gpu_buffers.is_empty() {
                if has_cpu_buffer {
                    LogAnalysis::Confirmed(TranslatorDevice { offloaded: 0, layers, name: None })
                } else {
                    LogAnalysis::Unclear
                }
            } else if gpu_buffers.iter().all(|id| devices.contains_key(id)) {
                let name = (gpu_buffers.len() == 1).then(|| gpu_buffers.iter().next().and_then(|id| devices.get(id)).cloned()).flatten();
                LogAnalysis::Confirmed(TranslatorDevice { offloaded, layers, name })
            } else {
                LogAnalysis::Unclear
            }
        }
    }
}

/// What [`read_translator_log`] found: the decoded head, or a log longer than
/// [`TRANSLATOR_LOG_HEAD`], whose device lines may lie past what was read.
enum TranslatorLog {
    Read(String),
    Truncated,
}

/// Reads up to [`TRANSLATOR_LOG_HEAD`] bytes of llama-server's stderr log off
/// the async runtime, decoding lossily so non-UTF-8 bytes never hide device lines.
/// `None` when the file cannot be read.
async fn read_translator_log(path: PathBuf) -> Option<TranslatorLog> {
    let read = tokio::task::spawn_blocking(move || -> std::io::Result<TranslatorLog> {
        let file = std::fs::File::open(&path)?;
        let mut bytes = Vec::new();
        // One byte past the limit tells a log that ends there from a longer one.
        file.take(TRANSLATOR_LOG_HEAD.saturating_add(1)).read_to_end(&mut bytes)?;
        if u64::try_from(bytes.len()).map_or(true, |read| read > TRANSLATOR_LOG_HEAD) {
            return Ok(TranslatorLog::Truncated);
        }
        Ok(TranslatorLog::Read(String::from_utf8_lossy(&bytes).into_owned()))
    });
    match read.await {
        Ok(Ok(log)) => Some(log),
        Ok(Err(error)) => {
            tracing::warn!(%error, "translator log could not be read for its device");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "reading the translator log did not finish");
            None
        }
    }
}

/// Reads the load lines of llama-server (`--log-verbosity 4`):
///
/// ```text
/// llama_prepare_model_devices: using device Vulkan0 (Intel(R) Arc(TM) 130T GPU (16GB)) (unknown id) - 17564 MiB free
/// load_tensors: offloaded 33/33 layers to GPU
/// load_tensors:      Vulkan0 model buffer size =  4861.28 MiB
/// ```
///
/// The layer count alone is not proof: with no GPU visible, llama-server still logs
/// "offloaded 33/33 layers to GPU" while every buffer is `CPU_Mapped`.
/// Layers count as on a GPU only with a matching `"using device <ID>"`
/// line and a positive model buffer on a recognized GPU backend.
///
/// `None` when the device cannot be confirmed (missing or invalid counts,
/// missing buffer lines when `offloaded > 0`, unknown backend, or contradiction).
#[must_use]
pub fn translator_device(log: &str) -> Option<TranslatorDevice> {
    match analyze_translator_log(log) {
        LogAnalysis::Confirmed(device) => Some(device),
        LogAnalysis::Missing | LogAnalysis::Unclear => None,
    }
}

/// The text inside the first parentheses of `text`, which may nest: "Vulkan0 (A (B)) (x)" gives "A (B)".
fn parenthesized(text: &str) -> Option<String> {
    let start = text.find('(')?;
    let tail = text.get(start..)?;
    let mut depth = 0_u32;
    for (index, character) in tail.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return tail.get(1..index).map(str::to_owned).filter(|name| !name.trim().is_empty());
                }
            }
            _ => {}
        }
    }
    None
}

/// Where one worker is in its life, for the status strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Load {
    Off,
    /// Queued behind the workers that start before it.
    Waiting,
    Loading,
    Ready,
    Failed,
}

/// Told every time a worker changes [`Load`]. Must not block.
pub type Observer = Box<dyn Fn(WorkerId, Load) + Send + Sync>;

pub struct Supervisor<P: Plan> {
    plan: Arc<P>,
    client: Arc<WorkerClient>,
    /// Running workers, in start order.
    processes: Vec<Process>,
    /// Workers that ended on their own and were already reported by
    /// [`Self::exited`]. Kept until the next stop, which still ends their
    /// process tree (children they left) and waits for their port.
    exited: Vec<Process>,
    ready: Arc<AtomicBool>,
    generation: Generation,
    running: Option<Running>,
    /// Of the workers of the last start; a new start begins with none lost.
    lost_gpu: Arc<LostGpu>,
    translator_device: Option<TranslatorDevice>,
    /// Verified GGUF of the local translator started in the current run.
    started_gguf: Option<Gguf>,
    /// Workers queued as [`Load::Waiting`] in the current start attempt and not
    /// yet moved to another state. Any early exit turns them back to [`Load::Off`].
    waiting: Vec<WorkerId>,
    observer: Option<Observer>,
}

/// Returns the first process in start order that has exited, without borrowing `self.client`.
fn first_exited(processes: &mut [Process]) -> Option<(WorkerId, u16, PathBuf)> {
    for process in processes {
        if process.exited() {
            return Some((process.id(), process.port(), process.log().to_path_buf()));
        }
    }
    None
}

impl<P: Plan> Supervisor<P> {
    /// # Errors
    /// The HTTP client cannot be built.
    pub fn new(plan: P, ready: Arc<AtomicBool>, generation: Generation) -> Result<Self, WorkerError> {
        let client = WorkerClient::new(Secret::new(), Secret::new()).map_err(|error| WorkerError::Setup(Msg::capture(|| error.to_string())))?;
        Ok(Self { plan: Arc::new(plan), client: Arc::new(client), processes: Vec::new(), exited: Vec::new(), ready, generation, running: None, lost_gpu: Arc::default(), translator_device: None, started_gguf: None, waiting: Vec::new(), observer: None })
    }

    /// Reports each worker's [`Load`] from now on.
    pub fn observe(&mut self, observer: Observer) {
        self.observer = Some(observer);
    }

    fn notify(&mut self, id: WorkerId, load: Load) {
        if load == Load::Waiting {
            if !self.waiting.contains(&id) {
                self.waiting.push(id);
            }
        } else {
            self.waiting.retain(|queued| *queued != id);
        }
        if let Some(observer) = &self.observer {
            observer(id, load);
        }
    }

    fn clear_waiting(&mut self) {
        for id in std::mem::take(&mut self.waiting) {
            self.notify(id, Load::Off);
        }
    }

    #[must_use]
    pub fn client(&self) -> Arc<WorkerClient> {
        Arc::clone(&self.client)
    }

    /// The device each stage really runs on, while started.
    #[must_use]
    pub const fn running(&self) -> Option<Running> {
        self.running
    }

    /// Which of the running workers lost their GPU.
    #[must_use]
    pub fn lost_gpu(&self) -> Arc<LostGpu> {
        Arc::clone(&self.lost_gpu)
    }

    /// Whether any worker process (running or awaiting cleanup after exit) is
    /// still owned by this supervisor.
    #[must_use]
    pub fn has_workers(&self) -> bool {
        !self.processes.is_empty() || !self.exited.is_empty()
    }

    /// Where the translation model runs, read from llama-server's log at the last start.
    #[must_use]
    pub const fn translator_device(&self) -> Option<&TranslatorDevice> {
        self.translator_device.as_ref()
    }

    /// A worker that ended on its own since it started and was not reported yet.
    /// Each death is reported once: the worker leaves the running list, so the
    /// next call finds the next dead worker or none. The runtime is then marked
    /// not ready, so jobs stop until the app restarts it; the app calls this
    /// periodically.
    pub fn exited(&mut self) -> Option<WorkerId> {
        let index = self.processes.iter_mut().position(Process::exited)?;
        let dead = self.processes.remove(index);
        let id = dead.id();
        // Nothing is sent to its port any more, whoever binds it next.
        self.client.unregister(dead.port());
        self.exited.push(dead);
        self.notify(id, Load::Failed);
        self.ready.store(false, Ordering::Release);
        self.running = None;
        Some(id)
    }

    #[must_use]
    pub fn process(&self, id: WorkerId) -> Option<&Process> {
        self.processes.iter().find(|process| process.id() == id)
    }

    async fn stop_all(&mut self) -> Result<(), WorkerError> {
        self.ready.store(false, Ordering::Release);
        self.running = None;
        self.translator_device = None;
        self.started_gguf = None;
        let mut first = None;
        // Running workers in reverse start order, then the dead ones for their children.
        let running = std::mem::take(&mut self.processes);
        let dead = std::mem::take(&mut self.exited);
        for process in running.into_iter().rev().chain(dead) {
            self.client.unregister(process.port());
            self.notify(process.id(), Load::Off);
            if let Err(error) = process.stop().await {
                first.get_or_insert(error);
            }
        }
        first.map_or(Ok(()), Err)
    }

    async fn fail_exited(&mut self, id: WorkerId, log: &Path, stop_remaining: bool) -> WorkerError {
        self.ready.store(false, Ordering::Release);
        self.running = None;
        if stop_remaining && let Err(stop) = self.stop_all().await {
            tracing::warn!(%stop, "workers left after an earlier worker exited were not all stopped");
        }
        // Notify after stop_all so its per-process Load::Off does not overwrite Failed.
        self.notify(id, Load::Failed);
        let reason = super::log_reason(log).await;
        WorkerError::Exited { name: id, log: log.display().to_string(), reason }
    }

    /// Launches `spec` while polling already-started workers so an earlier crash
    /// aborts the in-flight launch promptly without dropping `launch` mid-flight.
    async fn launch_watched(&mut self, spec: &Spec, cancel: &CancellationToken) -> Result<Process, WorkerError> {
        if let Some((dead_id, dead_port, dead_log)) = first_exited(&mut self.processes) {
            self.client.unregister(dead_port);
            return Err(self.fail_exited(dead_id, &dead_log, true).await);
        }
        self.notify(spec.id, Load::Loading);
        let launch_cancel = cancel.child_token();
        let mut earlier_dead: Option<(WorkerId, PathBuf)> = None;
        let launched = {
            let mut launch_fut = Box::pin(launch(spec, &self.client, &launch_cancel));
            if self.processes.is_empty() {
                launch_fut.await
            } else {
                let mut watch = tokio::time::interval(super::POLL);
                watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // The first tick fires immediately; skip it because we just checked above.
                watch.tick().await;
                loop {
                    tokio::select! {
                        result = &mut launch_fut => break result,
                        _ = watch.tick(), if earlier_dead.is_none() => {
                            if let Some((dead_id, dead_port, dead_log)) = first_exited(&mut self.processes) {
                                self.client.unregister(dead_port);
                                earlier_dead = Some((dead_id, dead_log));
                                launch_cancel.cancel();
                            }
                        }
                    }
                }
            }
        };
        if let Some((dead_id, dead_log)) = earlier_dead {
            if let Ok(process) = launched {
                self.processes.push(process);
            } else {
                self.notify(spec.id, Load::Off);
            }
            return Err(self.fail_exited(dead_id, &dead_log, true).await);
        }
        match launched {
            Ok(process) => {
                self.notify(spec.id, Load::Ready);
                Ok(process)
            }
            Err(error) => {
                let load = if matches!(error, WorkerError::Cancelled) { Load::Off } else { Load::Failed };
                self.notify(spec.id, load);
                if let Err(stop) = self.stop_all().await {
                    tracing::warn!(%stop, "workers left after a failed start were not all stopped");
                }
                Err(error)
            }
        }
    }

    async fn fail_gguf(&mut self, error: WorkerError, mark_translator_failed: bool) -> WorkerError {
        if let Err(stop) = self.stop_all().await {
            tracing::warn!(%stop, "workers left after a GGUF check failed were not all stopped");
        }
        if mark_translator_failed {
            self.notify(WorkerId::Translator, Load::Failed);
        }
        error
    }

    /// Pins `gguf` in place (`FILE_SHARE_READ` on Windows), launches the
    /// translator while holding the pin, and re-verifies the handle and path
    /// before releasing it.
    async fn launch_translator(&mut self, spec: &Spec, gguf: Gguf, cancel: &CancellationToken) -> Result<(), WorkerError> {
        if cancel.is_cancelled() {
            if let Err(stop) = self.stop_all().await {
                tracing::warn!(%stop, "workers left after a cancelled start were not all stopped");
            }
            return Err(WorkerError::Cancelled);
        }
        // A stalled drive must not hold up Cancel or Quit: stop waiting on cancel.
        // The open finishes on its own thread and its read-only handle is then dropped.
        let pinning = tokio::task::spawn_blocking(move || gguf::pin_unchanged(&gguf));
        let pinned = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            pinned = pinning => Some(pinned),
        };
        let Some(pinned) = pinned else {
            if let Err(stop) = self.stop_all().await {
                tracing::warn!(%stop, "workers left after a cancelled start were not all stopped");
            }
            return Err(WorkerError::Cancelled);
        };
        let pin = match pinned {
            Ok(Ok(pin)) => pin,
            Ok(Err(error)) => {
                tracing::warn!(%error, "GGUF could not be pinned unchanged before starting translator");
                return Err(self.fail_gguf(pin_worker_error(&error), true).await);
            }
            Err(error) => {
                tracing::warn!(%error, "GGUF pin task did not finish before starting translator");
                return Err(self.fail_gguf(WorkerError::GgufBusy, true).await);
            }
        };
        // Opening the pin can wait on the disk: a cancel that came meanwhile
        // must not launch llama-server on a multi-GB model.
        if cancel.is_cancelled() {
            drop(pin);
            if let Err(stop) = self.stop_all().await {
                tracing::warn!(%stop, "workers left after a cancelled start were not all stopped");
            }
            return Err(WorkerError::Cancelled);
        }
        let process = self.launch_watched(spec, cancel).await?;
        self.processes.push(process);
        // Verify the pinned handle and path off the async runtime; moving `pin`
        // into the closure drops the handle right after verification finishes.
        let verifying = tokio::task::spawn_blocking(move || pin.verify_still_unchanged());
        let verified = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            verified = verifying => Some(verified),
        };
        let Some(verified) = verified else {
            if let Err(stop) = self.stop_all().await {
                tracing::warn!(%stop, "workers left after a cancelled start were not all stopped");
            }
            return Err(WorkerError::Cancelled);
        };
        match verified {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                tracing::warn!(%error, "GGUF post-load verification failed");
                Err(self.fail_gguf(pin_worker_error(&error), true).await)
            }
            Err(error) => {
                tracing::warn!(%error, "GGUF post-load check task did not finish");
                Err(self.fail_gguf(WorkerError::GgufBusy, true).await)
            }
        }
    }

    async fn fail_device(&mut self, id: WorkerId, error: WorkerError) -> WorkerError {
        if let Err(stop) = self.stop_all().await {
            tracing::warn!(%stop, "workers left after a GPU check failed were not all stopped");
        }
        // Notify after stop_all so its per-process Load::Off does not overwrite Failed.
        self.notify(id, Load::Failed);
        error
    }

    async fn check_started_stage_gpu(&mut self, id: WorkerId, chosen: Device, pointer: &str) -> Result<(), WorkerError> {
        if chosen != Device::Gpu {
            return Ok(());
        }
        match Actual::from_json(self.process(id).and_then(|process| process.health().pointer(pointer))) {
            Actual::Gpu => Ok(()),
            Actual::Cpu => Err(self.fail_device(id, WorkerError::NoGpu { name: id }).await),
            Actual::Unknown => Err(self.fail_device(id, WorkerError::StageGpuUnconfirmed { name: id }).await),
        }
    }

    async fn resolve_translator(&mut self, chosen: Device, log: Option<PathBuf>) -> Result<(Actual, Option<TranslatorDevice>), WorkerError> {
        let analysis = match log {
            Some(path) => match read_translator_log(path).await {
                Some(TranslatorLog::Read(text)) => analyze_translator_log(&text),
                // A log cut at the limit may hide lines that contradict its head, and a
                // log that cannot be read says nothing: neither confirms a device.
                Some(TranslatorLog::Truncated) | None => LogAnalysis::Unclear,
            },
            None => LogAnalysis::Unclear,
        };
        match (chosen, analysis) {
            (Device::Gpu, LogAnalysis::Confirmed(device)) if device.offloaded > 0 => Ok((Actual::Gpu, Some(device))),
            (Device::Gpu, LogAnalysis::Confirmed(_)) => Err(self.fail_device(WorkerId::Translator, WorkerError::NoGpu { name: WorkerId::Translator }).await),
            (Device::Gpu, LogAnalysis::Missing | LogAnalysis::Unclear) => {
                Err(self.fail_device(WorkerId::Translator, WorkerError::GpuUnconfirmed { name: WorkerId::Translator }).await)
            }
            (Device::Auto, LogAnalysis::Confirmed(device)) => Ok((device.actual(), Some(device))),
            (Device::Cpu, LogAnalysis::Confirmed(device)) if device.offloaded == 0 => Ok((Actual::Cpu, Some(device))),
            (Device::Cpu, LogAnalysis::Missing) => Ok((Actual::Cpu, Some(TranslatorDevice { offloaded: 0, layers: 0, name: None }))),
            (Device::Auto, LogAnalysis::Missing | LogAnalysis::Unclear) | (Device::Cpu, LogAnalysis::Confirmed(_) | LogAnalysis::Unclear) => Ok((Actual::Unknown, None)),
        }
    }

    /// Starts the workers `target` needs and waits until each reports ready,
    /// returning the typed [`WorkerError`] on failure.
    ///
    /// # Errors
    /// Any [`WorkerError`] from preparing or launching the workers.
    pub async fn start_checked(&mut self, target: &Target, cancel: &CancellationToken) -> Result<(), WorkerError> {
        self.start_all(target, cancel).await
    }

    async fn start_all(&mut self, target: &Target, cancel: &CancellationToken) -> Result<(), WorkerError> {
        let result = self.run_start(target, cancel).await;
        if result.is_err() {
            self.clear_waiting();
        }
        result
    }

    async fn run_start(&mut self, target: &Target, cancel: &CancellationToken) -> Result<(), WorkerError> {
        let local = target.local();
        if !target.api_mode() && local.is_none() {
            return Err(WorkerError::Setup(Msg::text(&Text::NoTranslationModelChosenChooseGguf)));
        }
        if let Some(translator) = local
            && let Err(error) = check_gguf_unchanged(translator.gguf.clone()).await
        {
            return Err(self.fail_gguf(error, false).await);
        }
        self.stop_all().await?;
        self.clear_waiting();
        let plan = Arc::clone(&self.plan);
        let client = Arc::clone(&self.client);
        let spec_target = target.clone();
        let specs = tokio::task::spawn_blocking(move || plan.specs(&spec_target, &client)).await
            .map_err(|error| WorkerError::Setup(Msg::capture(|| say(&Text::WorkerPreparationInterrupted { error: arg(&error) }))))??;
        let translator_log = specs.iter().find(|spec| spec.id == WorkerId::Translator).map(|spec| spec.log.clone());
        for spec in &specs {
            self.notify(spec.id, Load::Waiting);
        }
        for spec in specs {
            if spec.id == WorkerId::Translator
                && let Some(translator) = local
            {
                self.launch_translator(&spec, translator.gguf.clone(), cancel).await?;
            } else {
                let id = spec.id;
                let process = self.launch_watched(&spec, cancel).await?;
                self.processes.push(process);
                match id {
                    WorkerId::Detector => self.check_started_stage_gpu(id, target.settings.detector.device, "/detector/execution/device").await?,
                    WorkerId::Ocr => self.check_started_stage_gpu(id, target.settings.ocr.device, "/ocr/execution/device").await?,
                    WorkerId::Restorer => self.check_started_stage_gpu(id, target.settings.restorer_device, RESTORER_DEVICE).await?,
                    WorkerId::Translator => {}
                }
            }
        }
        let (translator, device) = match local.filter(|_| self.process(WorkerId::Translator).is_some()) {
            Some(translator) => {
                let (actual, device) = self.resolve_translator(translator.options.device, translator_log).await?;
                (Some(actual), device)
            }
            None => (None, None),
        };
        // Final liveness gate: a worker may have exited right after becoming ready
        // or while the translator log was being read. Never mark ready with a dead worker.
        if let Some((dead_id, dead_port, dead_log)) = first_exited(&mut self.processes) {
            self.client.unregister(dead_port);
            return Err(self.fail_exited(dead_id, &dead_log, true).await);
        }
        // Final cancel gate: Quit or Save cancel may have fired while the last worker
        // finished health or while the translator log was being read. Never mark ready.
        if cancel.is_cancelled() {
            if let Err(stop) = self.stop_all().await {
                tracing::warn!(%stop, "workers left after a cancelled start were not all stopped");
            }
            return Err(WorkerError::Cancelled);
        }
        let health = |id| self.process(id).map_or(&Value::Null, Process::health);
        let running = Running {
            detector: Actual::from_json(health(WorkerId::Detector).pointer("/detector/execution/device")),
            ocr: Actual::from_json(health(WorkerId::Ocr).pointer("/ocr/execution/device")),
            restorer: self.process(WorkerId::Restorer).map(|process| Actual::from_json(process.health().pointer(RESTORER_DEVICE))),
            translator,
        };
        self.started_gguf = local.map(|translator| translator.gguf.clone());
        self.running = Some(running);
        self.lost_gpu = Arc::default();
        self.translator_device = device;
        self.generation.advance();
        self.ready.store(true, Ordering::Release);
        Ok(())
    }

    /// The running worker reports the model and device just saved: it read the new projection.
    async fn check_stage(&self, id: WorkerId, section: &str, model: &str, device: Device) -> Result<(), Msg> {
        let port = self.process(id).map(Process::port).ok_or_else(|| Msg::capture(|| say(&Text::NotRunning2 { name: arg(&id.name()) })))?;
        let health = self.client.health(id, port).await.map_err(|error| Msg::capture(|| format!("{}: {error}.", id.name())))?;
        let reported = |field: &str| health.pointer(&format!("/{section}/{field}")).and_then(Value::as_str).unwrap_or("?").to_owned();
        let (running_model, running_device) = (reported("model"), reported("requestedDevice"));
        if running_model != model || running_device != device.id() {
            return Err(Msg::capture(|| say(&Text::RunsNotChosen { name: arg(&id.name()), running_model: arg(&running_model), running_device: arg(&running_device), model: arg(&model), device: arg(&device.id()) })));
        }
        if health.pointer(&format!("/{section}/error")).and_then(Value::as_str).is_some() || health.get("ready").and_then(Value::as_bool) == Some(false) {
            return Err(Msg::capture(|| say(&Text::ReportedErrorAfterLoading { name: arg(&id.name()) })));
        }
        if device == Device::Gpu {
            match Actual::from_json(health.pointer(&format!("/{section}/execution/device"))) {
                Actual::Gpu => {}
                Actual::Cpu => return Err(Msg::capture(|| WorkerError::NoGpu { name: id }.to_string())),
                Actual::Unknown => return Err(Msg::capture(|| WorkerError::StageGpuUnconfirmed { name: id }.to_string())),
            }
        }
        Ok(())
    }

    /// A short Japanese sample through the real translation flow.
    async fn translate_sample(&self, translator: &Translator, cancel: &CancellationToken) -> Result<(), Msg> {
        let port = self.process(WorkerId::Translator).map(Process::port).ok_or_else(|| Msg::capture(|| say(&Text::TranslationModelNotRunning)))?;
        let page = translator::sample_page();
        let options = translator.options;
        let chat = translator::Settings { model: MODEL_ALIAS.to_owned(), max_tokens: options.max_tokens, temperature: Some(options.temperature), format: translator::Format::Llama };
        let mut backend = LlamaBackend { client: &self.client, port, stop: cancel };
        tokio::select! {
            () = cancel.cancelled() => Err(Msg::capture(|| say(&Text::Cancelled))),
            result = translator::translate(&page, &chat, &mut backend) => result.map(|_| ()).map_err(|error| Msg::capture(|| error.to_string())),
        }
    }
}

fn pin_worker_error(error: &GgufError) -> WorkerError {
    if gguf::means_changed(error) { WorkerError::StaleGguf } else { WorkerError::GgufBusy }
}

async fn check_gguf_unchanged(gguf: Gguf) -> Result<(), WorkerError> {
    match tokio::task::spawn_blocking(move || gguf.freshness()).await {
        Ok(Freshness::Unchanged) => Ok(()),
        Ok(Freshness::Changed) => Err(WorkerError::StaleGguf),
        Ok(Freshness::Unavailable(error)) => {
            tracing::warn!(%error, "GGUF stamp check failed");
            Err(WorkerError::GgufBusy)
        }
        Err(error) => {
            tracing::warn!(%error, "GGUF stamp check task did not finish");
            Err(WorkerError::GgufBusy)
        }
    }
}

fn missing_translator() -> String {
    say(&Text::NoTranslationModelChosenChooseGguf)
}

impl<P: Plan> Runtime for Supervisor<P> {
    async fn stop(&mut self) -> Result<(), RuntimeError> {
        let result = self.stop_all().await;
        self.clear_waiting();
        result.map_err(|error| RuntimeError(Msg::capture(|| error.to_string())))
    }

    async fn start(&mut self, target: &Target, cancel: &CancellationToken) -> Result<(), RuntimeError> {
        self.start_checked(target, cancel).await.map_err(|error| RuntimeError(Msg::capture(|| error.to_string())))
    }

    async fn verify(&mut self, stage: Verify, target: &Target, cancel: &CancellationToken) -> Result<(), RuntimeError> {
        let settings = &target.settings;
        let result = match stage {
            Verify::Detector => self.check_stage(WorkerId::Detector, "detector", settings.detector.model.id(), settings.detector.device).await,
            Verify::Ocr => self.check_stage(WorkerId::Ocr, "ocr", settings.ocr.model.id(), settings.ocr.device).await,
            Verify::Translator if target.api_mode() => Err(Msg::capture(|| say(&Text::ApiTestStepNotConnectedYet))),
            Verify::Translator => {
                let translator = target.local().ok_or_else(|| RuntimeError(Msg::capture(missing_translator)))?;
                self.translate_sample(translator, cancel).await
            }
        };
        result.map_err(RuntimeError)
    }

    async fn check_alive(&mut self) -> Result<(), RuntimeError> {
        // Check the started GGUF off the async runtime first so a worker that
        // exits while this awaits is still caught before Save commits.
        if let Some(gguf) = self.started_gguf.clone() {
            check_gguf_unchanged(gguf).await.map_err(|error| RuntimeError(Msg::capture(|| error.to_string())))?;
        }
        if let Some((dead_id, dead_port, dead_log)) = first_exited(&mut self.processes) {
            self.client.unregister(dead_port);
            let error = self.fail_exited(dead_id, &dead_log, false).await;
            return Err(RuntimeError(Msg::capture(|| error.to_string())));
        }
        if let Some(dead) = self.exited.first() {
            let (dead_id, dead_log) = (dead.id(), dead.log().to_path_buf());
            let error = self.fail_exited(dead_id, &dead_log, false).await;
            return Err(RuntimeError(Msg::capture(|| error.to_string())));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lines copied from llama-server at --log-verbosity 4.
    const DEVICE: &str = "0.01.910.718 I llama_prepare_model_devices: using device Vulkan0 (Intel(R) Arc(TM) 130T GPU (16GB)) (unknown id) - 17564 MiB free";
    const GPU_BUFFER: &str = "0.03.572.782 I load_tensors:      Vulkan0 model buffer size =  4861.28 MiB";

    #[test]
    fn with_no_gpu_visible_the_33_of_33_line_is_not_believed() {
        // GGML_VK_VISIBLE_DEVICES hid the only GPU: no "using device", CPU buffers only.
        let log = "ggml_vulkan: Invalid device index 9 in GGML_VK_VISIBLE_DEVICES.
0.01.039.180 I load_tensors: offloaded 33/33 layers to GPU
0.01.039.183 I load_tensors:   CPU_Mapped model buffer size =  1341.34 MiB
";
        let device = translator_device(log).expect("device");
        assert_eq!(device, TranslatorDevice { offloaded: 0, layers: 33, name: None });
        assert_eq!(device.actual(), Actual::Cpu);
        // A device line without any buffer on it is not enough either.
        assert_eq!(translator_device(&format!("{DEVICE}
{log}")).expect("device").actual(), Actual::Cpu);
    }

    #[test]
    fn a_full_offload_names_the_gpu() {
        let log = format!(
            "{DEVICE}\n0.03.572.768 I load_tensors: offloading 31 repeating layers to GPU\n0.03.572.772 I load_tensors: offloaded 33/33 layers to GPU\n{GPU_BUFFER}\n0.03.572.788 I load_tensors:  Vulkan_Host model buffer size =   545.63 MiB\n"
        );
        let device = translator_device(&log).expect("device");
        assert_eq!(device, TranslatorDevice { offloaded: 33, layers: 33, name: Some("Intel(R) Arc(TM) 130T GPU (16GB)".to_owned()) });
        assert_eq!(device.actual(), Actual::Gpu);
    }

    #[test]
    fn no_layers_on_the_gpu_is_the_cpu_even_with_a_device_line() {
        let log = format!("{DEVICE}\n0.02.286.149 I load_tensors: offloading 0 repeating layers to GPU\n0.02.286.167 I load_tensors: offloaded 0/33 layers to GPU\n");
        let device = translator_device(&log).expect("device");
        assert_eq!(device, TranslatorDevice { offloaded: 0, layers: 33, name: None });
        assert_eq!(device.actual(), Actual::Cpu);
    }

    #[test]
    fn a_partial_offload_and_a_missing_log_line() {
        let partial = translator_device(&format!("{DEVICE}\nload_tensors: offloaded 20/33 layers to GPU\n{GPU_BUFFER}")).expect("device");
        assert_eq!((partial.offloaded, partial.layers, partial.actual()), (20, 33, Actual::Gpu));
        // Logging off (the old --log-disable) or another build: unknown, not a guess.
        assert_eq!(translator_device(""), None);
        assert_eq!(translator_device(DEVICE), None);
        assert_eq!(translator_device("load_tensors: offloaded x/33 layers to GPU"), None);
    }

    #[test]
    fn parentheses_nest_and_unbalanced_text_gives_no_name() {
        assert_eq!(parenthesized("Vulkan0 (A (B)) (x)").as_deref(), Some("A (B)"));
        assert_eq!(parenthesized("Vulkan0 (A (B"), None);
        assert_eq!(parenthesized("Vulkan0 ()"), None);
        assert_eq!(parenthesized("no parentheses"), None);
    }

    // Three outcomes for translator device detection: GPU confirmed, CPU confirmed, not confirmed (None).

    const SECOND_DEVICE: &str = "0.01.910.719 I llama_prepare_model_devices: using device Vulkan1 (AMD Radeon RX 7600) (unknown id) - 7900 MiB free";
    const COUNTS: &str = "0.03.572.772 I load_tensors: offloaded 33/33 layers to GPU";

    #[test]
    fn layers_on_the_gpu_without_any_buffer_line_are_not_confirmed() {
        assert_eq!(translator_device(&format!("{DEVICE}\n{COUNTS}\n")), None);
    }

    #[test]
    fn no_layers_offloaded_beside_a_gpu_buffer_is_a_contradiction() {
        let log = format!("{DEVICE}\n0.02.286.167 I load_tensors: offloaded 0/33 layers to GPU\n{GPU_BUFFER}\n");
        assert_eq!(translator_device(&log), None);
    }

    #[test]
    fn impossible_layer_counts_are_not_confirmed() {
        for counts in ["offloaded 34/33 layers to GPU", "offloaded 0/0 layers to GPU"] {
            assert_eq!(translator_device(&format!("{DEVICE}\nload_tensors: {counts}\n{GPU_BUFFER}\n")), None, "{counts}");
        }
    }

    #[test]
    fn a_buffer_on_an_unknown_backend_is_not_a_gpu() {
        let log = format!("using device Foo0 (Some Accelerator) - 100 MiB free\n{COUNTS}\nload_tensors:      Foo0 model buffer size =  4861.28 MiB\n");
        assert_eq!(translator_device(&log), None);
    }

    #[test]
    fn an_empty_gpu_buffer_is_ignored() {
        // Only an empty buffer names the GPU; every buffer holding the model is on the CPU.
        let log = format!("{DEVICE}\n{COUNTS}\nload_tensors:      Vulkan0 model buffer size =     0.00 MiB\nload_tensors:   CPU_Mapped model buffer size =  4861.28 MiB\n");
        let device = translator_device(&log).expect("the CPU is confirmed");
        assert_eq!(device.actual(), Actual::Cpu);
    }

    #[test]
    fn with_two_cards_the_name_is_the_card_that_holds_the_model() {
        // Must pick the card that holds the model buffer, not the last "using device" line.
        let log = format!("{DEVICE}\n{SECOND_DEVICE}\n{COUNTS}\n{GPU_BUFFER}\n");
        let device = translator_device(&log).expect("GPU confirmed");
        assert_eq!(device.offloaded, 33);
        assert_eq!(device.name.as_deref(), Some("Intel(R) Arc(TM) 130T GPU (16GB)"));
    }

    #[test]
    fn with_the_model_on_two_cards_the_name_is_generic() {
        let log = format!("{DEVICE}\n{SECOND_DEVICE}\n{COUNTS}\n{GPU_BUFFER}\nload_tensors:      Vulkan1 model buffer size =  1200.00 MiB\n");
        let device = translator_device(&log).expect("GPU confirmed");
        assert_eq!(device.offloaded, 33);
        assert_eq!(device.name, None);
    }

    #[test]
    fn a_gpu_buffer_without_a_matching_device_line_is_not_confirmed() {
        let log = format!("{SECOND_DEVICE}\n{COUNTS}\n{GPU_BUFFER}\n");
        assert_eq!(translator_device(&log), None);
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "the real b12977 load logs are kept verbatim, line for line")]
    fn b12977_load_logs_on_gpu_cpu_and_hidden_gpu() {
        const GPU: &str = r"0.00.599.244 I llama_prepare_model_devices: using device Vulkan0 (Intel(R) Arc(TM) 130T GPU (16GB)) (unknown id) - 17614 MiB free
0.01.527.918 I load_tensors: offloaded 33/33 layers to GPU
0.01.527.922 I load_tensors:      Vulkan0 model buffer size =  4810.28 MiB
0.01.527.924 I load_tensors:  Vulkan_Host model buffer size =   545.63 MiB";
        const CPU: &str = r"0.00.503.555 I llama_prepare_model_devices: using device Vulkan0 (Intel(R) Arc(TM) 130T GPU (16GB)) (unknown id) - 17615 MiB free
0.00.995.696 I load_tensors: offloaded 0/33 layers to GPU
0.00.995.701 I load_tensors:  Vulkan_Host model buffer size =  5355.91 MiB";
        const HIDDEN_GPU: &str = r"0.01.035.427 I load_tensors: offloaded 33/33 layers to GPU
0.01.035.431 I load_tensors:   CPU_Mapped model buffer size =  1341.34 MiB
0.01.035.432 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.433 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.433 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.434 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.434 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.434 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.435 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.435 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.435 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.436 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.436 I load_tensors:   CPU_Mapped model buffer size =    42.66 MiB
0.01.035.436 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.437 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.437 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.438 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.438 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.438 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.474 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.475 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.475 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.476 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.476 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.477 I load_tensors:   CPU_Mapped model buffer size =     3.28 MiB
0.01.035.477 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.477 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.478 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.479 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.479 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.480 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.481 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.482 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.483 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.484 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.485 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.486 I load_tensors:   CPU_Mapped model buffer size =     3.28 MiB
0.01.035.487 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.487 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.488 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.489 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.490 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.491 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.492 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.493 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.494 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.494 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.495 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.497 I load_tensors:   CPU_Mapped model buffer size =    42.66 MiB
0.01.035.497 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.498 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.499 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.500 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.501 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.502 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.502 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.503 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.504 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.505 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.506 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.507 I load_tensors:   CPU_Mapped model buffer size =     0.00 MiB
0.01.035.508 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.509 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.510 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.511 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.512 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.512 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.513 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.514 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.515 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.516 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.516 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.518 I load_tensors:   CPU_Mapped model buffer size =     0.00 MiB
0.01.035.518 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.519 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.520 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.521 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.522 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.522 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.523 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.524 I load_tensors:   CPU_Mapped model buffer size =    22.02 MiB
0.01.035.525 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.525 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.526 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.527 I load_tensors:   CPU_Mapped model buffer size =    42.66 MiB
0.01.035.528 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.529 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.529 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.530 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.531 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.532 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.533 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.533 I load_tensors:   CPU_Mapped model buffer size =    61.39 MiB
0.01.035.534 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.535 I load_tensors:   CPU_Mapped model buffer size =     0.13 MiB
0.01.035.536 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.537 I load_tensors:   CPU_Mapped model buffer size =     0.00 MiB
0.01.035.538 I load_tensors:   CPU_Mapped model buffer size =    39.38 MiB
0.01.035.538 I load_tensors:   CPU_Mapped model buffer size =     0.02 MiB
0.01.035.540 I load_tensors:   CPU_REPACK model buffer size =  2836.12 MiB";

        let gpu = translator_device(GPU).expect("--gpu-layers 99 run");
        assert_eq!(gpu, TranslatorDevice { offloaded: 33, layers: 33, name: Some("Intel(R) Arc(TM) 130T GPU (16GB)".to_owned()) }, "--gpu-layers 99 run");
        assert_eq!(gpu.actual(), Actual::Gpu, "--gpu-layers 99 run");

        let cpu = translator_device(CPU).expect("--gpu-layers 0 run");
        assert_eq!(cpu, TranslatorDevice { offloaded: 0, layers: 33, name: None }, "--gpu-layers 0 run");
        assert_eq!(cpu.actual(), Actual::Cpu, "--gpu-layers 0 run");

        let hidden = translator_device(HIDDEN_GPU).expect("GGML_VK_VISIBLE_DEVICES=9 run");
        assert_eq!(hidden, TranslatorDevice { offloaded: 0, layers: 33, name: None }, "GGML_VK_VISIBLE_DEVICES=9 run");
        assert_eq!(hidden.actual(), Actual::Cpu, "GGML_VK_VISIBLE_DEVICES=9 run");
    }
}
