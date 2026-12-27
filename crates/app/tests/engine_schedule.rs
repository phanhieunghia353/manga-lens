//! Regression and concurrency tests for the engine scheduling seam
//! (`manga_lens_app::engine::schedule`).

#![expect(clippy::unwrap_used, clippy::panic, reason = "test harness: a broken fixture or a failed wait must abort the test at once")]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use manga_lens_app::engine::Command;
use manga_lens_app::engine::schedule::{
    self, CoreSummary, DownloadOutcome, Host, Inputs, PreferencesWatch, RuntimeCore, SaveCommand,
    SaveSteps, SaveStepsUpdate, UntilShutdown, lost_message,
};
use manga_lens_app::window::{AfterSave, Recovery as AlarmRecovery};
use manga_lens_core::i18n::Msg;
use manga_lens_core::api_config::{
    ApiConfig, ApiDraft, ApiState, JsonFormat, Mode, Provider, STATE_VERSION,
};
use manga_lens_core::i18n;
use manga_lens_core::paths::Layout;
use manga_lens_core::preferences::{self, Intent, Interface, Preferences, Store, Theme};
use manga_lens_core::save::{
    self, Prepared, Recovery, Request, Row, Runtime, RuntimeError, Step, StepState, Target, Verify,
};
use manga_lens_core::settings::{Detector, Draft};
use manga_lens_core::workers::WorkerId;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

static I18N_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

struct EnglishGuard<'a> {
    _lock: tokio::sync::MutexGuard<'a, ()>,
}

impl EnglishGuard<'_> {
    async fn acquire() -> Self {
        let lock = I18N_LOCK.lock().await;
        i18n::set(i18n::Lang::Vi);
        Self { _lock: lock }
    }
}

impl Drop for EnglishGuard<'_> {
    fn drop(&mut self) {
        i18n::set(i18n::Lang::Vi);
    }
}

