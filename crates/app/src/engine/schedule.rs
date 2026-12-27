//! Scheduling loop for the desktop engine: decouples the command, tick and
//! preferences loop from Slint and real worker processes so concurrency and
//! cancellation invariants are enforced by ownership and tested with fakes.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use manga_lens_core::i18n::Msg;
use manga_lens_core::text::{Text, arg, say};
use manga_lens_core::api_config::{ApiDraft, ApiState};
use manga_lens_core::api_key::ApiKey;
use manga_lens_core::download::DownloadError;
use manga_lens_core::i18n;
use manga_lens_core::preferences::{self, Interface, Preferences, Store};
use manga_lens_core::save::{Row, Runtime, RuntimeError, Step, StepState, Target, Verify};
use manga_lens_core::settings::Draft;
use manga_lens_core::workers::WorkerId;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

use super::Command;
use crate::window::{AfterSave, Recovery, SaveRow};

/// Read-only facts from the runtime core that the scheduling loop keeps while
/// a background operation owns the core.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CoreSummary {
    /// Saved API state, used by `ApiCheck` while `Start`/`Recover` runs.
    pub saved_api: Option<ApiState>,
    /// Whether starting the saved configuration loads the workers.
    pub loads_workers: bool,
    /// Whether the app should start the saved configuration on launch.
    pub should_start: bool,
}

/// Inputs of a [`Command::Save`] handed to [`RuntimeCore::save`].
pub struct SaveCommand {
    /// The non-secret form values.
    pub draft: Draft,
    /// The typed credential, present only for `Replace`.
    pub key: Option<ApiKey>,
    /// The exact canonical address approved in this Save flow.
    pub consent: Option<String>,
    /// Cancellation token created when the Save slot was reserved.
    pub cancel: CancellationToken,
}

/// Result of a background default-model download task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadOutcome {
    /// Download and SHA-256 verification succeeded; carries the verified GGUF path.
    Finished(PathBuf),
    /// Download failed or was cancelled; carries the user-facing message.
    Failed(Msg),
}

/// Snapshot of the Save progress list (planned steps plus any rollback row),
/// keyed by typed [`SaveRow`] identity so mid-Save language switches keep every row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveSteps {
    rows: Vec<(SaveRow, Option<StepState>)>,
}

impl SaveSteps {
    /// Initial single row while the draft and GGUF are checked before applying.
    #[must_use]
    pub fn checking() -> Self {
        Self { rows: vec![(SaveRow::Check, Some(StepState::Active))] }
    }

    /// Single failed check row when preparation fails before anything stops.
    #[must_use]
    pub fn check_failed(message: Msg) -> Self {
        Self { rows: vec![(SaveRow::Check, Some(StepState::Failed(message)))] }
    }

    /// Planned steps after preparation succeeds: `Check` is done, planned steps are pending.
    #[must_use]
    pub fn planned(steps: &[Step]) -> Self {
        let rows = std::iter::once((SaveRow::Check, Some(StepState::Done)))
            .chain(steps.iter().copied().map(|step| (SaveRow::Apply(Row::Step(step)), None)))
            .collect();
        Self { rows }
    }

    /// Applies one progress update reported by `save::apply`.
    pub fn update(&mut self, row: Row, state: StepState) {
        let key = SaveRow::Apply(row);
        if let Some(entry) = self.rows.iter_mut().find(|(id, _)| *id == key) {
            entry.1 = Some(state);
        } else {
            // The undo after a failure: the steps that never ran leave the list.
            self.rows.retain(|(_, state)| state.is_some());
            self.rows.push((key, Some(state)));
        }
    }

    /// Empties the step list (after a successful Save or consent prompt).
    pub fn clear(&mut self) {
        self.rows.clear();
    }

    /// Whether no steps are currently tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Typed rows and states for rendering on the UI thread.
    #[must_use]
    pub fn rows(&self) -> &[(SaveRow, Option<StepState>)] {
        &self.rows
    }

    /// Renders each row's label and state in the current interface language.
    #[must_use]
    pub fn rendered(&self) -> Vec<(String, Option<StepState>)> {
        self.rows.iter().map(|(row, state)| (row.label(), state.clone())).collect()
    }
}

/// Updates streamed from a running [`RuntimeCore::save`] to the scheduling loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveStepsUpdate {
    /// Replaces the tracked Save step list.
    Set(SaveSteps),
    /// Clears the tracked Save step list.
    Clear,
}

/// Aborts a token-forwarding watcher task on every exit path, including unwind.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Returns a child of `cancel` that is also cancelled if `shutdown` fires,
/// paired with a guard that aborts the forwarding task when dropped.
fn watch_shutdown(cancel: &CancellationToken, shutdown: &CancellationToken) -> (CancellationToken, AbortOnDrop) {
    let linked = cancel.child_token();
    let trigger = linked.clone();
    let shutdown = shutdown.clone();
    let guard = AbortOnDrop(tokio::spawn(async move {
        tokio::select! {
            () = shutdown.cancelled() => trigger.cancel(),
            () = trigger.cancelled() => {}
        }
    }));
    (linked, guard)
}

/// Wraps a [`Runtime`] so `start`, `verify` and `check_alive` stop promptly when
/// the app shuts down without dropping an in-flight worker launch mid-way, while
/// `stop` still runs.
pub struct UntilShutdown<R> {
    inner: R,
    shutdown: CancellationToken,
    cancelled_start: bool,
}

impl<R> UntilShutdown<R> {
    /// Wraps `inner` with the app's `shutdown` token.
    #[must_use]
    pub const fn new(inner: R, shutdown: CancellationToken) -> Self {
        Self { inner, shutdown, cancelled_start: false }
    }

    /// The shutdown token held by this wrapper.
    #[must_use]
    pub const fn shutdown(&self) -> &CancellationToken {
        &self.shutdown
    }

    /// Unwraps the inner runtime.
    #[must_use]
    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Runtime + Send> Runtime for UntilShutdown<R> {
    async fn stop(&mut self) -> Result<(), RuntimeError> {
        self.inner.stop().await
    }

    async fn start(&mut self, target: &Target, cancel: &CancellationToken) -> Result<(), RuntimeError> {
        if self.shutdown.is_cancelled() {
            self.cancelled_start = true;
            return Err(RuntimeError(Msg::text(&Text::Cancelled)));
        }
        self.cancelled_start = false;
        // Never drop `inner.start` mid-flight: a half-launched worker must be
        // stopped by `launch`'s own cancel path via the linked token.
        let (linked, _guard) = watch_shutdown(cancel, &self.shutdown);
        self.inner.start(target, &linked).await
    }

    async fn verify(&mut self, stage: Verify, target: &Target, cancel: &CancellationToken) -> Result<(), RuntimeError> {
        if self.shutdown.is_cancelled() {
            return Err(RuntimeError(Msg::text(&Text::Cancelled)));
        }
        let (linked, _guard) = watch_shutdown(cancel, &self.shutdown);
        self.inner.verify(stage, target, &linked).await
    }

    async fn check_alive(&mut self) -> Result<(), RuntimeError> {
        if self.shutdown.is_cancelled() {
            return Err(RuntimeError(Msg::text(&Text::Cancelled)));
        }
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Err(RuntimeError(Msg::text(&Text::Cancelled))),
            result = self.inner.check_alive() => result,
        }
    }

    fn was_stale_gguf(&self) -> bool {
        !self.cancelled_start && self.inner.was_stale_gguf()
    }
}

/// Alarm shown if a core-owning task panics or is aborted and the core is lost.
#[must_use]
pub fn lost_message() -> Msg {
    Msg::text(&Text::EngineHitInternalErrorStoppedClose)
}

/// Operations that require exclusive ownership of the worker supervisor and
/// saved runtime target.
pub trait RuntimeCore: Send + 'static {
    /// Read-only summary of saved state for the loop while the core is busy.
    fn summary(&self) -> CoreSummary;

    /// Starts the saved configuration and refreshes key-saved status.
    fn start_runtime(&mut self, cancel: CancellationToken) -> impl Future<Output = ()> + Send;

    /// Runs a Save transaction (prepare, apply, settle and UI finish), returning
    /// whether the Save ended cleanly or failed/cancelled so held GGUF results
    /// preserve any Save error.
    fn save(
        &mut self,
        request: SaveCommand,
        shutdown: CancellationToken,
        steps_tx: UnboundedSender<SaveStepsUpdate>,
    ) -> impl Future<Output = AfterSave> + Send;

    /// Reports a worker that exited on its own, suspending the pipeline if one did.
    fn check_exited(&mut self) -> Option<WorkerId>;

    /// Redraws the captions when a running worker lost its GPU since they were drawn.
    fn refresh_runtime(&mut self);

    /// Recomputes and displays runtime captions in the current interface language.
    fn show_runtime(&self);

    /// Stops all workers cleanly on exit.
    fn stop(&mut self) -> impl Future<Output = ()> + Send;
}