async fn with_timeout<F: Future>(fut: F, label: &str) -> F::Output {
    tokio::time::timeout(TEST_TIMEOUT, fut)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

async fn join_engine_within(mut handle: JoinHandle<()>, timeout: Duration, label: &str) {
    if let Ok(res) = tokio::time::timeout(timeout, &mut handle).await {
        res.unwrap_or_else(|err| panic!("engine task panicked ({label}): {err}"));
    } else {
        handle.abort();
        panic!("engine task did not finish within {timeout:?} ({label})");
    }
}

async fn stop_engine(tx: &mpsc::UnboundedSender<Command>, handle: JoinHandle<()>) {
    drop(tx.send(Command::Quit));
    join_engine_within(handle, TEST_TIMEOUT, "after Command::Quit").await;
}

/// A user's interface choice is stamped with its click time:
/// the store changes a group only through `update_stamped`.
#[expect(clippy::unwrap_used, reason = "test clock helper: a clock before 1970 must abort the test")]
fn stamp_now() -> u64 {
    preferences::now_ms().unwrap()
}

fn temp_store() -> (tempfile::TempDir, Arc<Store>) {
    let dir = tempfile::tempdir().unwrap();
    let (store, problem) = Store::load(dir.path().join("preferences.json"));
    assert!(problem.is_none(), "unexpected preferences problem: {problem:?}");
    (dir, Arc::new(store))
}

fn sample_api_state() -> ApiState {
    let config_id = "0123456789abcdef0123456789abcdef".to_owned();
    ApiState {
        schema_version: STATE_VERSION,
        enabled: true,
        consented_config_id: Some(config_id.clone()),
        connection: ApiConfig {
            url: "http://127.0.0.1:11434/v1/chat/completions".to_owned(),
            model: "qwen2.5".to_owned(),
            format: JsonFormat::JsonObject,
            max_tokens: 2048,
            temperature: Some(0.2),
            daily_cap: None,
            config_id,
        },
    }
}

fn draft_with_tag(tag: u32) -> Draft {
    let mut draft = Draft::default();
    draft.translator.context_size = tag;
    draft
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CoreEvent {
    StartRuntimeStart,
    StartRuntimeEnd,
    SaveStart { tag: u32, cancelled: bool, shutdown_cancelled: bool },
    SaveEnd { tag: u32, cancelled: bool, shutdown_cancelled: bool },
    CheckExited(Option<WorkerId>),
    RefreshRuntime,
    ShowRuntime { english: bool },
    Stop,
}

#[derive(Default)]
struct CoreTrace {
    events: Vec<CoreEvent>,
    stamped: Vec<(u64, CoreEvent)>,
    max_concurrent_ops: usize,
}

struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

enum StartBehavior {
    Immediate,
    WaitGate {
        gate: oneshot::Receiver<()>,
        panic_after_gate: bool,
        set_exited: Option<WorkerId>,
    },
    WaitCancel,
}

enum SaveBehavior {
    Immediate,
    WaitGate {
        gate: oneshot::Receiver<()>,
    },
    WaitCancel,
    Panic,
    SoloSteps,
    MidSaveSteps {
        entered: oneshot::Sender<()>,
        gate: oneshot::Receiver<()>,
    },
}

struct FakeCore {
    summary: CoreSummary,
    trace: Arc<Mutex<CoreTrace>>,
    notify: Arc<Notify>,
    in_flight: Arc<AtomicUsize>,
    start_behaviors: VecDeque<StartBehavior>,
    save_behaviors: VecDeque<SaveBehavior>,
    next_exited: Option<WorkerId>,
}

impl FakeCore {
    fn new(should_start: bool) -> (Self, Arc<Mutex<CoreTrace>>, Arc<Notify>) {
        let trace = Arc::new(Mutex::new(CoreTrace::default()));
        let notify = Arc::new(Notify::new());
        let core = Self {
            summary: CoreSummary {
                saved_api: None,
                loads_workers: false,
                should_start,
            },
            trace: Arc::clone(&trace),
            notify: Arc::clone(&notify),
            in_flight: Arc::new(AtomicUsize::new(0)),
            start_behaviors: VecDeque::new(),
            save_behaviors: VecDeque::new(),
            next_exited: None,
        };
        (core, trace, notify)
    }

    fn record(&self, event: CoreEvent) {
        let seq = NEXT_SEQ.fetch_add(1, Ordering::SeqCst);
        {
            let mut trace = self.trace.lock().unwrap();
            trace.stamped.push((seq, event.clone()));
            trace.events.push(event);
        }
        self.notify.notify_waiters();
    }

    fn enter_op(&self) -> InFlightGuard {
        let prev = self.in_flight.fetch_add(1, Ordering::SeqCst);
        assert_eq!(prev, 0, "RuntimeCore had concurrent operations in flight");
        {
            let mut trace = self.trace.lock().unwrap();
            trace.max_concurrent_ops = trace.max_concurrent_ops.max(prev + 1);
        }
        InFlightGuard(Arc::clone(&self.in_flight))
    }
}

impl RuntimeCore for FakeCore {
    fn summary(&self) -> CoreSummary {
        self.summary.clone()
    }

    async fn start_runtime(&mut self, cancel: CancellationToken) {
        let _guard = self.enter_op();
        self.record(CoreEvent::StartRuntimeStart);
        let behavior = self.start_behaviors.pop_front().unwrap_or(StartBehavior::Immediate);
        match behavior {
            StartBehavior::Immediate => {}
            StartBehavior::WaitGate { gate, panic_after_gate, set_exited } => {
                drop(gate.await);
                if let Some(worker) = set_exited {
                    self.next_exited = Some(worker);
                }
                assert!(!panic_after_gate, "boom in start_runtime");
            }
            StartBehavior::WaitCancel => {
                cancel.cancelled().await;
            }
        }
        self.record(CoreEvent::StartRuntimeEnd);
    }

    async fn save(
        &mut self,
        request: SaveCommand,
        shutdown: CancellationToken,
        steps_tx: mpsc::UnboundedSender<SaveStepsUpdate>,
    ) -> AfterSave {
        let _guard = self.enter_op();
        let tag = request.draft.translator.context_size;
        self.record(CoreEvent::SaveStart {
            tag,
            cancelled: request.cancel.is_cancelled(),
            shutdown_cancelled: shutdown.is_cancelled(),
        });
        let behavior = self.save_behaviors.pop_front().unwrap_or(SaveBehavior::Immediate);
        match behavior {
            SaveBehavior::Immediate => {}
            SaveBehavior::WaitGate { gate } => {
                drop(gate.await);
            }
            SaveBehavior::WaitCancel => {
                request.cancel.cancelled().await;
            }
            SaveBehavior::Panic => {
                panic!("boom in save");
            }
            SaveBehavior::SoloSteps => {
                drop(steps_tx.send(SaveStepsUpdate::Set(SaveSteps::checking())));
                let mut steps = SaveSteps::planned(&[Step::Stop, Step::Write, Step::Commit]);
                drop(steps_tx.send(SaveStepsUpdate::Set(steps.clone())));
                for step in [Step::Stop, Step::Write, Step::Commit] {
                    steps.update(Row::Step(step), StepState::Active);
                    drop(steps_tx.send(SaveStepsUpdate::Set(steps.clone())));
                    steps.update(Row::Step(step), StepState::Done);
                    drop(steps_tx.send(SaveStepsUpdate::Set(steps.clone())));
                }
                drop(steps_tx.send(SaveStepsUpdate::Clear));
            }
            SaveBehavior::MidSaveSteps { entered, gate } => {
                let mut steps = SaveSteps::planned(&[Step::Stop, Step::Write, Step::Start, Step::Commit]);
                steps.update(Row::Step(Step::Stop), StepState::Done);
                drop(steps_tx.send(SaveStepsUpdate::Set(steps.clone())));
                entered.send(()).ok(); // receiver may already be gone
                drop(gate.await);
                for step in [Step::Write, Step::Start, Step::Commit] {
                    steps.update(Row::Step(step), StepState::Active);
                    drop(steps_tx.send(SaveStepsUpdate::Set(steps.clone())));
                    steps.update(Row::Step(step), StepState::Done);
                    drop(steps_tx.send(SaveStepsUpdate::Set(steps.clone())));
                }
                drop(steps_tx.send(SaveStepsUpdate::Clear));
            }
        }
        self.record(CoreEvent::SaveEnd {
            tag,
            cancelled: request.cancel.is_cancelled(),
            shutdown_cancelled: shutdown.is_cancelled(),
        });
        if request.cancel.is_cancelled() || shutdown.is_cancelled() {
            AfterSave::Failed
        } else {
            AfterSave::Ok
        }
    }

    fn check_exited(&mut self) -> Option<WorkerId> {
        let dead = self.next_exited.take();
        self.record(CoreEvent::CheckExited(dead));
        dead
    }

    fn refresh_runtime(&mut self) {
        self.record(CoreEvent::RefreshRuntime);
    }

    fn show_runtime(&self) {
        self.record(CoreEvent::ShowRuntime { english: (i18n::current() == i18n::Lang::En) });
    }

    async fn stop(&mut self) {
        self.record(CoreEvent::Stop);
    }
}

#[derive(Clone, Debug, PartialEq)]
enum HostEvent {
    /// Quit waited for cancelled jobs to settle (`Host::drain_on_shutdown`).
    Drained,
    /// `inspect_gguf` was called (before the inspection runs or completes).
    InspectionStarted(PathBuf),
    SyncPairing,
    PairDeny,
    PairForget,
    ShowPreferences(Preferences),
    ApplyInterface(Interface),
    ShowSaveSteps(Vec<(String, Option<StepState>)>),
    RelabelSaving { english: bool },
    RelabelLoading { english: bool, loads_workers: bool },
    Alarm { message: String, recovery: AlarmRecovery },
    ApiCheckStarted { saved_api: Option<ApiState> },
    ApiCheckAborted { message: String },
    InspectionDone(PathBuf),
    GgufFinished(PathBuf, AfterSave),
    DownloadStarted(u64),
    DownloadTaskEnded,
    DownloadCancelSlot(bool),
    CancelDeferredSave,
    AbortSave { message: String },
    CloseJobs(bool),
}

#[derive(Default)]
struct HostTrace {
    events: Vec<HostEvent>,
    stamped: Vec<(u64, HostEvent)>,
    download_cancel: Option<CancellationToken>,
}

enum DownloadBehavior {
    Immediate(DownloadOutcome),
    WaitCancel,
    WaitGate(oneshot::Receiver<DownloadOutcome>),
    /// Finishes successfully once cancelled: the file was renamed into place
    /// just before the Cancel reached the download task.
    FinishAfterCancel(PathBuf),
    Panic,
}

enum GgufBehavior {
    Immediate,
    WaitGate(oneshot::Receiver<()>),
}

struct FakeHost {
    trace: Arc<Mutex<HostTrace>>,
    notify: Arc<Notify>,
    next_download_id: u64,
    download_behaviors: VecDeque<DownloadBehavior>,
    gguf_behaviors: VecDeque<GgufBehavior>,
}

fn record_host(trace: &Arc<Mutex<HostTrace>>, notify: &Arc<Notify>, event: HostEvent) {
    let seq = NEXT_SEQ.fetch_add(1, Ordering::SeqCst);
    {
        let mut trace = trace.lock().unwrap();
        trace.stamped.push((seq, event.clone()));
        trace.events.push(event);
    }
    notify.notify_waiters();
}

impl FakeHost {
    fn new() -> (Self, Arc<Mutex<HostTrace>>, Arc<Notify>) {
        let trace = Arc::new(Mutex::new(HostTrace::default()));
        let notify = Arc::new(Notify::new());
        let host = Self {
            trace: Arc::clone(&trace),
            notify: Arc::clone(&notify),
            next_download_id: 0,
            download_behaviors: VecDeque::new(),
            gguf_behaviors: VecDeque::new(),
        };
        (host, trace, notify)
    }

    fn record(&self, event: HostEvent) {
        record_host(&self.trace, &self.notify, event);
    }
}

impl Host for FakeHost {
    type GgufResult = PathBuf;

    fn sync_pairing(&mut self) {
        self.record(HostEvent::SyncPairing);
    }

    fn pair_deny(&mut self) {
        self.record(HostEvent::PairDeny);
    }

    async fn pair_forget(&mut self) {
        self.record(HostEvent::PairForget);
    }

    fn tick_housekeeping(&mut self, _ticks: u32) {}

    async fn drain_on_shutdown(&mut self) {
        self.record(HostEvent::Drained);
    }

    fn show_preferences(&mut self, snapshot: preferences::Shared) {
        self.record(HostEvent::ShowPreferences(snapshot.preferences));
    }

    fn apply_interface(&mut self, snapshot: preferences::Shared) {
        // Intentionally does NOT update i18n synchronously,
        // faithfully mimicking async UI dispatch.
        self.record(HostEvent::ApplyInterface(snapshot.preferences.interface));
    }

    fn show_save_steps(&mut self, steps: &SaveSteps) {
        self.record(HostEvent::ShowSaveSteps(steps.rendered()));
    }

    fn relabel_saving(&mut self) {
        self.record(HostEvent::RelabelSaving { english: (i18n::current() == i18n::Lang::En) });
    }

    fn relabel_loading(&mut self, loads_workers: bool) {
        self.record(HostEvent::RelabelLoading { english: (i18n::current() == i18n::Lang::En), loads_workers });
    }

    fn alarm(&mut self, message: Msg, recovery: AlarmRecovery) {
        self.record(HostEvent::Alarm { message: message.get().to_owned(), recovery });
    }

    fn api_check(
        &mut self,
        _draft: ApiDraft,
        _key: Option<manga_lens_core::api_key::ApiKey>,
        _cancel: CancellationToken,
        saved: Option<ApiState>,
        _shutdown: CancellationToken,
    ) {
        self.record(HostEvent::ApiCheckStarted { saved_api: saved });
    }

    fn abort_api_check(&mut self, _cancel: &CancellationToken, message: Msg) {
        self.record(HostEvent::ApiCheckAborted { message: message.get().to_owned() });
    }

    fn inspect_gguf(&mut self, path: PathBuf, _pick: u64) -> JoinHandle<Self::GgufResult> {
        self.record(HostEvent::InspectionStarted(path.clone()));
        let behavior = self.gguf_behaviors.pop_front().unwrap_or(GgufBehavior::Immediate);
        let trace = Arc::clone(&self.trace);
        let notify = Arc::clone(&self.notify);
        match behavior {
            GgufBehavior::Immediate => tokio::spawn(async move {
                record_host(&trace, &notify, HostEvent::InspectionDone(path.clone()));
                path
            }),
            GgufBehavior::WaitGate(gate) => tokio::spawn(async move {
                drop(gate.await);
                record_host(&trace, &notify, HostEvent::InspectionDone(path.clone()));
                path
            }),
        }
    }

    fn finish_gguf(&mut self, result: Self::GgufResult, after_save: AfterSave) {
        self.record(HostEvent::GgufFinished(result, after_save));
    }

    fn set_download_cancel(&mut self, cancel: Option<CancellationToken>) {
        let is_some = cancel.is_some();
        {
            let mut trace = self.trace.lock().unwrap();
            trace.download_cancel = cancel;
        }
        self.record(HostEvent::DownloadCancelSlot(is_some));
    }

    fn start_download(&mut self, cancel: CancellationToken) -> Option<JoinHandle<DownloadOutcome>> {
        self.next_download_id += 1;
        self.record(HostEvent::DownloadStarted(self.next_download_id));
        let behavior = self
            .download_behaviors
            .pop_front()
            .unwrap_or_else(|| DownloadBehavior::Immediate(DownloadOutcome::Finished(PathBuf::from("default.gguf"))));
        let handle = match behavior {
            DownloadBehavior::Immediate(outcome) => tokio::spawn(async move { outcome }),
            DownloadBehavior::WaitCancel => {
                let trace = Arc::clone(&self.trace);
                let notify = Arc::clone(&self.notify);
                tokio::spawn(async move {
                    cancel.cancelled().await;
                    record_host(&trace, &notify, HostEvent::DownloadTaskEnded);
                    DownloadOutcome::Failed(Msg::capture(|| "cancelled".to_owned()))
                })
            }
            DownloadBehavior::WaitGate(gate) => tokio::spawn(async move {
                tokio::select! {
                    () = cancel.cancelled() => DownloadOutcome::Failed(Msg::capture(|| "cancelled".to_owned())),
                    res = gate => res.unwrap_or_else(|_| DownloadOutcome::Failed(Msg::capture(|| "dropped".to_owned()))),
                }
            }),
            DownloadBehavior::FinishAfterCancel(path) => tokio::spawn(async move {
                cancel.cancelled().await;
                DownloadOutcome::Finished(path)
            }),
            DownloadBehavior::Panic => tokio::spawn(async move {
                panic!("boom in download");
            }),
        };
        Some(handle)
    }

    fn finish_download(&mut self, outcome: Result<DownloadOutcome, Msg>) -> Option<(PathBuf, u64)> {
        match outcome {
            Ok(DownloadOutcome::Finished(path)) => Some((path, 0)),
            Ok(DownloadOutcome::Failed(message)) | Err(message) => {
                self.record(HostEvent::Alarm { message: message.get().to_owned(), recovery: AlarmRecovery::None });
                None
            }
        }
    }

    fn cancel_deferred_save(&mut self, _cancel: &CancellationToken) {
        self.record(HostEvent::CancelDeferredSave);
    }

    fn abort_save(&mut self, _cancel: &CancellationToken, message: Msg) {
        self.record(HostEvent::AbortSave { message: message.get().to_owned() });
    }

    fn close_jobs(&mut self, cancel_active: bool) {
        self.record(HostEvent::CloseJobs(cancel_active));
    }
}

async fn wait_core(
    trace: &Arc<Mutex<CoreTrace>>,
    notify: &Arc<Notify>,
    label: &str,
    pred: impl Fn(&CoreTrace) -> bool,
) {
    with_timeout(
        async {
            loop {
                let notified = notify.notified();
                if pred(&trace.lock().unwrap()) {
                    return;
                }
                notified.await;
            }
        },
        label,
    )
    .await;
}

async fn wait_host(
    trace: &Arc<Mutex<HostTrace>>,
    notify: &Arc<Notify>,
    label: &str,
    pred: impl Fn(&HostTrace) -> bool,
) {
    with_timeout(
        async {
            loop {
                let notified = notify.notified();
                if pred(&trace.lock().unwrap()) {
                    return;
                }
                notified.await;
            }
        },
        label,
    )
    .await;
}

fn spawn_engine(
    core: FakeCore,
    host: FakeHost,
    store: Arc<Store>,
    watch: PreferencesWatch,
) -> (mpsc::UnboundedSender<Command>, CancellationToken, JoinHandle<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let inputs = Inputs {
        commands: rx,
        preferences: store,
        watch,
        shutdown: shutdown.clone(),
    };
    let handle = tokio::spawn(schedule::run(core, host, inputs));
    (tx, shutdown, handle)
}

/// Ticks, pairing commands, GGUF inspection, and `ApiCheck` remain responsive while initial load is blocked.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn pairing_and_commands_stay_responsive_during_initial_load() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    let (load_tx, load_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: false,
        set_exited: None,
    });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial start_runtime entered", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    tokio::time::advance(Duration::from_millis(100)).await;
    tokio::time::advance(Duration::from_secs(1)).await;

    tx.send(Command::PairDeny).unwrap();
    tx.send(Command::PairForget).unwrap();
    tx.send(Command::Gguf(PathBuf::from("a.gguf"), 0)).unwrap();
    tx.send(Command::ApiCheck {
        draft: ApiDraft::default(),
        key: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();

    tokio::time::advance(Duration::from_secs(1)).await;

    wait_host(&host_trace, &host_notify, "host events during initial load", |t| {
        let syncs = t.events.iter().filter(|e| matches!(e, HostEvent::SyncPairing)).count();
        syncs >= 2
            && t.events.contains(&HostEvent::PairDeny)
            && t.events.contains(&HostEvent::PairForget)
            && t.events.contains(&HostEvent::GgufFinished(PathBuf::from("a.gguf"), AfterSave::NotSaving))
            && t.events.iter().any(|e| matches!(e, HostEvent::ApiCheckStarted { .. }))
    })
    .await;

    assert!(
        !core_trace.lock().unwrap().events.contains(&CoreEvent::StartRuntimeEnd),
        "load_gate must still be held"
    );

    load_tx.send(()).ok(); // receiver may already be gone
    stop_engine(&tx, handle).await;
}

/// Ticks, pairing commands, and preferences updates stay responsive while Save is blocked.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn pairing_and_preferences_stay_responsive_during_save() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    let (save_tx, save_rx) = oneshot::channel();
    core.save_behaviors.push_back(SaveBehavior::WaitGate { gate: save_rx });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        Arc::clone(&store),
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();

    wait_core(&core_trace, &core_notify, "save entered", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 1, .. }))
    })
    .await;

    store.update(|p| p.theme = Theme::Dark).unwrap();
    tokio::time::advance(Duration::from_secs(1)).await;
    tx.send(Command::PairDeny).unwrap();

    wait_host(&host_trace, &host_notify, "host events during save", |t| {
        t.events.iter().any(|e| matches!(e, HostEvent::ShowPreferences(p) if p.theme == Theme::Dark))
            && t.events.contains(&HostEvent::SyncPairing)
            && t.events.contains(&HostEvent::PairDeny)
    })
    .await;

    assert!(
        !core_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, CoreEvent::SaveEnd { .. })),
        "save_gate must still be held"
    );

    save_tx.send(()).ok(); // receiver may already be gone
    stop_engine(&tx, handle).await;
}