/// Non-core services and window updates driven by the scheduling loop.
pub trait Host: Send + 'static {
    /// Outcome of a background GGUF header inspection.
    type GgufResult: Send + 'static;

    /// Updates the pairing bar when the pairing view changed.
    fn sync_pairing(&mut self);

    /// Refuses the waiting pairing request or reopens pairing after lockout.
    fn pair_deny(&mut self);

    /// Forgets every paired browser and reports any persistence error.
    fn pair_forget(&mut self) -> impl Future<Output = ()> + Send;

    /// Periodic non-core work: API usage, translated-once flag, queue length,
    /// cache sweep. Never awaits: disk writes run in the background, so a
    /// stalled disk cannot stop the loop.
    fn tick_housekeeping(&mut self, ticks: u32);

    /// On Quit, after jobs are cancelled and workers stopped: waits (bounded)
    /// for cancelled jobs and a connection check to settle their token holds
    /// before the runtime is torn down.
    fn drain_on_shutdown(&mut self) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }

    /// Shows preference changes that do not change the interface language.
    fn show_preferences(&mut self, snapshot: preferences::Shared);

    /// Schedules window translation and relabeling for a new interface language.
    fn apply_interface(&mut self, snapshot: preferences::Shared);

    /// Re-renders the tracked Save step list in the window.
    fn show_save_steps(&mut self, steps: &SaveSteps);

    /// Redraws the saving headline and reloading captions after a language switch mid-Save.
    fn relabel_saving(&mut self);

    /// Redraws waiting/reloading captions after a language switch while loading.
    fn relabel_loading(&mut self, loads_workers: bool);

    /// Shows an alarm message and optional recovery action in the status strip.
    fn alarm(&mut self, message: Msg, recovery: Recovery);

    /// Starts a one-shot API connection check without touching workers or saved files.
    fn api_check(
        &mut self,
        draft: ApiDraft,
        key: Option<ApiKey>,
        cancel: CancellationToken,
        saved: Option<ApiState>,
        shutdown: CancellationToken,
    );

    /// Fails an `ApiCheck` that cannot run (for example after the core is lost).
    fn abort_api_check(&mut self, cancel: &CancellationToken, message: Msg);

    /// Spawns GGUF header inspection off the loop.
    /// `pick`: the pick the command or the finished download carried.
    fn inspect_gguf(&mut self, path: PathBuf, pick: u64) -> JoinHandle<Self::GgufResult>;

    /// Applies the outcome of the latest GGUF inspection to the window, with the
    /// Save outcome if this result was held behind a running Save.
    fn finish_gguf(&mut self, result: Self::GgufResult, after_save: AfterSave);

    /// Exposes or clears the active download's cancel token for the Cancel button.
    fn set_download_cancel(&mut self, cancel: Option<CancellationToken>);

    /// Starts a default-model download task; returns `None` if reading the lock file failed.
    fn start_download(&mut self, cancel: CancellationToken) -> Option<JoinHandle<DownloadOutcome>>;

    /// Updates UI after a download finishes; returns the verified path on success.
    fn finish_download(&mut self, outcome: Result<DownloadOutcome, Msg>) -> Option<(PathBuf, u64)>;

    /// Releases the window's Save slot (`save_cancel`, `saving`) without a failure
    /// message when a deferred Save is cancelled before it starts running.
    fn cancel_deferred_save(&mut self, cancel: &CancellationToken);

    /// Releases the Save UI lock (`save_cancel`, `saving`, steps) when a Save is aborted on `Lost`.
    fn abort_save(&mut self, cancel: &CancellationToken, message: Msg);

    /// Closes the job queue, clears pipeline/readiness, and optionally cancels active jobs.
    fn close_jobs(&mut self, cancel_active: bool);
}

/// Watch receiver and initial interface language handed from startup to the engine.
pub struct PreferencesWatch {
    /// Receiver created before applying startup preferences.
    pub changes: watch::Receiver<preferences::Shared>,
    /// Interface language already applied to the window at startup.
    pub applied_interface: Interface,
}