/// `ApiCheck` uses `summary.saved_api` and GGUF inspection finishes while initial load is blocked.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn apicheck_and_gguf_work_during_initial_load() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let sample = sample_api_state();
    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    core.summary.saved_api = Some(sample.clone());
    let (load_tx, load_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: false,
        set_exited: None,
    });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial load entered", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    tx.send(Command::ApiCheck {
        draft: ApiDraft::default(),
        key: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    tx.send(Command::Gguf(PathBuf::from("m.gguf"), 0)).unwrap();

    wait_host(&host_trace, &host_notify, "apicheck and gguf during load", |t| {
        t.events.contains(&HostEvent::ApiCheckStarted { saved_api: Some(sample.clone()) })
            && t.events.contains(&HostEvent::GgufFinished(PathBuf::from("m.gguf"), AfterSave::NotSaving))
    })
    .await;

    assert!(
        !core_trace.lock().unwrap().events.contains(&CoreEvent::StartRuntimeEnd),
        "load_gate must still be held"
    );

    load_tx.send(()).ok(); // receiver may already be gone
    stop_engine(&tx, handle).await;
}

/// Save arriving during initial load is deferred by the live loop and runs strictly sequentially after load.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn save_during_load_is_deferred_and_runs_strictly_sequentially() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    let (load_tx, load_rx) = oneshot::channel();
    let (save_tx, save_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: false,
        set_exited: None,
    });
    core.save_behaviors.push_back(SaveBehavior::WaitGate { gate: save_rx });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial load entered", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();

    // Advance 1 s so SyncPairing proves the loop is alive and queued Save while load_gate is held.
    tokio::time::advance(Duration::from_secs(1)).await;
    wait_host(&host_trace, &host_notify, "sync_pairing while load held", |t| {
        t.events.contains(&HostEvent::SyncPairing)
    })
    .await;

    assert!(
        !core_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, CoreEvent::SaveStart { .. })),
        "save must not start while initial load holds the core"
    );

    load_tx.send(()).ok(); // receiver may already be gone
    wait_core(&core_trace, &core_notify, "deferred save started", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 1, .. }))
    })
    .await;

    save_tx.send(()).ok(); // receiver may already be gone
    wait_core(&core_trace, &core_notify, "deferred save ended", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveEnd { tag: 1, .. }))
    })
    .await;

    stop_engine(&tx, handle).await;

    let trace = core_trace.lock().unwrap();
    assert_eq!(trace.max_concurrent_ops, 1);
    assert_eq!(
        trace.events,
        vec![
            CoreEvent::StartRuntimeStart,
            CoreEvent::StartRuntimeEnd,
            CoreEvent::CheckExited(None),
            CoreEvent::SaveStart { tag: 1, cancelled: false, shutdown_cancelled: false },
            CoreEvent::SaveEnd { tag: 1, cancelled: false, shutdown_cancelled: false },
            CoreEvent::CheckExited(None),
            CoreEvent::Stop,
        ]
    );
}

/// Multiple Saves queued while a Save is active run strictly FIFO with independent cancel tokens.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn save_during_save_runs_fifo_with_independent_cancel_tokens() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    let (gate_1_tx, gate_1_rx) = oneshot::channel();
    core.save_behaviors.push_back(SaveBehavior::WaitGate { gate: gate_1_rx });
    core.save_behaviors.push_back(SaveBehavior::Immediate);
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    let tok_1 = CancellationToken::new();
    let tok_2 = CancellationToken::new();
    let tok_3 = CancellationToken::new();

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: tok_1.clone(),
    })
    .unwrap();

    wait_core(&core_trace, &core_notify, "save 1 started", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 1, .. }))
    })
    .await;

    tx.send(Command::Save {
        draft: draft_with_tag(2),
        key: None,
        consent: None,
        cancel: tok_2.clone(),
    })
    .unwrap();
    tx.send(Command::Save {
        draft: draft_with_tag(3),
        key: None,
        consent: None,
        cancel: tok_3.clone(),
    })
    .unwrap();

    tokio::time::advance(Duration::from_secs(1)).await;
    wait_host(&host_trace, &host_notify, "sync_pairing during save 1", |t| {
        t.events.contains(&HostEvent::SyncPairing)
    })
    .await;

    // Cancel only tok_2 to prove each Save observes its own independent token.
    tok_2.cancel();
    wait_host(&host_trace, &host_notify, "save 2 cancelled while queued", |t| {
        t.events.contains(&HostEvent::CancelDeferredSave)
    })
    .await;

    gate_1_tx.send(()).ok(); // receiver may already be gone

    wait_core(&core_trace, &core_notify, "save 3 finished", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveEnd { tag: 3, .. }))
    })
    .await;

    stop_engine(&tx, handle).await;

    let trace = core_trace.lock().unwrap();
    assert_eq!(trace.max_concurrent_ops, 1);
    let save_starts: Vec<(u32, bool)> = trace
        .events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::SaveStart { tag, cancelled, .. } => Some((*tag, *cancelled)),
            _ => None,
        })
        .collect();
    assert_eq!(save_starts, vec![(1, false), (3, false)]);
    let cancel_count = host_trace
        .lock()
        .unwrap()
        .events
        .iter()
        .filter(|e| matches!(e, HostEvent::CancelDeferredSave))
        .count();
    assert_eq!(cancel_count, 1);
}

/// Multiple Recover commands sent during initial load coalesce into a single deferred Recover.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn recover_during_load_is_deferred_and_coalesces_duplicates() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    let (load_tx, load_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: false,
        set_exited: None,
    });
    core.start_behaviors.push_back(StartBehavior::Immediate);
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial load started", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    tx.send(Command::Recover).unwrap();
    tx.send(Command::Recover).unwrap();
    tx.send(Command::Recover).unwrap();

    tokio::time::advance(Duration::from_secs(1)).await;
    wait_host(&host_trace, &host_notify, "sync_pairing during load", |t| {
        t.events.contains(&HostEvent::SyncPairing)
    })
    .await;

    load_tx.send(()).ok(); // receiver may already be gone
    wait_core(&core_trace, &core_notify, "coalesced recover finished", |t| {
        t.events.iter().filter(|e| matches!(e, CoreEvent::StartRuntimeEnd)).count() == 2
    })
    .await;

    tokio::task::yield_now().await;
    stop_engine(&tx, handle).await;

    let trace = core_trace.lock().unwrap();
    assert_eq!(trace.max_concurrent_ops, 1);
    assert_eq!(
        trace.events.iter().filter(|e| matches!(e, CoreEvent::StartRuntimeStart)).count(),
        2
    );
    assert_eq!(
        trace.events.iter().filter(|e| matches!(e, CoreEvent::StartRuntimeEnd)).count(),
        2
    );
}

/// A deferred Save cancelled while the core is busy releases the window immediately without calling `Core::save`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn cancelled_deferred_save_releases_window_while_busy() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    let (load_tx, load_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: false,
        set_exited: None,
    });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial load started", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    let tok = CancellationToken::new();
    tx.send(Command::Save {
        draft: draft_with_tag(7),
        key: None,
        consent: None,
        cancel: tok.clone(),
    })
    .unwrap();
    tx.send(Command::PairDeny).unwrap();
    wait_host(&host_trace, &host_notify, "save 7 routed before cancel", |t| {
        t.events.contains(&HostEvent::PairDeny)
    })
    .await;
    tok.cancel();

    wait_host(&host_trace, &host_notify, "cancel_deferred_save while load held", |t| {
        t.events.contains(&HostEvent::CancelDeferredSave)
    })
    .await;
    assert!(
        !core_trace.lock().unwrap().events.contains(&CoreEvent::StartRuntimeEnd),
        "load_gate must still be held"
    );

    load_tx.send(()).ok(); // receiver may already be gone
    wait_core(&core_trace, &core_notify, "initial load ended", |t| {
        t.events.contains(&CoreEvent::StartRuntimeEnd)
    })
    .await;

    stop_engine(&tx, handle).await;

    let trace = core_trace.lock().unwrap();
    assert!(!trace.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 7, .. })));
}

/// `CheckExited` is never called while core is busy, and is called immediately when core returns.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn worker_death_during_operation_is_checked_once_core_returns() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    let (load_tx, load_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: false,
        set_exited: Some(WorkerId::Ocr),
    });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial load started", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    wait_host(&host_trace, &host_notify, "4 sync_pairing ticks", |t| {
        t.events.iter().filter(|e| matches!(e, HostEvent::SyncPairing)).count() >= 4
    })
    .await;

    assert!(
        !core_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, CoreEvent::CheckExited(_))),
        "check_exited must not be called while Busy"
    );
    assert!(
        !host_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, HostEvent::Alarm { .. })),
        "no alarm before op finishes"
    );

    load_tx.send(()).ok(); // receiver may already be gone
    let t0 = tokio::time::Instant::now();
    wait_host(&host_trace, &host_notify, "immediate OCR alarm after op returns", |t| {
        t.events.iter().any(|e| matches!(e, HostEvent::Alarm { message, .. } if message.contains("OCR")))
    })
    .await;
    assert_eq!(t0.elapsed(), Duration::ZERO);

    assert!(
        core_trace
            .lock()
            .unwrap()
            .events
            .contains(&CoreEvent::CheckExited(Some(WorkerId::Ocr)))
    );

    stop_engine(&tx, handle).await;
}

/// An interface change made after startup `borrow_and_update()` and before `schedule::run` reaches the window once.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn interface_change_before_loop_starts_reaches_window_once() {
    let _i18n = EnglishGuard::acquire().await;
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;
    assert_eq!(applied_interface, Interface::Vi);

    store.update_stamped(|| true, Intent { interface: Some(stamp_now()), ..Intent::default() }, |p| p.interface = Interface::En).unwrap();

    let (core, core_trace, core_notify) = FakeCore::new(false);
    let (host, host_trace, _host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "show_runtime in English", |t| {
        t.events.contains(&CoreEvent::ShowRuntime { english: true })
    })
    .await;

    stop_engine(&tx, handle).await;

    let apply_count = host_trace
        .lock()
        .unwrap()
        .events
        .iter()
        .filter(|e| matches!(e, HostEvent::ApplyInterface(Interface::En)))
        .count();
    assert_eq!(apply_count, 1);
}

/// An interface change during initial load applies immediately, relabels loading, and updates runtime captions on completion.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn interface_change_during_initial_load_reaches_window_once() {
    let _i18n = EnglishGuard::acquire().await;
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    core.summary.loads_workers = true;
    let (load_tx, load_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: false,
        set_exited: None,
    });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        Arc::clone(&store),
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial load started", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    store.update_stamped(|| true, Intent { interface: Some(stamp_now()), ..Intent::default() }, |p| p.interface = Interface::En).unwrap();

    wait_host(&host_trace, &host_notify, "relabel_loading during initial load", |t| {
        t.events.contains(&HostEvent::RelabelLoading {
            english: true,
            loads_workers: true,
        })
    })
    .await;

    assert_eq!(i18n::current(), i18n::Lang::En);
    assert_eq!(
        host_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| matches!(e, HostEvent::ApplyInterface(Interface::En)))
            .count(),
        1
    );

    load_tx.send(()).ok(); // receiver may already be gone
    wait_core(&core_trace, &core_notify, "show_runtime after load completes", |t| {
        t.events.contains(&CoreEvent::ShowRuntime { english: true })
    })
    .await;

    stop_engine(&tx, handle).await;
}

/// Interface switch sets `(i18n::current() == i18n::Lang::En)` synchronously on the engine thread before `Core::show_runtime`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn interface_switch_sets_i18n_before_computing_captions() {
    let _i18n = EnglishGuard::acquire().await;
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (core, core_trace, core_notify) = FakeCore::new(false);
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        Arc::clone(&store),
        PreferencesWatch { changes, applied_interface },
    );

    // Change the language only once the loop runs (its first tick syncs the
    // pairing), so this test isolates the i18n order from the late
    // subscription covered by the earlier interface-change tests.
    wait_host(&host_trace, &host_notify, "loop running", |t| t.events.contains(&HostEvent::SyncPairing)).await;
    store.update_stamped(|| true, Intent { interface: Some(stamp_now()), ..Intent::default() }, |p| p.interface = Interface::En).unwrap();

    wait_core(&core_trace, &core_notify, "show_runtime observed English", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::ShowRuntime { .. }))
    })
    .await;

    stop_engine(&tx, handle).await;

    assert!(
        core_trace
            .lock()
            .unwrap()
            .events
            .contains(&CoreEvent::ShowRuntime { english: true }),
        "Core::show_runtime must observe (i18n::current() == i18n::Lang::En) == true"
    );
}

/// Quit during initial load cancels `start_runtime` promptly without emitting an alarm.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn quit_cancels_initial_load_promptly() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    core.start_behaviors.push_back(StartBehavior::WaitCancel);
    let (host, host_trace, _host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial load started", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    tx.send(Command::Quit).unwrap();
    join_engine_within(handle, Duration::from_secs(1), "quit during initial load").await;

    assert!(host_trace.lock().unwrap().events.contains(&HostEvent::CloseJobs(true)));
    assert!(
        !host_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, HostEvent::Alarm { .. }))
    );
    assert!(core_trace.lock().unwrap().events.contains(&CoreEvent::Stop));
}

/// Quit during Save cancels the running Save, drops deferred Save/Recover, and exits promptly.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn quit_during_save_cancels_save_and_drops_deferred() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    core.save_behaviors.push_back(SaveBehavior::WaitCancel);
    let (host, host_trace, _host_notify) = FakeHost::new();

    let (tx, shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    let tok_1 = CancellationToken::new();
    let tok_2 = CancellationToken::new();
    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: tok_1.clone(),
    })
    .unwrap();

    wait_core(&core_trace, &core_notify, "save 1 started", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 1, .. }))
    })
    .await;

    tx.send(Command::Save {
        draft: draft_with_tag(2),
        key: None,
        consent: None,
        cancel: tok_2.clone(),
    })
    .unwrap();
    tx.send(Command::Recover).unwrap();
    tx.send(Command::Quit).unwrap();

    join_engine_within(handle, Duration::from_secs(1), "quit during Save").await;

    assert!(tok_1.is_cancelled());
    assert!(shutdown.is_cancelled());
    assert!(host_trace.lock().unwrap().events.contains(&HostEvent::CloseJobs(true)));

    let trace = core_trace.lock().unwrap();
    assert!(trace.events.contains(&CoreEvent::SaveEnd {
        tag: 1,
        cancelled: true,
        shutdown_cancelled: true,
    }));
    assert!(!trace.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 2, .. })));
    assert!(!trace.events.contains(&CoreEvent::StartRuntimeStart));
    assert!(trace.events.contains(&CoreEvent::Stop));
}

#[derive(Default)]
struct FakeSaveRuntime {
    fail_verify: Option<Verify>,
    cancel_save_on_verify: Option<CancellationToken>,
    cancel_shutdown_on_verify: Option<CancellationToken>,
    block_second_start: bool,
    start_count: usize,
    check_alive_error: Option<String>,
}

impl Runtime for FakeSaveRuntime {
    fn stop(&mut self) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Ok(()))
    }

    async fn start(&mut self, _target: &Target, _cancel: &CancellationToken) -> Result<(), RuntimeError> {
        self.start_count += 1;
        if self.block_second_start && self.start_count >= 2 {
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    fn verify(
        &mut self,
        stage: Verify,
        _target: &Target,
        _cancel: &CancellationToken,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        if let Some(shutdown) = &self.cancel_shutdown_on_verify {
            shutdown.cancel();
        }
        let result = if self.fail_verify == Some(stage) {
            if let Some(save_cancel) = &self.cancel_save_on_verify {
                save_cancel.cancel();
                Err(RuntimeError(Msg::capture(|| "cancelled".to_owned())))
            } else {
                Err(RuntimeError(Msg::capture(|| "verify failed".to_owned())))
            }
        } else {
            Ok(())
        };
        std::future::ready(result)
    }

    fn check_alive(&mut self) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        let result = match &self.check_alive_error {
            Some(message) => Err(RuntimeError(Msg::capture(|| message.clone()))),
            None => Ok(()),
        };
        std::future::ready(result)
    }
}

fn setup_save_layout() -> (tempfile::TempDir, Layout) {
    let dir = tempfile::tempdir().unwrap();
    let reader = dir.path().join("reader");
    std::fs::create_dir_all(&reader).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reader");
    for name in ["ctd-lock.json", "restorer-lock.json", "ocr-lock.json"] {
        std::fs::copy(source.join(name), reader.join(name)).unwrap();
    }
    let layout = Layout::new(dir.path().to_path_buf());
    (dir, layout)
}

fn api_draft(detector: Detector) -> Draft {
    let mut draft = Draft {
        mode: Mode::Api,
        api: ApiDraft {
            provider: Provider::Ollama,
            url: "http://127.0.0.1:11434/v1/chat/completions".to_owned(),
            model: "qwen2.5".to_owned(),
            ..ApiDraft::default()
        },
        ..Draft::default()
    };
    draft.detector.model = detector;
    draft
}

fn ready_api_plan(saved: Option<&Target>, draft: &Draft) -> save::Plan {
    let consent = draft.api.url.as_str();
    let req = Request {
        saved,
        draft,
        key: None,
        consent: Some(consent),
        key_status: manga_lens_core::api_key::KeyStatus::Absent,
        api_unavailable: None,
        workers_ready: false,
        previous_stale: false,
    };
    match save::prepare(req, &CancellationToken::new()).unwrap() {
        Prepared::Ready(plan) => plan,
        other => panic!("expected Prepared::Ready, got {other:?}"),
    }
}

/// `UntilShutdown` restarts previous workers on user Cancel Save, but skips restarting on Quit/shutdown.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn save_rollback_skips_restarting_previous_workers_on_shutdown() {
    let (_dir, layout) = setup_save_layout();
    let initial_draft = api_draft(Detector::Ctd);
    let initial_plan = ready_api_plan(None, &initial_draft);
    let mut seed_runtime = FakeSaveRuntime::default();
    save::apply(&layout, &initial_plan, &mut seed_runtime, &CancellationToken::new(), |_, _| {})
        .await
        .unwrap();
    let saved = initial_plan.next().clone();
    let detector_sel_path = layout.runtime().join("detector").join("selection.json");
    let before_bytes = std::fs::read(&detector_sel_path).unwrap();

    // (a) User Cancel Save (shutdown NOT cancelled): rollback restores files AND restarts previous.
    let next_draft = api_draft(Detector::PpOcrV6Small);
    let plan = ready_api_plan(Some(&saved), &next_draft);
    let caller_cancel = CancellationToken::new();
    let mut rt_a = UntilShutdown::new(
        FakeSaveRuntime {
            fail_verify: Some(Verify::Detector),
            cancel_save_on_verify: Some(caller_cancel.clone()),
            ..FakeSaveRuntime::default()
        },
        CancellationToken::new(),
    );
    let err_a = save::apply(&layout, &plan, &mut rt_a, &caller_cancel, |_, _| {})
        .await
        .unwrap_err();
    assert!(caller_cancel.is_cancelled());
    assert_eq!(err_a.recovery, Recovery::Restarted);
    assert_eq!(std::fs::read(&detector_sel_path).unwrap(), before_bytes);

    // (b) App Quit during Save (shutdown cancelled): rollback restores files and skips slow restart.
    let shutdown = CancellationToken::new();
    let mut rt_b = UntilShutdown::new(
        FakeSaveRuntime {
            fail_verify: Some(Verify::Detector),
            cancel_shutdown_on_verify: Some(shutdown.clone()),
            block_second_start: true,
            ..FakeSaveRuntime::default()
        },
        shutdown,
    );
    let err_b = tokio::time::timeout(
        Duration::from_secs(1),
        save::apply(&layout, &plan, &mut rt_b, &CancellationToken::new(), |_, _| {}),
    )
    .await
    .expect("rollback must not hang restarting previous workers when shutdown is cancelled")
    .unwrap_err();
    let recovery = &err_b.recovery;
    assert!(
        matches!(recovery, Recovery::RestartFailed(_)),
        "expected RestartFailed on shutdown, got {recovery:?}"
    );
    assert_eq!(std::fs::read(&detector_sel_path).unwrap(), before_bytes);
}

/// Quit cancels any active download, awaits it before returning, and clears the cancel slot.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn quit_cancels_running_download_and_clears_slot() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (core, _core_trace, _core_notify) = FakeCore::new(false);
    let (mut host, host_trace, host_notify) = FakeHost::new();
    host.download_behaviors.push_back(DownloadBehavior::WaitCancel);

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Download).unwrap();
    wait_host(&host_trace, &host_notify, "download 1 started", |t| {
        t.events.contains(&HostEvent::DownloadStarted(1))
    })
    .await;

    tx.send(Command::Quit).unwrap();
    join_engine_within(handle, Duration::from_secs(1), "quit while download was running").await;

    let guard = host_trace.lock().unwrap();
    let len = guard.events.len();
    assert!(len >= 3, "expected at least 3 host events, got {:?}", guard.events);
    // Quit settles the jobs first, then ends and clears the download.
    assert_eq!(
        &guard.events[len - 3..],
        &[HostEvent::Drained, HostEvent::DownloadTaskEnded, HostEvent::DownloadCancelSlot(false)]
    );
}

/// Double-clicking Download is single-flight and preserves the first download's cancel token.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn double_click_download_is_single_flight_and_preserves_cancel_token() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (core, _core_trace, _core_notify) = FakeCore::new(false);
    let (mut host, host_trace, host_notify) = FakeHost::new();
    host.download_behaviors.push_back(DownloadBehavior::WaitCancel);
    host.download_behaviors.push_back(DownloadBehavior::Immediate(
        DownloadOutcome::Finished(PathBuf::from("default.gguf")),
    ));

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Download).unwrap();
    tx.send(Command::Download).unwrap();

    wait_host(&host_trace, &host_notify, "download 1 started", |t| {
        t.events.contains(&HostEvent::DownloadStarted(1))
    })
    .await;
    tokio::task::yield_now().await;

    let cancel = {
        let trace = host_trace.lock().unwrap();
        let started_count = trace
            .events
            .iter()
            .filter(|e| matches!(e, HostEvent::DownloadStarted(_)))
            .count();
        assert_eq!(started_count, 1, "double-click must start only 1 download");
        trace.download_cancel.clone().expect("cancel slot must be populated")
    };

    cancel.cancel();
    wait_host(&host_trace, &host_notify, "download cancel slot cleared", |t| {
        t.download_cancel.is_none()
            && t.events.iter().any(|e| matches!(e, HostEvent::DownloadCancelSlot(false)))
    })
    .await;

    tx.send(Command::Download).unwrap();
    wait_host(&host_trace, &host_notify, "third download finished gguf", |t| {
        t.events.contains(&HostEvent::GgufFinished(PathBuf::from("default.gguf"), AfterSave::NotSaving))
    })
    .await;

    stop_engine(&tx, handle).await;
}