/// Channels and startup state consumed by [`run`].
pub struct Inputs {
    /// Commands sent by the window.
    pub commands: UnboundedReceiver<Command>,
    /// Shared preferences store (kept alive for the lifetime of the loop).
    pub preferences: Arc<Store>,
    /// Startup watch handle and applied interface language.
    pub watch: PreferencesWatch,
    /// Shared shutdown token also observed by the extension HTTP server.
    pub shutdown: CancellationToken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpKind {
    Start,
    Recover,
    Save,
}

struct Running<C> {
    kind: OpKind,
    /// Child of `shutdown` for `Start`/`Recover`; the Save's own token for `Save`.
    cancel: CancellationToken,
    /// Live step-list updates streamed from a running Save.
    steps_rx: Option<UnboundedReceiver<SaveStepsUpdate>>,
    /// True if the interface language changed while this operation owned the core.
    relabeled: bool,
    /// Exclusively owns `C` until the spawned task finishes, returning `C` and
    /// the Save outcome (`AfterSave::NotSaving` for non-Save ops).
    handle: JoinHandle<(Box<C>, AfterSave)>,
}

/// Exclusive ownership state of the runtime core: at most one task can ever
/// hold the worker supervisor, and a `JoinError` transitions permanently to `Lost`.
enum Slot<C> {
    Ready(Box<C>),
    Busy(Running<C>),
    /// Terminal state after a task `JoinError` (panic or abort). Release builds
    /// use `panic = "abort"` and lints forbid panics in product code, so this
    /// recovery path only runs in unwinding builds (debug and tests).
    Lost,
}

struct ApiCheckCommand {
    draft: ApiDraft,
    key: Option<ApiKey>,
    cancel: CancellationToken,
}

enum Deferred {
    Save(Box<SaveCommand>),
    Recover,
    /// Deferred only when `ApiCheck` arrives during an active Save.
    ApiCheck(Box<ApiCheckCommand>),
}

struct ActiveDownload {
    cancel: CancellationToken,
    handle: JoinHandle<DownloadOutcome>,
}

enum Flow {
    Continue,
    Quit,
}

enum SlotEvent<C> {
    Steps(Option<SaveStepsUpdate>),
    Finished(Result<(Box<C>, AfterSave), JoinError>),
}

enum LoopEvent<C, G> {
    Preferences(Option<preferences::Shared>),
    Command(Box<Command>),
    Closed,
    Tick,
    Slot(SlotEvent<C>),
    DeferredSaveCancelled,
    Download(Result<DownloadOutcome, JoinError>),
    Gguf(Result<G, JoinError>),
}

struct Scheduler<C, H: Host> {
    slot: Slot<C>,
    summary: CoreSummary,
    deferred: VecDeque<Deferred>,
    host: H,
    shown_interface: Interface,
    last_save_steps: SaveSteps,
    download: Option<ActiveDownload>,
    gguf_task: Option<JoinHandle<H::GgufResult>>,
    /// Newest finished GGUF inspection held back while a Save owns the core so
    /// it cannot race with `reload_after_save` / `finish_save` on `shared.gguf`.
    pending_gguf: Option<H::GgufResult>,
    shutdown: CancellationToken,
}

/// Callbacks used by [`run_degraded`] when full engine startup fails.
pub trait DegradedHost: Send {
    /// Shows preference changes that do not change the interface language.
    fn show_preferences(&mut self, snapshot: preferences::Shared);

    /// Schedules window bundle selection and relabeling after `i18n` was updated.
    fn apply_interface(&mut self, snapshot: preferences::Shared);

    /// Releases the window's Save slot when Save is attempted while degraded.
    fn refuse_save(&mut self, cancel: &CancellationToken);

    /// Releases the window's `ApiCheck` slot when attempted while degraded.
    fn refuse_api_check(&mut self, cancel: &CancellationToken);