/// A download finishing while Core is busy clears the cancel slot and inspects GGUF immediately.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn download_finishing_while_core_is_busy_inspects_gguf_immediately() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    let (load_tx, load_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: false,
        set_exited: None,
    });
    let (mut host, host_trace, host_notify) = FakeHost::new();
    let (dl_tx, dl_rx) = oneshot::channel();
    host.download_behaviors.push_back(DownloadBehavior::WaitGate(dl_rx));

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial load started", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    tx.send(Command::Download).unwrap();
    wait_host(&host_trace, &host_notify, "download started", |t| {
        t.events.contains(&HostEvent::DownloadStarted(1))
    })
    .await;

    drop(dl_tx.send(DownloadOutcome::Finished(PathBuf::from("huihui.gguf"))));

    wait_host(&host_trace, &host_notify, "gguf inspected while core busy", |t| {
        t.download_cancel.is_none()
            && t.events.contains(&HostEvent::DownloadCancelSlot(false))
            && t.events.contains(&HostEvent::GgufFinished(PathBuf::from("huihui.gguf"), AfterSave::NotSaving))
    })
    .await;

    assert!(
        !core_trace.lock().unwrap().events.contains(&CoreEvent::StartRuntimeEnd),
        "load_gate must still be held"
    );

    load_tx.send(()).ok(); // receiver may already be gone
    stop_engine(&tx, handle).await;
}

/// A panic inside the download task clears the cancel slot and allows retrying Download.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn download_panic_clears_slot_and_allows_retry() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (core, _core_trace, _core_notify) = FakeCore::new(false);
    let (mut host, host_trace, host_notify) = FakeHost::new();
    host.download_behaviors.push_back(DownloadBehavior::Panic);
    host.download_behaviors.push_back(DownloadBehavior::Immediate(
        DownloadOutcome::Finished(PathBuf::from("retry.gguf")),
    ));

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Download).unwrap();
    wait_host(&host_trace, &host_notify, "slot cleared after download panic", |t| {
        t.events.contains(&HostEvent::DownloadStarted(1))
            && t.events.contains(&HostEvent::DownloadCancelSlot(false))
            && t.events.iter().any(|e| matches!(e, HostEvent::Alarm { .. }))
    })
    .await;

    tx.send(Command::Download).unwrap();
    wait_host(&host_trace, &host_notify, "retry download finished", |t| {
        t.events.contains(&HostEvent::GgufFinished(PathBuf::from("retry.gguf"), AfterSave::NotSaving))
    })
    .await;

    stop_engine(&tx, handle).await;
}

/// A download that finished just as the user cancelled is
/// treated as cancelled: its model is never selected or inspected.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_download_cancelled_as_it_finished_selects_nothing() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;
    let (core, _core_trace, _core_notify) = FakeCore::new(false);
    let (mut host, host_trace, host_notify) = FakeHost::new();
    host.download_behaviors.push_back(DownloadBehavior::FinishAfterCancel(PathBuf::from("late.gguf")));
    let (tx, _shutdown, handle) = spawn_engine(core, host, store, PreferencesWatch { changes, applied_interface });

    tx.send(Command::Download).unwrap();
    wait_host(&host_trace, &host_notify, "download started", |t| t.download_cancel.is_some()).await;
    let cancel = host_trace.lock().unwrap().download_cancel.clone().unwrap();
    cancel.cancel();
    wait_host(&host_trace, &host_notify, "download reported", |t| {
        t.events.contains(&HostEvent::DownloadCancelSlot(false)) && t.events.iter().any(|e| matches!(e, HostEvent::Alarm { .. }))
    })
    .await;
    let events = host_trace.lock().unwrap().events.clone();
    assert!(
        !events.iter().any(|e| matches!(e, HostEvent::InspectionStarted(_) | HostEvent::InspectionDone(_) | HostEvent::GgufFinished(..))),
        "a cancelled download must not be selected: {events:?}"
    );
    stop_engine(&tx, handle).await;
    // Quit drains cancelled jobs (token holds) after stopping workers.
    assert!(host_trace.lock().unwrap().events.contains(&HostEvent::Drained), "Quit drains the jobs");
}

/// A panic inside Save transitions the slot to Lost, unlocks close, refuses further ops, and allows Quit.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn panic_in_save_transitions_to_lost_unlocks_close_and_refuses_further_ops() {
    // `lost_message()` is translated: hold the language for the whole test.
    let _i18n = EnglishGuard::acquire().await;
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, _core_notify) = FakeCore::new(false);
    core.save_behaviors.push_back(SaveBehavior::Panic);
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();

    let lost = lost_message().get().to_owned();
    wait_host(&host_trace, &host_notify, "lost alarm after save panic", |t| {
        t.events.contains(&HostEvent::CloseJobs(true))
            && t.events.contains(&HostEvent::AbortSave { message: lost.clone() })
            && t.events.contains(&HostEvent::Alarm {
                message: lost.clone(),
                recovery: AlarmRecovery::None,
            })
    })
    .await;

    let baseline_len = host_trace.lock().unwrap().events.len();
    // Ticks before the Save ran while the core was Ready may check for dead
    // workers; only calls after the core was lost are wrong.
    let core_baseline = core_trace.lock().unwrap().events.len();

    tx.send(Command::Recover).unwrap();
    tx.send(Command::Save {
        draft: draft_with_tag(2),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    tx.send(Command::ApiCheck {
        draft: ApiDraft::default(),
        key: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();

    tokio::time::advance(Duration::from_secs(1)).await;

    wait_host(&host_trace, &host_notify, "lost refusals and tick", |t| {
        let tail = &t.events[baseline_len..];
        tail.contains(&HostEvent::SyncPairing)
            && tail.contains(&HostEvent::AbortSave { message: lost.clone() })
            && tail.contains(&HostEvent::ApiCheckAborted { message: lost.clone() })
            && tail
                .iter()
                .filter(|e| matches!(e, HostEvent::Alarm { message, .. } if *message == lost))
                .count()
                >= 2
    })
    .await;

    assert!(
        !core_trace.lock().unwrap().events[core_baseline..]
            .iter()
            .any(|e| matches!(e, CoreEvent::CheckExited(_))),
        "tick must not call check_exited when Slot::Lost"
    );

    stop_engine(&tx, handle).await;
}

/// A panic during initial load transitions to Lost, drains deferred Save/Recover, and allows Quit.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn panic_in_load_transitions_to_lost_drains_deferred_and_allows_quit() {
    // `lost_message()` is translated: hold the language for the whole test.
    let _i18n = EnglishGuard::acquire().await;
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    let (load_tx, load_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: true,
        set_exited: None,
    });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial load started", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    tx.send(Command::Recover).unwrap();

    tokio::task::yield_now().await;
    load_tx.send(()).ok(); // receiver may already be gone

    let lost = lost_message().get().to_owned();
    wait_host(&host_trace, &host_notify, "lost drain after load panic", |t| {
        t.events.contains(&HostEvent::CloseJobs(true))
            && t.events.contains(&HostEvent::AbortSave { message: lost.clone() })
            && t.events.contains(&HostEvent::Alarm {
                message: lost.clone(),
                recovery: AlarmRecovery::None,
            })
    })
    .await;

    assert_eq!(
        core_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| matches!(e, CoreEvent::StartRuntimeStart))
            .count(),
        1,
        "deferred Recover must not run after Lost"
    );

    stop_engine(&tx, handle).await;
}

/// A solo Save with no language switch triggers zero redundant `ShowRuntime` or `ShowSaveSteps` calls.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn solo_save_preserves_ui_update_order() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    core.save_behaviors.push_back(SaveBehavior::SoloSteps);
    let (host, host_trace, _host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();

    wait_core(&core_trace, &core_notify, "solo save finished", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveEnd { tag: 1, .. }))
    })
    .await;

    stop_engine(&tx, handle).await;

    assert!(
        !core_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, CoreEvent::ShowRuntime { .. }))
    );
    assert!(
        !host_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, HostEvent::ShowSaveSteps(_)))
    );
}

/// `SaveSteps` identifies rows by typed `SaveRow` enum, surviving language switches and rollback.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn save_steps_identity_survives_language_switch_and_rollback() {
    let _i18n = EnglishGuard::acquire().await;
    i18n::set(i18n::Lang::Vi);

    let mut steps = SaveSteps::planned(&[Step::Stop, Step::Write, Step::Start, Step::Commit]);
    steps.update(Row::Step(Step::Stop), StepState::Active);
    steps.update(Row::Step(Step::Stop), StepState::Done);

    i18n::set(i18n::Lang::En);
    steps.update(Row::Step(Step::Write), StepState::Active);
    steps.update(Row::Step(Step::Write), StepState::Done);

    assert_eq!(
        steps.rendered(),
        vec![
            ("Check the model".to_owned(), Some(StepState::Done)),
            ("Stop the engine".to_owned(), Some(StepState::Done)),
            ("Write the configuration".to_owned(), Some(StepState::Done)),
            ("Load the models".to_owned(), None),
            ("Finish".to_owned(), None),
        ]
    );

    steps.update(Row::Step(Step::Start), StepState::Failed(Msg::capture(|| "OOM".to_owned())));
    steps.update(Row::Restore(true), StepState::Active);
    steps.update(Row::Restore(true), StepState::Done);

    assert_eq!(
        steps.rendered(),
        vec![
            ("Check the model".to_owned(), Some(StepState::Done)),
            ("Stop the engine".to_owned(), Some(StepState::Done)),
            ("Write the configuration".to_owned(), Some(StepState::Done)),
            ("Load the models".to_owned(), Some(StepState::Failed(Msg::capture(|| "OOM".to_owned())))),
            ("Restore the previous configuration and reload".to_owned(), Some(StepState::Done)),
        ]
    );
}

/// Switching language mid-Save immediately relabels all 5 rows and refreshes runtime captions on completion.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn language_switch_mid_save_keeps_all_rows_and_relabels() {
    let _i18n = EnglishGuard::acquire().await;
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (entered_tx, entered_rx) = oneshot::channel();
    let (gate_tx, gate_rx) = oneshot::channel();

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    core.save_behaviors.push_back(SaveBehavior::MidSaveSteps {
        entered: entered_tx,
        gate: gate_rx,
    });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        Arc::clone(&store),
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();

    with_timeout(entered_rx, "mid_save_gate reached").await.unwrap();

    store.update_stamped(|| true, Intent { interface: Some(stamp_now()), ..Intent::default() }, |p| p.interface = Interface::En).unwrap();

    wait_host(&host_trace, &host_notify, "immediate relabel mid-Save", |t| {
        t.events.contains(&HostEvent::RelabelSaving { english: true })
    })
    .await;

    gate_tx.send(()).ok(); // receiver may already be gone

    wait_core(&core_trace, &core_notify, "show_runtime after mid-Save switch", |t| {
        t.events.contains(&CoreEvent::ShowRuntime { english: true })
    })
    .await;

    stop_engine(&tx, handle).await;
}

struct InFlightCancelRuntime {
    entered: Option<oneshot::Sender<()>>,
    return_ok: bool,
}

impl Runtime for InFlightCancelRuntime {
    fn stop(&mut self) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Ok(()))
    }

    async fn start(&mut self, _target: &Target, cancel: &CancellationToken) -> Result<(), RuntimeError> {
        if self.return_ok {
            return Ok(());
        }
        if let Some(tx) = self.entered.take() {
            tx.send(()).ok(); // receiver may already be gone
        }
        cancel.cancelled().await;
        Err(RuntimeError(Msg::capture(|| "cancelled".to_owned())))
    }

    async fn verify(
        &mut self,
        _stage: Verify,
        _target: &Target,
        cancel: &CancellationToken,
    ) -> Result<(), RuntimeError> {
        if self.return_ok {
            return Ok(());
        }
        if let Some(tx) = self.entered.take() {
            tx.send(()).ok(); // receiver may already be gone
        }
        cancel.cancelled().await;
        Err(RuntimeError(Msg::capture(|| "cancelled".to_owned())))
    }
}

/// `UntilShutdown::start` and `UntilShutdown::verify` link `shutdown` to the inner `cancel` token without cancelling the caller's token.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn until_shutdown_cancels_inner_start_and_verify_in_flight() {
    let target = ready_api_plan(None, &api_draft(Detector::Ctd)).next().clone();

    // (1) & (2) for start: cancelling shutdown while inner start is in flight returns Err within 1 s
    // and leaves the caller-owned cancel token uncancelled.
    let shutdown = CancellationToken::new();
    let caller_cancel = CancellationToken::new();
    let (entered_tx, entered_rx) = oneshot::channel();
    let mut rt = UntilShutdown::new(
        InFlightCancelRuntime { entered: Some(entered_tx), return_ok: false },
        shutdown.clone(),
    );
    let target_start = target.clone();
    let cancel_start = caller_cancel.clone();
    let handle = tokio::spawn(async move { rt.start(&target_start, &cancel_start).await });

    with_timeout(entered_rx, "UntilShutdown::start entered").await.unwrap();
    shutdown.cancel();

    let res = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("UntilShutdown::start must return within 1 s when shutdown fires")
        .unwrap();
    assert!(res.is_err(), "UntilShutdown::start must return Err when shutdown cancels it");
    assert!(!caller_cancel.is_cancelled(), "caller cancel token must not be cancelled by shutdown");

    // (1) & (2) for verify: cancelling shutdown while inner verify is in flight returns Err within 1 s
    // and leaves the caller-owned cancel token uncancelled.
    let shutdown = CancellationToken::new();
    let caller_cancel = CancellationToken::new();
    let (entered_tx, entered_rx) = oneshot::channel();
    let mut rt = UntilShutdown::new(
        InFlightCancelRuntime { entered: Some(entered_tx), return_ok: false },
        shutdown.clone(),
    );
    let target_verify = target.clone();
    let cancel_verify = caller_cancel.clone();
    let handle = tokio::spawn(async move {
        rt.verify(Verify::Detector, &target_verify, &cancel_verify).await
    });

    with_timeout(entered_rx, "UntilShutdown::verify entered").await.unwrap();
    shutdown.cancel();

    let res = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("UntilShutdown::verify must return within 1 s when shutdown fires")
        .unwrap();
    assert!(res.is_err(), "UntilShutdown::verify must return Err when shutdown cancels it");
    assert!(!caller_cancel.is_cancelled(), "caller cancel token must not be cancelled by shutdown");

    // (3) Normal Ok completion followed by shutdown.cancel() leaves the caller token uncancelled.
    let shutdown = CancellationToken::new();
    let caller_cancel = CancellationToken::new();
    let mut rt = UntilShutdown::new(
        InFlightCancelRuntime { entered: None, return_ok: true },
        shutdown.clone(),
    );
    rt.start(&target, &caller_cancel).await.unwrap();
    shutdown.cancel();
    assert!(!caller_cancel.is_cancelled(), "caller cancel token must remain uncancelled after normal start");

    let shutdown = CancellationToken::new();
    let caller_cancel = CancellationToken::new();
    let mut rt = UntilShutdown::new(
        InFlightCancelRuntime { entered: None, return_ok: true },
        shutdown.clone(),
    );
    rt.verify(Verify::Detector, &target, &caller_cancel).await.unwrap();
    shutdown.cancel();
    assert!(!caller_cancel.is_cancelled(), "caller cancel token must remain uncancelled after normal verify");
}

/// `UntilShutdown::check_alive` forwards inner errors/Ok and returns the translated cancel error when shutdown is already cancelled.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn until_shutdown_forwards_check_alive_and_cancels_when_shutdown() {
    let _i18n = EnglishGuard::acquire().await;

    let mut rt_err = UntilShutdown::new(
        FakeSaveRuntime {
            check_alive_error: Some("worker X died".to_owned()),
            ..FakeSaveRuntime::default()
        },
        CancellationToken::new(),
    );
    assert_eq!(
        rt_err.check_alive().await,
        Err(RuntimeError(Msg::capture(|| "worker X died".to_owned())))
    );

    let mut rt_ok = UntilShutdown::new(FakeSaveRuntime::default(), CancellationToken::new());
    assert_eq!(rt_ok.check_alive().await, Ok(()));

    let shutdown = CancellationToken::new();
    shutdown.cancel();
    let mut rt_cancelled = UntilShutdown::new(FakeSaveRuntime::default(), shutdown);
    assert_eq!(
        rt_cancelled.check_alive().await,
        Err(RuntimeError(Msg::capture(|| match i18n::current() { i18n::Lang::Vi => "Đã hủy.", i18n::Lang::En => "Cancelled." }.to_owned())))
    );
}

/// GGUF inspection finishing while a Save owns the core is held until `SaveEnd` and superseded by a newer `Command::Gguf`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
#[expect(clippy::too_many_lines, reason = "one scenario with two phases (held result, then superseded result) reads best in order")]
async fn gguf_result_waits_for_running_save() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    let (save1_tx, save1_rx) = oneshot::channel();
    let (save2_tx, save2_rx) = oneshot::channel();
    core.save_behaviors.push_back(SaveBehavior::WaitGate { gate: save1_rx });
    core.save_behaviors.push_back(SaveBehavior::WaitGate { gate: save2_rx });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    // Part 1: GGUF result waits for Save 1 and is delivered after SaveEnd { tag: 1, .. }.
    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    wait_core(&core_trace, &core_notify, "save 1 started", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 1, .. }))
    })
    .await;

    tx.send(Command::Gguf(PathBuf::from("b.gguf"), 0)).unwrap();
    wait_host(&host_trace, &host_notify, "b.gguf inspection done", |t| {
        t.events.contains(&HostEvent::InspectionDone(PathBuf::from("b.gguf")))
    })
    .await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(
        !host_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, HostEvent::GgufFinished(_, _))),
        "GGUF result must not be delivered while Save 1 holds the core"
    );

    save1_tx.send(()).ok(); // receiver may already be gone
    wait_host(&host_trace, &host_notify, "b.gguf delivered after Save 1", |t| {
        t.events.contains(&HostEvent::GgufFinished(PathBuf::from("b.gguf"), AfterSave::Ok))
    })
    .await;

    let save1_end_seq = core_trace
        .lock()
        .unwrap()
        .stamped
        .iter()
        .find_map(|(seq, e)| matches!(e, CoreEvent::SaveEnd { tag: 1, .. }).then_some(*seq))
        .expect("SaveEnd for tag 1 must be recorded");
    let b_gguf_seqs: Vec<u64> = host_trace
        .lock()
        .unwrap()
        .stamped
        .iter()
        .filter_map(|(seq, e)| matches!(e, HostEvent::GgufFinished(p, _) if p == Path::new("b.gguf")).then_some(*seq))
        .collect();
    assert_eq!(b_gguf_seqs.len(), 1);
    assert!(b_gguf_seqs[0] > save1_end_seq, "b.gguf must be delivered after SaveEnd tag 1");

    // Part 2: A second Command::Gguf("c.gguf") while Save 2 is gated replaces the held "b.gguf".
    let host_baseline = host_trace.lock().unwrap().events.len();
    tx.send(Command::Save {
        draft: draft_with_tag(2),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    wait_core(&core_trace, &core_notify, "save 2 started", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 2, .. }))
    })
    .await;

    tx.send(Command::Gguf(PathBuf::from("b.gguf"), 0)).unwrap();
    wait_host(&host_trace, &host_notify, "b.gguf inspection done in phase 2", |t| {
        t.events[host_baseline..]
            .iter()
            .any(|e| matches!(e, HostEvent::InspectionDone(p) if p == Path::new("b.gguf")))
    })
    .await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(
        !host_trace.lock().unwrap().events[host_baseline..]
            .iter()
            .any(|e| matches!(e, HostEvent::GgufFinished(_, _))),
        "b.gguf result must not be delivered while Save 2 holds the core"
    );
    tx.send(Command::Gguf(PathBuf::from("c.gguf"), 0)).unwrap();
    wait_host(&host_trace, &host_notify, "c.gguf inspection done in phase 2", |t| {
        t.events[host_baseline..]
            .iter()
            .any(|e| matches!(e, HostEvent::InspectionDone(p) if p == Path::new("c.gguf")))
    })
    .await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(
        !host_trace.lock().unwrap().events[host_baseline..]
            .iter()
            .any(|e| matches!(e, HostEvent::GgufFinished(_, _))),
        "GGUF result must not be delivered while Save 2 holds the core"
    );

    save2_tx.send(()).ok(); // receiver may already be gone
    wait_host(&host_trace, &host_notify, "c.gguf delivered after Save 2", |t| {
        t.events[host_baseline..]
            .iter()
            .any(|e| matches!(e, HostEvent::GgufFinished(p, _) if p == Path::new("c.gguf")))
    })
    .await;

    stop_engine(&tx, handle).await;

    let save2_end_seq = core_trace
        .lock()
        .unwrap()
        .stamped
        .iter()
        .find_map(|(seq, e)| matches!(e, CoreEvent::SaveEnd { tag: 2, .. }).then_some(*seq))
        .expect("SaveEnd for tag 2 must be recorded");
    let tail_ggufs: Vec<(u64, PathBuf)> = host_trace
        .lock()
        .unwrap()
        .stamped
        .iter()
        .skip(host_baseline)
        .filter_map(|(seq, e)| match e {
            HostEvent::GgufFinished(path, _) => Some((*seq, path.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(tail_ggufs.len(), 1);
    assert_eq!(tail_ggufs[0].1, PathBuf::from("c.gguf"));
    assert!(tail_ggufs[0].0 > save2_end_seq, "c.gguf must be delivered after SaveEnd tag 2");
}

/// Quit re-closes jobs after reclaiming the core from a running `SaveBehavior::WaitCancel`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn quit_recloses_jobs_after_running_save_returns() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    core.save_behaviors.push_back(SaveBehavior::WaitCancel);
    let (host, host_trace, _host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    wait_core(&core_trace, &core_notify, "save 1 started", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 1, .. }))
    })
    .await;

    tx.send(Command::Quit).unwrap();
    join_engine_within(handle, Duration::from_secs(1), "quit during WaitCancel Save").await;

    let save_end_seq = core_trace
        .lock()
        .unwrap()
        .stamped
        .iter()
        .find_map(|(seq, e)| matches!(e, CoreEvent::SaveEnd { tag: 1, .. }).then_some(*seq))
        .expect("SaveEnd for tag 1 must be recorded");
    let close_seqs: Vec<u64> = host_trace
        .lock()
        .unwrap()
        .stamped
        .iter()
        .filter_map(|(seq, e)| matches!(e, HostEvent::CloseJobs(true)).then_some(*seq))
        .collect();
    assert!(close_seqs.len() >= 2, "expected at least 2 CloseJobs(true), got {close_seqs:?}");
    assert!(
        *close_seqs.last().unwrap() > save_end_seq,
        "last CloseJobs(true) must come after SaveEnd tag 1"
    );
}