    /// Releases the window's download slot when Download is attempted while degraded.
    fn refuse_download(&mut self) {}
}

/// Runs a minimal preferences-only loop when engine startup fails, keeping the
/// engine as the single `i18n` applier without touching workers, jobs, or the
/// extension server, and exits on [`Command::Quit`] or channel close.
pub async fn run_degraded<H: DegradedHost>(
    mut commands: UnboundedReceiver<Command>,
    watch: PreferencesWatch,
    mut host: H,
) {
    let mut pref_changes = Some(watch.changes);
    let mut shown = watch.applied_interface;
    loop {
        tokio::select! {
            update = next_preferences(&mut pref_changes) => match update {
                Some(prefs) if sync_interface(prefs.preferences, &mut shown) => host.apply_interface(prefs),
                Some(prefs) => host.show_preferences(prefs),
                None => pref_changes = None,
            },
            command = commands.recv() => match command {
                None | Some(Command::Quit) => break,
                Some(Command::Save { cancel, .. }) => host.refuse_save(&cancel),
                Some(Command::ApiCheck { cancel, .. }) => host.refuse_api_check(&cancel),
                Some(Command::Download) => host.refuse_download(),
                Some(Command::Recover | Command::Gguf(..) | Command::PairDeny | Command::PairForget) => {}
            },
        }
    }
}

/// Advances `shown` and updates `i18n` synchronously when `preferences.interface`
/// changed; returns `true` when the interface language changed.
fn sync_interface(preferences: Preferences, shown: &mut Interface) -> bool {
    if preferences.interface == *shown {
        return false;
    }
    *shown = preferences.interface;
    // Update process-wide i18n synchronously before computing any window text.
    i18n::set(i18n::Lang::from(preferences.interface));
    true
}

/// Runs the non-blocking engine scheduling loop until [`Command::Quit`] or channel close.
pub async fn run<C: RuntimeCore, H: Host>(core: C, host: H, inputs: Inputs) {
    let Inputs { commands, preferences, watch, shutdown } = inputs;
    let keep_store = preferences;
    let summary = core.summary();
    let mut scheduler = Scheduler {
        slot: Slot::Ready(Box::new(core)),
        summary,
        deferred: VecDeque::new(),
        host,
        shown_interface: watch.applied_interface,
        last_save_steps: SaveSteps::default(),
        download: None,
        gguf_task: None,
        pending_gguf: None,
        shutdown,
    };
    if scheduler.summary.should_start {
        scheduler.start_op(OpKind::Start);
    }
    scheduler.run_loop(commands, watch.changes).await;
    scheduler.shutdown().await;
    drop(keep_store);
}

fn take_ready<C>(slot: &mut Slot<C>) -> Option<Box<C>> {
    if !matches!(slot, Slot::Ready(_)) {
        return None;
    }
    match std::mem::replace(slot, Slot::Lost) {
        Slot::Ready(core) => Some(core),
        Slot::Busy(_) | Slot::Lost => None,
    }
}

fn apply_steps_update(target: &mut SaveSteps, update: SaveStepsUpdate) {
    match update {
        SaveStepsUpdate::Set(steps) => *target = steps,
        SaveStepsUpdate::Clear => target.clear(),
    }
}

fn drain_steps(steps_rx: Option<&mut UnboundedReceiver<SaveStepsUpdate>>, target: &mut SaveSteps) {
    if let Some(rx) = steps_rx {
        while let Ok(update) = rx.try_recv() {
            apply_steps_update(target, update);
        }
    }
}

/// The next preferences snapshot, with its revision: the window never draws
/// one older than what it already shows.
async fn next_preferences(changes: &mut Option<watch::Receiver<preferences::Shared>>) -> Option<preferences::Shared> {
    let Some(rx) = changes.as_mut() else {
        return std::future::pending().await;
    };
    rx.changed().await.ok().map(|()| *rx.borrow_and_update())
}

async fn next_slot_event<C>(slot: &mut Slot<C>) -> SlotEvent<C> {
    let Slot::Busy(running) = slot else {
        return std::future::pending().await;
    };
    let Running { steps_rx, handle, .. } = running;
    tokio::select! {
        steps = async {
            match steps_rx {
                Some(rx) => rx.recv().await,
                None => std::future::pending().await,
            }
        } => SlotEvent::Steps(steps),
        finished = handle => SlotEvent::Finished(finished),
    }
}

async fn next_deferred_save_cancel(deferred: &VecDeque<Deferred>) {
    let mut waits: Vec<_> = deferred
        .iter()
        .filter_map(|item| match item {
            Deferred::Save(request) => Some(Box::pin(request.cancel.cancelled())),
            Deferred::Recover | Deferred::ApiCheck(_) => None,
        })
        .collect();
    if waits.is_empty() {
        return std::future::pending().await;
    }
    std::future::poll_fn(|cx| {
        for wait in &mut waits {
            if wait.as_mut().poll(cx).is_ready() {
                return std::task::Poll::Ready(());
            }
        }
        std::task::Poll::Pending
    })
    .await;
}

async fn next_download(download: &mut Option<ActiveDownload>) -> Result<DownloadOutcome, JoinError> {
    let Some(active) = download.as_mut() else {
        return std::future::pending().await;
    };
    (&mut active.handle).await
}

async fn next_gguf<T>(task: &mut Option<JoinHandle<T>>) -> Result<T, JoinError> {
    let Some(handle) = task.as_mut() else {
        return std::future::pending().await;
    };
    handle.await
}

impl<C: RuntimeCore, H: Host> Scheduler<C, H> {
    async fn run_loop(&mut self, mut commands: UnboundedReceiver<Command>, changes: watch::Receiver<preferences::Shared>) {
        let mut pref_changes = Some(changes);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ticks: u32 = 0;
        loop {
            let event = tokio::select! {
                update = next_preferences(&mut pref_changes) => LoopEvent::Preferences(update),
                command = commands.recv() => match command {
                    Some(command) => LoopEvent::Command(Box::new(command)),
                    None => LoopEvent::Closed,
                },
                _ = tick.tick() => LoopEvent::Tick,
                slot_event = next_slot_event(&mut self.slot) => LoopEvent::Slot(slot_event),
                () = next_deferred_save_cancel(&self.deferred) => LoopEvent::DeferredSaveCancelled,
                joined = next_download(&mut self.download) => LoopEvent::Download(joined),
                inspected = next_gguf(&mut self.gguf_task) => LoopEvent::Gguf(inspected),
            };
            match event {
                LoopEvent::Preferences(Some(prefs)) => self.handle_preferences(prefs),
                LoopEvent::Preferences(None) => pref_changes = None,
                LoopEvent::Closed => break,
                LoopEvent::Command(command) => {
                    if matches!(self.handle_command(*command).await, Flow::Quit) {
                        break;
                    }
                }
                LoopEvent::Tick => {
                    ticks = ticks.wrapping_add(1);
                    self.handle_tick(ticks);
                }
                LoopEvent::Slot(slot_event) => self.handle_slot_event(slot_event),
                LoopEvent::DeferredSaveCancelled => self.prune_cancelled_deferred_saves(),
                LoopEvent::Download(joined) => self.handle_download_finished(joined),
                LoopEvent::Gguf(inspected) => self.handle_gguf_finished(inspected),
            }
        }
    }

    fn start_op(&mut self, kind: OpKind) {
        let Some(mut core) = take_ready(&mut self.slot) else {
            return;
        };
        let cancel = self.shutdown.child_token();
        let op_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            core.start_runtime(op_cancel).await;
            (core, AfterSave::NotSaving)
        });
        self.slot = Slot::Busy(Running { kind, cancel, steps_rx: None, relabeled: false, handle });
    }

    fn start_save(&mut self, request: SaveCommand) {
        let Some(mut core) = take_ready(&mut self.slot) else {
            return;
        };
        let cancel = request.cancel.clone();
        let shutdown = self.shutdown.clone();
        let (steps_tx, steps_rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            let after = core.save(request, shutdown, steps_tx).await;
            (core, after)
        });
        self.slot = Slot::Busy(Running { kind: OpKind::Save, cancel, steps_rx: Some(steps_rx), relabeled: false, handle });
    }

    fn pump_deferred(&mut self) {
        // Prune cancelled Saves and coalesce newly adjacent Recovers before
        // popping anything, so coalescing does not depend on `select!` order.
        self.prune_cancelled_deferred_saves();
        while matches!(self.slot, Slot::Ready(_)) {
            let Some(next) = self.deferred.pop_front() else {
                break;
            };
            match next {
                Deferred::Save(request) if request.cancel.is_cancelled() => {
                    self.host.cancel_deferred_save(&request.cancel);
                }
                Deferred::Save(request) => self.start_save(*request),
                Deferred::Recover => self.start_op(OpKind::Recover),
                Deferred::ApiCheck(request) => {
                    let ApiCheckCommand { draft, key, cancel } = *request;
                    if !cancel.is_cancelled() {
                        self.host.api_check(draft, key, cancel, self.summary.saved_api.clone(), self.shutdown.clone());
                    }
                }
            }
        }
    }

    fn prune_cancelled_deferred_saves(&mut self) {
        let mut cancelled = Vec::new();
        let mut kept = VecDeque::with_capacity(self.deferred.len());
        while let Some(item) = self.deferred.pop_front() {
            match item {
                Deferred::Save(request) if request.cancel.is_cancelled() => cancelled.push(request.cancel),
                Deferred::Recover if matches!(kept.back(), Some(Deferred::Recover)) => {}
                other => kept.push_back(other),
            }
        }
        self.deferred = kept;
        for cancel in cancelled {
            self.host.cancel_deferred_save(&cancel);
        }
    }

    fn handle_preferences(&mut self, preferences: preferences::Shared) {
        if !sync_interface(preferences.preferences, &mut self.shown_interface) {
            self.host.show_preferences(preferences);
            return;
        }
        match &mut self.slot {
            Slot::Ready(core) => {
                self.host.apply_interface(preferences);
                core.show_runtime();
            }
            Slot::Busy(running) => {
                running.relabeled = true;
                self.host.apply_interface(preferences);
                match running.kind {
                    OpKind::Save => self.host.relabel_saving(),
                    OpKind::Start | OpKind::Recover => {
                        self.host.relabel_loading(self.summary.loads_workers);
                    }
                }
            }
            Slot::Lost => {
                self.host.apply_interface(preferences);
                self.host.alarm(lost_message(), Recovery::None);
            }
        }
    }

    async fn handle_command(&mut self, command: Command) -> Flow {
        match command {
            Command::Quit => return Flow::Quit,
            Command::Save { draft, key, consent, cancel } => self.route_save(SaveCommand { draft, key, consent, cancel }),
            Command::Recover => self.route_recover(),
            Command::ApiCheck { draft, key, cancel } => self.route_api_check(draft, key, cancel),
            Command::Gguf(path, pick) => self.start_gguf(path, pick),
            Command::Download => self.start_download(),
            Command::PairDeny => self.host.pair_deny(),
            Command::PairForget => self.host.pair_forget().await,
        }
        Flow::Continue
    }

    fn route_save(&mut self, request: SaveCommand) {
        match &self.slot {
            Slot::Ready(_) => self.start_save(request),
            Slot::Busy(_) if request.cancel.is_cancelled() => {
                self.host.cancel_deferred_save(&request.cancel);
            }
            Slot::Busy(_) => self.deferred.push_back(Deferred::Save(Box::new(request))),
            Slot::Lost => {
                self.last_save_steps.clear();
                let message = lost_message();
                self.host.abort_save(&request.cancel, message.clone());
                self.host.alarm(message, Recovery::None);
            }
        }
    }

    fn route_recover(&mut self) {
        match &self.slot {
            Slot::Ready(_) => self.start_op(OpKind::Recover),
            Slot::Busy(_) => {
                if !matches!(self.deferred.back(), Some(Deferred::Recover)) {
                    self.deferred.push_back(Deferred::Recover);
                }
            }
            Slot::Lost => self.host.alarm(lost_message(), Recovery::None),
        }
    }

    fn route_api_check(&mut self, draft: ApiDraft, key: Option<ApiKey>, cancel: CancellationToken) {
        match &self.slot {
            Slot::Ready(_) | Slot::Busy(Running { kind: OpKind::Start | OpKind::Recover, .. }) => {
                self.host.api_check(draft, key, cancel, self.summary.saved_api.clone(), self.shutdown.clone());
            }
            Slot::Busy(Running { kind: OpKind::Save, .. }) => {
                self.deferred.push_back(Deferred::ApiCheck(Box::new(ApiCheckCommand { draft, key, cancel })));
            }
            Slot::Lost => self.host.abort_api_check(&cancel, lost_message()),
        }
    }

    fn start_gguf(&mut self, path: PathBuf, pick: u64) {
        // Newest wins: discard any older in-flight inspection or held result.
        if let Some(previous) = self.gguf_task.take() {
            previous.abort();
        }
        self.pending_gguf = None;
        self.gguf_task = Some(self.host.inspect_gguf(path, pick));
    }

    fn start_download(&mut self) {
        // Single-flight: refuse duplicate clicks with zero side effects.
        if self.download.is_some() {
            return;
        }
        let cancel = self.shutdown.child_token();
        self.host.set_download_cancel(Some(cancel.clone()));
        if let Some(handle) = self.host.start_download(cancel.clone()) {
            self.download = Some(ActiveDownload { cancel, handle });
        } else {
            self.host.set_download_cancel(None);
        }
    }

    fn handle_tick(&mut self, ticks: u32) {
        self.host.sync_pairing();
        self.host.tick_housekeeping(ticks);
        let Slot::Ready(core) = &mut self.slot else {
            return;
        };
        if let Some(dead) = core.check_exited() {
            // Short: it shares the status strip with the stage chips and the button.
            let message = Msg::capture(|| say(&Text::StoppedUnexpectedlyClickRestart { name: arg(&dead.name()) }));
            self.host.alarm(message, Recovery::Restart);
        } else {
            core.refresh_runtime();
        }
    }

    fn handle_slot_event(&mut self, event: SlotEvent<C>) {
        match event {
            SlotEvent::Steps(Some(update)) => apply_steps_update(&mut self.last_save_steps, update),
            SlotEvent::Steps(None) => {
                if let Slot::Busy(running) = &mut self.slot {
                    running.steps_rx = None;
                }
            }
            SlotEvent::Finished(result) => self.handle_op_finished(result),
        }
    }

    fn handle_op_finished(&mut self, result: Result<(Box<C>, AfterSave), JoinError>) {
        let Slot::Busy(mut running) = std::mem::replace(&mut self.slot, Slot::Lost) else {
            return;
        };
        drain_steps(running.steps_rx.as_mut(), &mut self.last_save_steps);
        match result {
            Ok((mut core, after_save)) => {
                self.summary = core.summary();
                if let Some(dead) = core.check_exited() {
                    let message = Msg::capture(|| say(&Text::StoppedUnexpectedlyClickRestart { name: arg(&dead.name()) }));
                    self.host.alarm(message, Recovery::Restart);
                }
                // The window keeps the rows it shows and redraws them on a
                // relabel; replaying them here could repaint a finished Save's
                // rows after the user discarded them.
                if running.relabeled {
                    core.show_runtime();
                }
                self.slot = Slot::Ready(core);
                if let Some(pending) = self.pending_gguf.take() {
                    self.host.finish_gguf(pending, after_save);
                }
                self.pump_deferred();
            }
            Err(error) => {
                tracing::error!(%error, op = ?running.kind, "runtime operation task failed");
                self.enter_lost(running.kind, &running.cancel);
            }
        }
    }

    fn enter_lost(&mut self, failed_kind: OpKind, failed_cancel: &CancellationToken) {
        self.slot = Slot::Lost;
        self.pending_gguf = None;
        self.last_save_steps.clear();
        self.host.close_jobs(true);
        let message = lost_message();
        if failed_kind == OpKind::Save {
            self.host.abort_save(failed_cancel, message.clone());
        }
        while let Some(item) = self.deferred.pop_front() {
            match item {
                Deferred::Save(request) => self.host.abort_save(&request.cancel, message.clone()),
                Deferred::ApiCheck(request) => self.host.abort_api_check(&request.cancel, message.clone()),
                Deferred::Recover => {}
            }
        }
        self.host.alarm(message, Recovery::None);
    }

    fn handle_download_finished(&mut self, joined: Result<DownloadOutcome, JoinError>) {
        // A Cancel that came before this turn wins even if the file was already
        // renamed into place: the cancelled model is never selected.
        // Retire the token from the window first, then read it: a Cancel either
        // landed before (seen here) or can no longer reach this download.
        let active = self.download.take();
        self.host.set_download_cancel(None);
        let cancelled = active.is_some_and(|active| active.cancel.is_cancelled());
        let outcome = match joined {
            Ok(DownloadOutcome::Finished(_)) if cancelled => Ok(DownloadOutcome::Failed(Msg::capture(|| DownloadError::Cancelled.to_string()))),
            joined => joined.map_err(|error| Msg::capture(|| error.to_string())),
        };
        if let Some((path, pick)) = self.host.finish_download(outcome) {
            self.start_gguf(path, pick);
        }
    }

    fn handle_gguf_finished(&mut self, inspected: Result<H::GgufResult, JoinError>) {
        self.gguf_task = None;
        match inspected {
            Ok(result) if matches!(self.slot, Slot::Busy(Running { kind: OpKind::Save, .. })) => {
                // Hold the result until the running Save returns so it cannot race
                // with `reload_after_save` / `finish_save` on `shared.gguf`.
                self.pending_gguf = Some(result);
            }
            Ok(result) => self.host.finish_gguf(result, AfterSave::NotSaving),
            Err(error) => tracing::warn!(%error, "GGUF check did not finish"),
        }
    }

    async fn shutdown(mut self) {
        // No browser is served, and no check or download continues, while workers end.
        self.shutdown.cancel();
        self.host.close_jobs(true);
        self.pending_gguf = None;
        while let Some(item) = self.deferred.pop_front() {
            if let Deferred::Save(request) = item {
                request.cancel.cancel();
            }
        }
        if let Some(handle) = self.gguf_task.take() {
            handle.abort();
        }
        match std::mem::replace(&mut self.slot, Slot::Lost) {
            Slot::Ready(mut core) => core.stop().await,
            Slot::Busy(running) => {
                // Cancels Start/Recover (also child of shutdown) AND a running Save's token.
                running.cancel.cancel();
                match running.handle.await {
                    Ok((mut core, _)) => {
                        // Re-close jobs after reclaiming the core in case a finishing
                        // Save passed its last shutdown check and reopened the queue.
                        self.host.close_jobs(true);
                        core.stop().await;
                    }
                    Err(error) => {
                        self.host.close_jobs(true);
                        tracing::warn!(%error, "in-flight runtime operation did not finish cleanly on exit; job objects end workers");
                    }
                }
            }
            Slot::Lost => {}
        }
        // Settle cancelled jobs' token holds before anything that can wait on the disk.
        self.host.drain_on_shutdown().await;
        if let Some(active) = self.download.take() {
            active.cancel.cancel();
            if let Err(error) = active.handle.await {
                tracing::warn!(%error, "download task did not finish cleanly on exit");
            }
            self.host.set_download_cancel(None);
        }
    }
}