/// A relabeled Save that clears its steps on completion does not replay `ShowSaveSteps` after `SaveEnd`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn relabeled_save_rerenders_final_empty_steps() {
    let _i18n = EnglishGuard::acquire().await;
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (entered_tx, entered_rx) = oneshot::channel();
    let (gate_tx, gate_rx) = oneshot::channel();

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    core.save_behaviors.push_back(SaveBehavior::MidSaveSteps {
        entered: entered_tx,
        gate: gate_rx,
    });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        Arc::clone(&store),
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();

    with_timeout(entered_rx, "mid_save_gate reached").await.unwrap();

    store.update_stamped(|| true, Intent { interface: Some(stamp_now()), ..Intent::default() }, |p| p.interface = Interface::En).unwrap();
    wait_host(&host_trace, &host_notify, "relabeled mid-Save", |t| {
        t.events.contains(&HostEvent::RelabelSaving { english: true })
    })
    .await;

    gate_tx.send(()).ok(); // receiver may already be gone
    wait_core(&core_trace, &core_notify, "relabeled save ended and redrew", |t| {
        let mut saw_end = false;
        t.events.iter().any(|e| {
            if matches!(e, CoreEvent::SaveEnd { tag: 1, .. }) {
                saw_end = true;
                false
            } else {
                saw_end && matches!(e, CoreEvent::ShowRuntime { .. })
            }
        })
    })
    .await;

    stop_engine(&tx, handle).await;

    let save_end_seq = core_trace
        .lock()
        .unwrap()
        .stamped
        .iter()
        .find_map(|(seq, e)| matches!(e, CoreEvent::SaveEnd { tag: 1, .. }).then_some(*seq))
        .expect("SaveEnd for tag 1 must be recorded");
    let replayed_after_save = host_trace
        .lock()
        .unwrap()
        .stamped
        .iter()
        .any(|(seq, e)| *seq > save_end_seq && matches!(e, HostEvent::ShowSaveSteps(_)));
    assert!(
        !replayed_after_save,
        "handle_op_finished must not replay ShowSaveSteps after SaveEnd"
    );
}

/// A newer `Command::Gguf` whose inspection is still running discards any held `pending_gguf` from an earlier pick.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn newer_gguf_pick_discards_held_result_even_if_still_inspecting() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    let (save_tx, save_rx) = oneshot::channel();
    core.save_behaviors.push_back(SaveBehavior::WaitGate { gate: save_rx });

    let (mut host, host_trace, host_notify) = FakeHost::new();
    let (c_tx, c_rx) = oneshot::channel();
    host.gguf_behaviors.push_back(GgufBehavior::Immediate);
    host.gguf_behaviors.push_back(GgufBehavior::WaitGate(c_rx));

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    wait_core(&core_trace, &core_notify, "save 1 started", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 1, .. }))
    })
    .await;

    tx.send(Command::Gguf(PathBuf::from("b.gguf"), 0)).unwrap();
    wait_host(&host_trace, &host_notify, "b.gguf inspection done", |t| {
        t.events.contains(&HostEvent::InspectionDone(PathBuf::from("b.gguf")))
    })
    .await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }

    tx.send(Command::Gguf(PathBuf::from("c.gguf"), 0)).unwrap();
    tx.send(Command::PairDeny).unwrap();
    wait_host(&host_trace, &host_notify, "c.gguf routed while gated", |t| {
        t.events.contains(&HostEvent::PairDeny)
    })
    .await;

    save_tx.send(()).ok(); // receiver may already be gone
    wait_core(&core_trace, &core_notify, "save 1 ended", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveEnd { tag: 1, .. }))
    })
    .await;
    tokio::task::yield_now().await;

    assert!(
        !host_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, HostEvent::GgufFinished(p, _) if p == Path::new("b.gguf"))),
        "held b.gguf must be discarded when c.gguf starts even if c.gguf is still inspecting"
    );

    c_tx.send(()).ok(); // receiver may already be gone
    wait_host(&host_trace, &host_notify, "c.gguf finished after gate", |t| {
        t.events.contains(&HostEvent::GgufFinished(PathBuf::from("c.gguf"), AfterSave::NotSaving))
    })
    .await;

    stop_engine(&tx, handle).await;

    let guard = host_trace.lock().unwrap();
    assert!(!guard.events.iter().any(|e| matches!(e, HostEvent::GgufFinished(p, _) if p == Path::new("b.gguf"))));
    let c_count = guard
        .events
        .iter()
        .filter(|e| matches!(e, HostEvent::GgufFinished(p, _) if p == Path::new("c.gguf")))
        .count();
    assert_eq!(c_count, 1);
}

/// Coalescing `Recover` around a cancelled deferred `Save` does not depend on event order.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn recover_coalescing_does_not_depend_on_event_order() {
    for iter in 0..16 {
        let (_dir, store) = temp_store();
        let mut changes = store.subscribe();
        let applied_interface = changes.borrow_and_update().preferences.interface;

        let (mut core, core_trace, core_notify) = FakeCore::new(true);
        let (load_tx, load_rx) = oneshot::channel();
        core.start_behaviors.push_back(StartBehavior::WaitGate {
            gate: load_rx,
            panic_after_gate: false,
            set_exited: None,
        });
        core.start_behaviors.push_back(StartBehavior::Immediate);
        let (host, host_trace, host_notify) = FakeHost::new();

        let (tx, _shutdown, handle) = spawn_engine(
            core,
            host,
            store,
            PreferencesWatch { changes, applied_interface },
        );

        wait_core(&core_trace, &core_notify, "initial load started", |t| {
            t.events.contains(&CoreEvent::StartRuntimeStart)
        })
        .await;

        let tok_9 = CancellationToken::new();
        tx.send(Command::Recover).unwrap();
        tx.send(Command::Save {
            draft: draft_with_tag(9),
            key: None,
            consent: None,
            cancel: tok_9.clone(),
        })
        .unwrap();
        tx.send(Command::Recover).unwrap();
        tx.send(Command::PairDeny).unwrap();
        wait_host(&host_trace, &host_notify, "recover and save routed", |t| {
            t.events.contains(&HostEvent::PairDeny)
        })
        .await;

        // Release first, then cancel: the load task runs (and finishes) before
        // the scheduler is polled, so the finished op and the cancellation are
        // both ready in the same loop turn and `select!` picks either at random.
        load_tx.send(()).ok(); // receiver may already be gone
        tok_9.cancel();

        wait_host(&host_trace, &host_notify, "tag 9 deferred save cancelled", |t| {
            t.events.contains(&HostEvent::CancelDeferredSave)
        })
        .await;

        let sync_baseline = host_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| matches!(e, HostEvent::SyncPairing))
            .count();
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        wait_host(&host_trace, &host_notify, "idle after coalesced recover", |t| {
            t.events.iter().filter(|e| matches!(e, HostEvent::SyncPairing)).count() >= sync_baseline + 2
        })
        .await;

        stop_engine(&tx, handle).await;

        let trace = core_trace.lock().unwrap();
        assert_eq!(
            trace.events.iter().filter(|e| matches!(e, CoreEvent::StartRuntimeStart)).count(),
            2,
            "iteration {iter}: initial load plus one coalesced Recover"
        );
        assert!(
            !trace.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 9, .. })),
            "iteration {iter}: cancelled deferred Save tag 9 must not start"
        );
    }
}

#[derive(Clone, Debug, PartialEq)]
enum DegradedEvent {
    ShowPreferences(Preferences),
    ApplyInterface { interface: Interface, english: bool },
    RefuseSave,
    RefuseApiCheck,
}

#[derive(Default)]
struct DegradedTrace {
    events: Vec<DegradedEvent>,
    refuse_save_tokens: Vec<CancellationToken>,
}

struct FakeDegradedHost {
    trace: Arc<Mutex<DegradedTrace>>,
    notify: Arc<Notify>,
}

impl FakeDegradedHost {
    fn new() -> (Self, Arc<Mutex<DegradedTrace>>, Arc<Notify>) {
        let trace = Arc::new(Mutex::new(DegradedTrace::default()));
        let notify = Arc::new(Notify::new());
        let host = Self {
            trace: Arc::clone(&trace),
            notify: Arc::clone(&notify),
        };
        (host, trace, notify)
    }

    fn record(&self, event: DegradedEvent) {
        self.trace.lock().unwrap().events.push(event);
        self.notify.notify_waiters();
    }
}

impl schedule::DegradedHost for FakeDegradedHost {
    fn show_preferences(&mut self, snapshot: preferences::Shared) {
        self.record(DegradedEvent::ShowPreferences(snapshot.preferences));
    }

    fn apply_interface(&mut self, snapshot: preferences::Shared) {
        self.record(DegradedEvent::ApplyInterface {
            interface: snapshot.preferences.interface,
            english: (i18n::current() == i18n::Lang::En),
        });
    }

    fn refuse_save(&mut self, cancel: &CancellationToken) {
        {
            let mut trace = self.trace.lock().unwrap();
            trace.refuse_save_tokens.push(cancel.clone());
            trace.events.push(DegradedEvent::RefuseSave);
        }
        self.notify.notify_waiters();
    }

    fn refuse_api_check(&mut self, _cancel: &CancellationToken) {
        self.record(DegradedEvent::RefuseApiCheck);
    }
}

async fn wait_degraded(
    trace: &Arc<Mutex<DegradedTrace>>,
    notify: &Arc<Notify>,
    label: &str,
    pred: impl Fn(&DegradedTrace) -> bool,
) {
    with_timeout(
        async {
            loop {
                let notified = notify.notified();
                if pred(&trace.lock().unwrap()) {
                    return;
                }
                notified.await;
            }
        },
        label,
    )
    .await;
}

/// `run_degraded` updates `i18n` before calling `apply_interface`, and routes theme-only updates to `show_preferences`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn degraded_applies_language_change_and_sets_i18n_first() {
    let _i18n = EnglishGuard::acquire().await;
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;
    assert_eq!(applied_interface, Interface::Vi);

    let (tx, rx) = mpsc::unbounded_channel();
    let (host, trace, notify) = FakeDegradedHost::new();
    let handle = tokio::spawn(schedule::run_degraded(
        rx,
        PreferencesWatch { changes, applied_interface },
        host,
    ));

    store.update_stamped(|| true, Intent { interface: Some(stamp_now()), ..Intent::default() }, |p| p.interface = Interface::En).unwrap();
    wait_degraded(&trace, &notify, "ApplyInterface(En)", |t| {
        t.events.iter().any(|e| matches!(e, DegradedEvent::ApplyInterface { interface: Interface::En, .. }))
    })
    .await;

    {
        let guard = trace.lock().unwrap();
        let apply_events: Vec<_> = guard
            .events
            .iter()
            .filter(|e| matches!(e, DegradedEvent::ApplyInterface { .. }))
            .collect();
        assert_eq!(
            apply_events,
            vec![&DegradedEvent::ApplyInterface {
                interface: Interface::En,
                english: true,
            }]
        );
    }

    store.update(|p| p.theme = Theme::Dark).unwrap();
    wait_degraded(&trace, &notify, "ShowPreferences(Dark)", |t| {
        t.events.iter().any(|e| matches!(e, DegradedEvent::ShowPreferences(p) if p.theme == Theme::Dark))
    })
    .await;

    tx.send(Command::Quit).unwrap();
    with_timeout(handle, "run_degraded quit").await.unwrap();

    let guard = trace.lock().unwrap();
    let apply_count = guard
        .events
        .iter()
        .filter(|e| matches!(e, DegradedEvent::ApplyInterface { .. }))
        .count();
    assert_eq!(apply_count, 1);
}

/// `run_degraded` applies an interface change made after subscribing the watch and before spawning.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn degraded_change_before_loop_starts_is_applied() {
    let _i18n = EnglishGuard::acquire().await;
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;
    assert_eq!(applied_interface, Interface::Vi);

    store.update_stamped(|| true, Intent { interface: Some(stamp_now()), ..Intent::default() }, |p| p.interface = Interface::En).unwrap();

    let (tx, rx) = mpsc::unbounded_channel();
    let (host, trace, notify) = FakeDegradedHost::new();
    let handle = tokio::spawn(schedule::run_degraded(
        rx,
        PreferencesWatch { changes, applied_interface },
        host,
    ));

    wait_degraded(&trace, &notify, "ApplyInterface(En) before loop", |t| {
        t.events.iter().any(|e| matches!(e, DegradedEvent::ApplyInterface { interface: Interface::En, .. }))
    })
    .await;

    tx.send(Command::Quit).unwrap();
    with_timeout(handle, "run_degraded quit").await.unwrap();

    let guard = trace.lock().unwrap();
    let apply_events: Vec<_> = guard
        .events
        .iter()
        .filter(|e| matches!(e, DegradedEvent::ApplyInterface { .. }))
        .collect();
    assert_eq!(
        apply_events,
        vec![&DegradedEvent::ApplyInterface {
            interface: Interface::En,
            english: true,
        }]
    );
}

/// `run_degraded` refuses `Save` and `ApiCheck`, ignores other non-quit commands, and exits on `Quit` or channel close.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn degraded_refuses_save_and_api_check_and_ignores_others() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (tx, rx) = mpsc::unbounded_channel();
    let (host, trace, _notify) = FakeDegradedHost::new();
    let handle = tokio::spawn(schedule::run_degraded(
        rx,
        PreferencesWatch { changes, applied_interface },
        host,
    ));

    let save_cancel = CancellationToken::new();
    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: save_cancel.clone(),
    })
    .unwrap();
    tx.send(Command::ApiCheck {
        draft: ApiDraft::default(),
        key: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    tx.send(Command::Recover).unwrap();
    tx.send(Command::Download).unwrap();
    tx.send(Command::Gguf(PathBuf::from("ignored.gguf"), 0)).unwrap();
    tx.send(Command::PairDeny).unwrap();
    tx.send(Command::PairForget).unwrap();
    tx.send(Command::Quit).unwrap();

    with_timeout(handle, "run_degraded quit").await.unwrap();

    {
        let guard = trace.lock().unwrap();
        assert_eq!(
            guard.events,
            vec![DegradedEvent::RefuseSave, DegradedEvent::RefuseApiCheck]
        );
        assert_eq!(guard.refuse_save_tokens.len(), 1);
        assert!(!guard.refuse_save_tokens[0].is_cancelled());
        save_cancel.cancel();
        assert!(guard.refuse_save_tokens[0].is_cancelled());
    }

    let (_dir2, store2) = temp_store();
    let mut changes2 = store2.subscribe();
    let applied_interface2 = changes2.borrow_and_update().preferences.interface;
    let (tx2, rx2) = mpsc::unbounded_channel();
    let (host2, _trace2, _notify2) = FakeDegradedHost::new();
    let handle2 = tokio::spawn(schedule::run_degraded(
        rx2,
        PreferencesWatch {
            changes: changes2,
            applied_interface: applied_interface2,
        },
        host2,
    ));
    drop(tx2);
    with_timeout(handle2, "run_degraded channel close").await.unwrap();
}

/// Scheduler-held GGUF results carry `AfterSave::Failed` or `AfterSave::Ok`, while unheld inspections use `AfterSave::NotSaving`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn held_gguf_carries_save_outcome_and_unheld_uses_not_saving() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    let (save1_tx, save1_rx) = oneshot::channel();
    let (save2_tx, save2_rx) = oneshot::channel();
    core.save_behaviors.push_back(SaveBehavior::WaitGate { gate: save1_rx });
    core.save_behaviors.push_back(SaveBehavior::WaitGate { gate: save2_rx });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    // 1. Held GGUF result published after a FAILED Save carries AfterSave::Failed.
    let fail_cancel = CancellationToken::new();
    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: fail_cancel.clone(),
    })
    .unwrap();
    wait_core(&core_trace, &core_notify, "save 1 started", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 1, .. }))
    })
    .await;

    tx.send(Command::Gguf(PathBuf::from("held-fail.gguf"), 0)).unwrap();
    wait_host(&host_trace, &host_notify, "held-fail inspection done", |t| {
        t.events.contains(&HostEvent::InspectionDone(PathBuf::from("held-fail.gguf")))
    })
    .await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }

    fail_cancel.cancel();
    save1_tx.send(()).ok();
    wait_host(&host_trace, &host_notify, "held-fail delivered with AfterSave::Failed", |t| {
        t.events.contains(&HostEvent::GgufFinished(PathBuf::from("held-fail.gguf"), AfterSave::Failed))
    })
    .await;

    // 2. Held GGUF result published after a successful Save carries AfterSave::Ok.
    tx.send(Command::Save {
        draft: draft_with_tag(2),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    wait_core(&core_trace, &core_notify, "save 2 started", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 2, .. }))
    })
    .await;

    tx.send(Command::Gguf(PathBuf::from("held-ok.gguf"), 0)).unwrap();
    wait_host(&host_trace, &host_notify, "held-ok inspection done", |t| {
        t.events.contains(&HostEvent::InspectionDone(PathBuf::from("held-ok.gguf")))
    })
    .await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }

    save2_tx.send(()).ok();
    wait_host(&host_trace, &host_notify, "held-ok delivered with AfterSave::Ok", |t| {
        t.events.contains(&HostEvent::GgufFinished(PathBuf::from("held-ok.gguf"), AfterSave::Ok))
    })
    .await;

    // 3. Unheld GGUF inspection with no Save running carries AfterSave::NotSaving.
    tx.send(Command::Gguf(PathBuf::from("idle.gguf"), 0)).unwrap();
    wait_host(&host_trace, &host_notify, "idle delivered with AfterSave::NotSaving", |t| {
        t.events.contains(&HostEvent::GgufFinished(PathBuf::from("idle.gguf"), AfterSave::NotSaving))
    })
    .await;

    stop_engine(&tx, handle).await;
}

/// Every 1 s tick calls `refresh_runtime` while the core is idle and no worker has exited.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn tick_calls_refresh_runtime_when_idle_and_no_worker_exited() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (core, core_trace, core_notify) = FakeCore::new(false);
    let (host, _host_trace, _host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    for n in 1..=3 {
        tokio::time::advance(Duration::from_secs(1)).await;
        wait_core(&core_trace, &core_notify, "refresh_runtime tick", |t| {
            t.events.iter().filter(|e| matches!(e, CoreEvent::RefreshRuntime)).count() >= n
        })
        .await;
    }

    stop_engine(&tx, handle).await;
}

/// A 1 s tick skips `refresh_runtime` when `check_exited` reports a dead worker, and resumes once clear.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn tick_skips_refresh_runtime_when_worker_exited() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(false);
    core.next_exited = Some(WorkerId::Ocr);
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    tokio::time::advance(Duration::from_secs(1)).await;
    wait_host(&host_trace, &host_notify, "OCR alarm on tick", |t| {
        t.events.iter().any(|e| matches!(e, HostEvent::Alarm { recovery: AlarmRecovery::Restart, .. }))
    })
    .await;

    assert!(
        !core_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, CoreEvent::RefreshRuntime)),
        "refresh_runtime must not run on the tick that saw a dead worker"
    );

    tokio::time::advance(Duration::from_secs(1)).await;
    wait_core(&core_trace, &core_notify, "refresh_runtime on next clear tick", |t| {
        t.events.contains(&CoreEvent::RefreshRuntime)
    })
    .await;

    stop_engine(&tx, handle).await;
}

/// `refresh_runtime` is never called while `start_runtime` or `save` owns the core.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn tick_never_calls_refresh_runtime_while_start_or_save_owns_core() {
    let (_dir, store) = temp_store();
    let mut changes = store.subscribe();
    let applied_interface = changes.borrow_and_update().preferences.interface;

    let (mut core, core_trace, core_notify) = FakeCore::new(true);
    let (load_tx, load_rx) = oneshot::channel();
    let (save_tx, save_rx) = oneshot::channel();
    core.start_behaviors.push_back(StartBehavior::WaitGate {
        gate: load_rx,
        panic_after_gate: false,
        set_exited: None,
    });
    core.save_behaviors.push_back(SaveBehavior::WaitGate { gate: save_rx });
    let (host, host_trace, host_notify) = FakeHost::new();

    let (tx, _shutdown, handle) = spawn_engine(
        core,
        host,
        store,
        PreferencesWatch { changes, applied_interface },
    );

    wait_core(&core_trace, &core_notify, "initial start entered", |t| {
        t.events.contains(&CoreEvent::StartRuntimeStart)
    })
    .await;

    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    wait_host(&host_trace, &host_notify, "ticks during start", |t| {
        t.events.iter().filter(|e| matches!(e, HostEvent::SyncPairing)).count() >= 3
    })
    .await;
    assert!(
        !core_trace
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, CoreEvent::RefreshRuntime)),
        "refresh_runtime must not run while start owns the core"
    );

    load_tx.send(()).ok();
    wait_core(&core_trace, &core_notify, "initial start ended", |t| {
        t.events.contains(&CoreEvent::StartRuntimeEnd)
    })
    .await;

    tx.send(Command::Save {
        draft: draft_with_tag(1),
        key: None,
        consent: None,
        cancel: CancellationToken::new(),
    })
    .unwrap();
    wait_core(&core_trace, &core_notify, "save entered", |t| {
        t.events.iter().any(|e| matches!(e, CoreEvent::SaveStart { tag: 1, .. }))
    })
    .await;

    let refresh_before_save_ticks = core_trace
        .lock()
        .unwrap()
        .events
        .iter()
        .filter(|e| matches!(e, CoreEvent::RefreshRuntime))
        .count();
    let sync_before_save = host_trace
        .lock()
        .unwrap()
        .events
        .iter()
        .filter(|e| matches!(e, HostEvent::SyncPairing))
        .count();

    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    wait_host(&host_trace, &host_notify, "ticks during save", |t| {
        t.events.iter().filter(|e| matches!(e, HostEvent::SyncPairing)).count() >= sync_before_save + 3
    })
    .await;

    let refresh_during_save = core_trace
        .lock()
        .unwrap()
        .events
        .iter()
        .filter(|e| matches!(e, CoreEvent::RefreshRuntime))
        .count();
    assert_eq!(
        refresh_during_save, refresh_before_save_ticks,
        "refresh_runtime must not run while Save owns the core"
    );

    save_tx.send(()).ok();
    stop_engine(&tx, handle).await;
}
