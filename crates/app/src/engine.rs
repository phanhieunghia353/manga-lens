//! The engine side of the app: one task on a background tokio runtime owns the
//! workers, the job queue, the extension API and the Save transaction. The
//! window sends [`Command`]s; the engine updates the window through
//! `slint::invoke_from_event_loop`, never by polling.

pub mod schedule;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use manga_lens_core::i18n::Msg;
use manga_lens_core::text::{Text, arg, say};
use manga_lens_core::api_budget::{Budget, Day, Usage};
use manga_lens_core::api_client::{ApiClient, ApiError};
use manga_lens_core::api_config::{self, ApiConfigError, ApiDraft, ApiState};
use manga_lens_core::api_key::{self, ApiKey, KeyStatus};
use manga_lens_core::api_mode::{self, ApiOff};
use manga_lens_core::cache::DiskCache;
use manga_lens_core::download;
use manga_lens_core::fsx;
use manga_lens_core::gguf::{self, Gguf};
use manga_lens_core::identity;
use manga_lens_core::jobs::{Generation, Jobs, Pipeline};
use manga_lens_core::pairing::{Pairing, View as PairingView};
use manga_lens_core::paths::Layout;
use manga_lens_core::pipeline::{Active, ActiveTranslator, ApiActive, ImagePipeline, Ports};
use manga_lens_core::preferences::{self, Store};
use manga_lens_core::save::{self, ConsentAsk, Plan, PrepareError, Prepared, Recovery, Request, Row, Runtime, RuntimeError, SaveError, StepState, Target, Verify};
use manga_lens_core::server;
use manga_lens_core::settings::{Draft, Issue, Settings};
use manga_lens_core::workers::{Bundled, Supervisor, WorkerError, WorkerId};
use manga_lens_ui::AppWindow;
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use schedule::{
    CoreSummary, DegradedHost, DownloadOutcome, Host, Inputs, PreferencesWatch, RuntimeCore,
    SaveCommand, SaveSteps, SaveStepsUpdate, UntilShutdown, lost_message,
};

use crate::view;
use crate::window::{self, AfterSave, Caption, Captions, DownloadLine, DownloadRequest, HeldGguf, SharedState, shared};

/// Requests sent by the desktop window to the engine.
pub enum Command {
    /// Save the form, with a moved key, consent for one destination if supplied,
    /// and the cancel token created when the window reserved the Save slot.
    Save {
        /// The non-secret form values.
        draft: Draft,
        /// The typed credential, present only for `Replace`.
        key: Option<ApiKey>,
        /// The exact canonical address approved in this Save flow.
        consent: Option<String>,
        /// Cancellation token shared with `Shared::save_cancel`.
        cancel: CancellationToken,
    },
    /// Test the API form as typed without saving or stopping workers.
    ApiCheck {
        /// The non-secret API fields from the form.
        draft: ApiDraft,
        /// The typed credential, present only for `Replace`.
        key: Option<ApiKey>,
        /// Cancelled by edits, Save, or closing the app.
        cancel: CancellationToken,
    },
    /// Start the saved configuration again (after a failure).
    Recover,
    /// A GGUF picked in the dialog or just downloaded.
    /// A picked GGUF and the pick it belongs to ([`window::set_latest_pick`]).
    Gguf(PathBuf, u64),
    Download,
    /// Browser pairing: refuse the waiting request (or reopen pairing), or forget all.
    PairDeny,
    PairForget,
    Quit,
}

/// A handle that runs code on the UI thread, if the window still exists.
#[derive(Clone)]
pub struct Ui(slint::Weak<AppWindow>);

impl Ui {
    #[must_use]
    pub fn new(app: &AppWindow) -> Self {
        Self(slint::ComponentHandle::as_weak(app))
    }

    pub fn update(&self, change: impl FnOnce(&AppWindow) + Send + 'static) {
        let weak = self.0.clone();
        // Fails only once the event loop has ended, when there is nothing to show.
        if slint::invoke_from_event_loop(move || {
            if let Some(app) = weak.upgrade() {
                change(&app);
            }
        })
        .is_err()
        {
            tracing::debug!("window closed; update dropped");
        }
    }
}

/// Bound for lingering `spawn_blocking` tasks (such as a GGUF header read on a
/// stalled network drive) after workers have already stopped on exit.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// What the window hands the engine: its commands, and the token it cancels
/// the moment it accepts a close (before `Command::Quit` is sent).
pub struct FromWindow {
    pub commands: UnboundedReceiver<Command>,
    pub closing: CancellationToken,
}

/// Runs the engine on its own runtime until [`Command::Quit`].
pub fn run(layout: Layout, version: &'static str, window: FromWindow, ui: Ui, state: SharedState, preferences: Arc<Store>, watch: PreferencesWatch) {
    let FromWindow { commands, closing } = window;
    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().thread_name("manga-lens-engine").build() {
        Ok(runtime) => runtime,
        Err(error) => {
            // Close the receiver before posting cleanup so no later click can
            // enqueue a command after the UI closure runs.
            drop(commands);
            let message = Msg::text(&Text::CouldNotStartEngine { error: arg(&error) });
            ui.update(move |_app| {
                crate::os::alert(message.get());
                if let Err(quit) = slint::quit_event_loop() {
                    tracing::warn!(%quit, "event loop already ended after engine runtime failure");
                }
            });
            return;
        }
    };
    runtime.block_on(async move {
        match start(layout.clone(), version, ui.clone(), Arc::clone(&state), Arc::clone(&preferences), closing).await {
            Ok((core, host, shutdown)) => {
                let inputs = Inputs { commands, preferences, watch, shutdown };
                schedule::run(core, host, inputs).await;
            }
            Err(message) => {
                let alarm_state = Arc::clone(&state);
                ui.update(move |app| {
                    // Save must still answer (the degraded loop refuses it with
                    // a reason) rather than wait for a form that never loads.
                    shared(&alarm_state).form_loaded = true;
                    window::alarm(app, message, window::Recovery::None);
                });
                let degraded = DegradedUi { layout, ui, state };
                schedule::run_degraded(commands, watch, degraded).await;
                drop(preferences);
            }
        }
    });
    // Workers are already stopped (with job objects as the safety net); bound
    // runtime teardown so a wedged blocking task cannot outwait main's QUIT_TIMEOUT.
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
}

struct Core {
    layout: Layout,
    ui: Ui,
    state: SharedState,
    supervisor: Supervisor<Bundled>,
    pipeline: Arc<ImagePipeline>,
    jobs: Jobs<Arc<ImagePipeline>>,
    generation: Generation,
    bundle: String,
    target: Option<Target>,
    api_problem: Option<Msg>,
    budget: Arc<Budget>,
    api_client: Result<Arc<ApiClient>, Arc<ApiOff>>,
    pairing: Arc<Pairing>,
    /// [`LostGpu::bits`] when the captions were last redrawn for a lost GPU.
    shown_lost_gpu: u8,
}

struct HostImpl {
    layout: Layout,
    ui: Ui,
    state: SharedState,
    budget: Arc<Budget>,
    api_client: Result<Arc<ApiClient>, Arc<ApiOff>>,
    api_check_task: Option<JoinHandle<()>>,
    shown_usage: Usage,
    pairing: Arc<Pairing>,
    preferences: Arc<Store>,
    /// What the window shows of the pairing, to update it only on change.
    shown_pairing: PairingView,
    jobs: Jobs<Arc<ImagePipeline>>,
    pipeline: Arc<ImagePipeline>,
    ready: Arc<AtomicBool>,
    cache_sweep_task: Option<JoinHandle<()>>,
    /// Records "translated once" off the loop, one write at a time.
    translated_once_task: Option<JoinHandle<()>>,
    /// The "translated once" flag is saved or being saved: the tick never
    /// reads the preferences store for it.
    translated_once_recorded: Arc<AtomicBool>,
}

/// How long Quit waits for cancelled jobs and a connection check to settle
/// their token reservations before the runtime is torn down.
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(3);

struct DegradedUi {
    layout: Layout,
    ui: Ui,
    state: SharedState,
}

impl DegradedHost for DegradedUi {
    fn show_preferences(&mut self, snapshot: preferences::Shared) {
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| window::show_preferences(app, &state, snapshot));
    }

    fn apply_interface(&mut self, preferences: preferences::Shared) {
        relabel_window(&self.ui, &self.layout, &self.state, preferences, None);
    }

    fn refuse_save(&mut self, cancel: &CancellationToken) {
        let message = Msg::text(&Text::EngineHasStoppedReopenAppSave);
        abort_save_ui(&self.ui, &self.state, cancel, message);
    }

    fn refuse_api_check(&mut self, cancel: &CancellationToken) {
        let message = Msg::text(&Text::EngineHasStoppedReopenAppTry);
        abort_api_check_ui(&self.ui, &self.state, cancel, message);
    }

    fn refuse_download(&mut self) {
        let message = Msg::text(&Text::EngineHasStoppedReopenAppDownload);
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| {
            window::show_non_save_failure(app, &state, message);
            window::clear_download_ui(app, &state);
        });
    }
}

fn relabel_window(
    ui: &Ui,
    layout: &Layout,
    state: &SharedState,
    preferences: preferences::Shared,
    api_status: Option<(Option<Arc<ApiOff>>, Usage)>,
) {
    let (layout, state) = (layout.clone(), Arc::clone(state));
    ui.update(move |app| {
        // The engine already updated the global i18n flag synchronously before
        // posting this closure; only switch the Slint bundle here so a stale
        // closure cannot flip i18n back after a newer language change.
        window::select_bundle(preferences.preferences.interface);
        if let Some((client_error, usage)) = api_status {
            app.set_api_unavailable(api_unavailable(client_error.as_deref()).get().into());
            window::show_api_usage(app, usage);
        }
        window::relabel(app, &layout, &state, preferences);
    });
}

fn abort_api_check_ui(ui: &Ui, state: &SharedState, cancel: &CancellationToken, message: Msg) {
    if cancel.is_cancelled() {
        return;
    }
    let cancel = cancel.clone();
    let state = Arc::clone(state);
    ui.update(move |app| {
        if cancel.is_cancelled() {
            return;
        }
        shared(&state).api_check = None;
        window::show_api_check(app, 3, message);
    });
}

fn abort_save_ui(ui: &Ui, state: &SharedState, cancel: &CancellationToken, message: Msg) {
    cancel.cancel();
    let state = Arc::clone(state);
    ui.update(move |app| {
        let has_saved = {
            let mut guard = shared(&state);
            guard.save_cancel = None;
            guard.consent_url = None;
            guard.saved.is_some()
        };
        app.set_saving(false);
        window::settle_headline(app, has_saved);
        window::show_save_failure(app, &state, message);
        window::show_steps(app, &state, &[]);
        window::refresh(app, &state);
        window::release_form(app, &state);
    });
}

/// Why API mode cannot connect, in every language (empty when it can).
fn api_unavailable(client_error: Option<&ApiOff>) -> Msg {
    client_error.map_or_else(Msg::empty, |error| Msg::capture(|| error.to_string()))
}

fn send_steps(tx: &UnboundedSender<SaveStepsUpdate>, update: SaveStepsUpdate) {
    if tx.send(update).is_err() {
        tracing::debug!("engine loop stopped; save steps update dropped");
    }
}

async fn api_key_status(layout: &Layout, target: Option<&Target>) -> KeyStatus {
    let (runtime, url) = (layout.runtime(), saved_url(target));
    match tokio::task::spawn_blocking(move || api_key::status(&runtime, url.as_deref())).await {
        Ok(status) => status,
        Err(error) => {
            tracing::warn!(%error, "API key file status could not be read");
            KeyStatus::Unreadable(Msg::text(&Text::CouldNotFinishCheckingSavedKey))
        }
    }
}

/// Puts the key file's state in the window: a key that could not be read is
/// shown as such (with Replace and Remove), never as "no key".
fn show_key_status(app: &AppWindow, status: &KeyStatus) {
    app.set_api_key_saved(*status == KeyStatus::Present);
    // A file that cannot be used here (another Windows account, damaged) is shown
    // like an unreadable one: Replace and Remove are offered, never "no key".
    let unreadable = match status {
        KeyStatus::Unreadable(reason) => reason.clone(),
        KeyStatus::Unusable => Msg::text(&Text::SavedKeyFileCannotUsedComputer),
        KeyStatus::Absent | KeyStatus::Present => Msg::empty(),
    };
    window::show_key_unreadable(app, unreadable);
}

/// The saved API address, the only one whose key the window may offer to keep.
fn saved_url(target: Option<&Target>) -> Option<String> {
    target.and_then(|target| target.api.as_ref()).map(|api| api.connection.url.clone())
}

struct Runnable {
    target: Target,
    api: Option<ApiActive>,
    off: Option<Msg>,
}

struct SaveRuntime<'a> {
    supervisor: &'a mut Supervisor<Bundled>,
    layout: &'a Layout,
    client: Option<Arc<ApiClient>>,
    budget: Arc<Budget>,
    stale_gguf: bool,
}

async fn resolve_api(runtime: PathBuf, state: &ApiState, client: &Arc<ApiClient>, budget: &Arc<Budget>) -> Result<ApiActive, RuntimeError> {
    let (state, client, budget) = (state.clone(), Arc::clone(client), Arc::clone(budget));
    tokio::task::spawn_blocking(move || api_mode::resolve(&runtime, &state, &client, &budget))
        .await
        .map_err(|_| RuntimeError(Msg::text(&Text::CouldNotFinishCheckingApiSettings)))?
        .map_err(|error| RuntimeError(Msg::capture(|| error.to_string())))
}

impl Runtime for SaveRuntime<'_> {
    async fn stop(&mut self) -> Result<(), RuntimeError> {
        self.stale_gguf = false;
        self.supervisor.stop().await
    }

    async fn start(&mut self, target: &Target, cancel: &CancellationToken) -> Result<(), RuntimeError> {
        self.stale_gguf = false;
        self.supervisor.start_checked(target, cancel).await.map_err(|error| {
            if matches!(error, WorkerError::StaleGguf) {
                self.stale_gguf = true;
            }
            RuntimeError(Msg::capture(|| error.to_string()))
        })
    }

    async fn verify(&mut self, stage: Verify, target: &Target, cancel: &CancellationToken) -> Result<(), RuntimeError> {
        let Some(api_state) = target.api.as_ref().filter(|api| stage == Verify::Translator && api.consented()) else {
            return self.supervisor.verify(stage, target, cancel).await;
        };
        let client = self.client.as_ref().ok_or_else(|| RuntimeError(Msg::capture(|| ApiOff::Client(ApiError::Setup).to_string())))?;
        let runtime = self.layout.runtime();
        let active = resolve_api(runtime.clone(), api_state, client, &self.budget).await?;
        let format = api_mode::probe(&active, cancel).await.map_err(|error| RuntimeError(Msg::capture(|| error.to_string())))?;
        if format != api_state.connection.format {
            let mut negotiated = api_state.clone();
            negotiated.connection.format = format;
            // The Save journal still covers api.json until Commit succeeds.
            tokio::task::spawn_blocking(move || {
                fsx::write_atomic(&runtime.join(api_config::FILE), &api_config::encode(&negotiated)?).map_err(ApiConfigError::Io)
            })
            .await
            .map_err(|_| RuntimeError(Msg::text(&Text::WritingApiAnswerFormatInterrupted)))?
            .map_err(|error| RuntimeError(Msg::capture(|| error.to_string())))?;
        }
        Ok(())
    }

    async fn check_alive(&mut self) -> Result<(), RuntimeError> {
        self.supervisor.check_alive().await
    }

    fn was_stale_gguf(&self) -> bool {
        self.stale_gguf
    }
}

fn no_translator() -> Msg {
    Msg::text(&Text::CannotTranslateYetChooseGgufSet)
}

fn stale_gguf() -> Msg {
    Msg::text(&Text::TranslationModelFileChangedGoneSince)
}

/// Clears [`window::Shared::inspected`] when it describes the saved GGUF so a
/// file marked stale does not keep an outdated header line.
fn clear_inspected_for_saved(guard: &mut window::Shared) {
    if let Some(saved_path) = guard.saved.as_ref().and_then(|draft| draft.gguf.as_ref()) {
        if guard.inspected.as_ref().is_some_and(|inspected| &inspected.path == saved_path) {
            guard.inspected = None;
        }
        if guard.saved_header.as_ref().is_some_and(|header| &header.path == saved_path) {
            guard.saved_header = None;
        }
    }
}

/// The saved GGUF of `target`, including the standby file in API mode.
fn saved_gguf(target: Option<&Target>) -> Option<Gguf> {
    target.and_then(|target| target.settings.translator.as_ref()).map(|translator| translator.gguf.clone())
}

/// Reads the header of the saved GGUF off the UI thread through a handle that
/// matches its saved stamp, and hands it to [`window::apply_saved_header`].
/// Nothing waits for it; nothing starts or draws after `closing`.
fn refresh_saved_header(ui: &Ui, state: &SharedState, target: Option<&Target>, closing: &CancellationToken) {
    let Some(saved) = saved_gguf(target) else {
        return;
    };
    {
        let guard = shared(state);
        if closing.is_cancelled() || guard.stale_gguf || guard.saved_header.as_ref().is_some_and(|header| header.path == saved.path && header.stamp == saved.stamp) {
            return;
        }
    }
    let (ui, state, closing) = (ui.clone(), Arc::clone(state), closing.clone());
    drop(tokio::task::spawn_blocking(move || match (!closing.is_cancelled()).then(|| gguf::inspect_saved(&saved)) {
        None => {}
        Some(Ok(header)) => ui.update(move |app| {
            // The window cancels `closing` on this thread when it accepts a close.
            if !closing.is_cancelled() {
                window::apply_saved_header(app, &state, saved, header);
            }
        }),
        Some(Err(error)) => tracing::debug!(%error, "saved GGUF header not read"),
    }));
}

/// Marks the saved GGUF stale and clears any matching inspected header under
/// the same lock.
fn mark_saved_gguf_stale(guard: &mut window::Shared) {
    guard.stale_gguf = true;
    clear_inspected_for_saved(guard);
}

/// Whether the standby GGUF must be checked again before it starts, after a committed Save.
/// `verified_local`: the Save started and tested the local translator.
#[must_use]
pub fn stale_after_save(previous_stale: bool, next: &Target, verified_local: bool) -> bool {
    if next.api_mode() {
        return previous_stale;
    }
    if verified_local {
        return false;
    }
    let Some(local) = next.local() else {
        return false;
    };
    // An unreadable file is not a change: `run_saved` checks it again and offers Retry.
    matches!(local.gguf.freshness(), gguf::Freshness::Changed)
}

/// Whether a Local translator may start, judged before every Local start
/// (Retry, Restart, rollback), not only after an API fallback.
#[derive(Debug, PartialEq, Eq)]
pub enum LocalGguf {
    /// The GGUF still has its saved stamp.
    Ready,
    /// The GGUF changed or is gone (or was already marked so): latch it until a
    /// Local Save verifies the file again.
    Stale,
    /// The stamp could not be read (access denied, a share briefly away): not
    /// a change, so nothing is latched and Retry may work later.
    Unavailable(String),
}

/// Checks the GGUF of a Local start. Once `already_stale` is `true`, the
/// verdict stays [`LocalGguf::Stale`] without touching the disk (a stale GGUF
/// stays latched until a Local Save re-verifies it). Otherwise the stamp check
/// runs off the async runtime.
pub async fn local_gguf_state(already_stale: bool, gguf: &Gguf) -> LocalGguf {
    if already_stale {
        return LocalGguf::Stale;
    }
    let gguf = gguf.clone();
    match tokio::task::spawn_blocking(move || gguf.freshness()).await {
        Ok(gguf::Freshness::Unchanged) => LocalGguf::Ready,
        Ok(gguf::Freshness::Changed) => LocalGguf::Stale,
        Ok(gguf::Freshness::Unavailable(error)) => LocalGguf::Unavailable(error.to_string()),
        Err(error) => LocalGguf::Unavailable(error.to_string()),
    }
}

struct ServerHandles {
    layout: Layout,
    version: &'static str,
    ui: Ui,
    state: SharedState,
    pairing: Arc<Pairing>,
    preferences: Arc<Store>,
    jobs: Jobs<Arc<ImagePipeline>>,
    ready: Arc<AtomicBool>,
    shutdown: CancellationToken,
}

async fn spawn_api_server(handles: ServerHandles) -> Result<(), Msg> {
    match server::bind().await {
        Ok(listener) => {
            let port = listener.local_addr().map(|a| a.port()).ok();
            shared(&handles.state).api_port = port;
            let address = view::api_address(port);
            handles.ui.update(move |app| app.set_api_address(address.as_str().into()));
            let identity = server::Identity {
                version: handles.version,
                installation_id: crate::os::installation_id(&handles.layout.runtime())?,
                session_id: uuid::Uuid::new_v4().simple().to_string(),
            };
            let error_ui = handles.ui;
            tokio::spawn(async move {
                if let Err(error) = server::serve(listener, identity, handles.pairing, handles.preferences, handles.jobs, handles.ready, handles.shutdown).await {
                    let message = Msg::text(&Text::ConnectionPortExtensionStopped { error: arg(&error) });
                    error_ui.update(move |app| window::alarm(app, message, window::Recovery::None));
                }
            });
        }
        Err(error) => {
            let message = Msg::capture(|| error.to_string());
            handles.ui.update(move |app| {
                app.set_api_address(view::api_address(None).as_str().into());
                window::alarm(app, message, window::Recovery::None);
            });
        }
    }
    Ok(())
}

async fn load_startup(layout: &Layout, state: &SharedState) -> (Option<Target>, Option<(Msg, bool)>, Option<Msg>) {
    let startup_layout = layout.clone();
    match tokio::task::spawn_blocking(move || save::startup(&startup_layout)).await {
        Ok(Ok(startup)) => {
            let note = startup.recovered.then(|| (Msg::text(&Text::LastSaveCutOffHalfwayConfiguration), false));
            let api_problem = startup.api_problem.or_else(|| {
                (startup.settings.is_none() && startup.api.as_ref().is_some_and(|state| state.enabled)).then(|| {
                    Msg::text(&Text::SavedModelSettingsMissingOpenModels)
                })
            });
            let target = startup.settings.map(|settings| Target { settings, api: startup.api });
            {
                let mut shared = shared(state);
                shared.saved = target.as_ref().map(|target| save::draft_of(Some(&target.settings), target.api.as_ref()));
                shared.saved_gguf = saved_gguf(target.as_ref());
                shared.saved_at_pick = shared.latest_pick_id;
                shared.gguf = shared.saved.as_ref().and_then(|draft| draft.gguf.clone());
                shared.stale_gguf = startup.gguf_changed;
            }
            (target, note, api_problem)
        }
        Ok(Err(error)) => (None, Some((Msg::capture(|| error.to_string()), true)), None),
        Err(error) => (None, Some((Msg::capture(|| say(&Text::CouldNotFinishReadingSavedConfiguration { error: arg(&error) })), true)), None),
    }
}

async fn start(
    layout: Layout,
    version: &'static str,
    ui: Ui,
    state: SharedState,
    preferences: Arc<Store>,
    closing: CancellationToken,
) -> Result<(Core, HostImpl, CancellationToken), Msg> {
    // Read before the browser server starts: nothing can be writing the store yet.
    let translated_once = preferences.get().preferences.translated_once;
    let runtime = layout.runtime();
    let (budget, shown_usage, api_client) = tokio::task::spawn_blocking(move || {
        let today = Day::today();
        let budget = Budget::load(&runtime, today);
        let usage = budget.usage(today);
        let client = ApiClient::new().map(Arc::new).map_err(|error| Arc::new(ApiOff::Client(error)));
        (budget, usage, client)
    })
    .await
    .map_err(|_| Msg::text(&Text::CouldNotFinishLoadingApiToken))?;
    let ready = Arc::new(AtomicBool::new(false));
    let generation = Generation::default();
    let mut supervisor = Supervisor::new(Bundled { layout: layout.clone() }, Arc::clone(&ready), generation.clone()).map_err(|error| Msg::capture(|| error.to_string()))?;
    let observer_ui = ui.clone();
    supervisor.observe(Box::new(move |id, load| {
        observer_ui.update(move |app| window::set_load(app, view::strip_index(id), load));
    }));
    let pipeline = Arc::new(ImagePipeline::new(supervisor.client(), Ports::default()));
    let cache = Arc::new(DiskCache::new(layout.cache()));
    // `closing` is cancelled by the window as soon as it accepts a close: from
    // then on no job is accepted and every accepted one is cancelled.
    let jobs = Jobs::new(Arc::clone(&pipeline), Some(cache), generation.clone(), closing.clone());
    let bundle = identity::bundle_revision(&layout).map_err(|_| Msg::text(&Text::ModelCatalogFilesMissingFromReader))?;
    let shutdown = closing;
    let pairing = Arc::new(Pairing::load(&layout.runtime()));

    spawn_api_server(ServerHandles {
        layout: layout.clone(),
        version,
        ui: ui.clone(),
        state: Arc::clone(&state),
        pairing: Arc::clone(&pairing),
        preferences: Arc::clone(&preferences),
        jobs: jobs.clone(),
        ready: Arc::clone(&ready),
        shutdown: shutdown.clone(),
    })
    .await?;

    let (target, note, api_problem) = load_startup(&layout, &state).await;
    let key_status = api_key_status(&layout, target.as_ref()).await;
    let core = Core {
        layout: layout.clone(),
        ui: ui.clone(),
        state: Arc::clone(&state),
        supervisor,
        pipeline: Arc::clone(&pipeline),
        jobs: jobs.clone(),
        generation,
        bundle,
        target,
        api_problem,
        budget: Arc::clone(&budget),
        api_client: api_client.clone(),
        pairing: Arc::clone(&pairing),
        shown_lost_gpu: 0,
    };
    core.show_startup(key_status, note, shown_usage);
    // After `show_startup` posted `show_saved`: the UI runs them in order.
    refresh_saved_header(&ui, &state, core.target.as_ref(), &shutdown);
    let host = HostImpl {
        layout,
        ui,
        state,
        budget,
        api_client,
        api_check_task: None,
        shown_usage,
        pairing,
        preferences: Arc::clone(&preferences),
        shown_pairing: PairingView::default(),
        jobs,
        pipeline,
        ready,
        cache_sweep_task: None,
        translated_once_task: None,
        translated_once_recorded: Arc::new(AtomicBool::new(translated_once)),
    };
    Ok((core, host, shutdown))
}

impl Core {
    /// One Save, from the check to the form given back ([`RuntimeCore::save`]
    /// reads the saved GGUF header after it, whatever the outcome).
    async fn save_steps(&mut self, request: SaveCommand, shutdown: CancellationToken, steps_tx: UnboundedSender<SaveStepsUpdate>) -> AfterSave {
        let SaveCommand { draft, key, consent, cancel } = request;
        if shutdown.is_cancelled() {
            return AfterSave::Failed;
        }
        if cancel.is_cancelled() {
            self.finish_save(&cancel, false, AfterSave::Ok, None, Vec::new(), &steps_tx).await;
            return AfterSave::Ok;
        }
        // The check and the close are one step: no job can slip in between and
        // run with the configuration this Save replaces.
        if !self.jobs.close_if_idle() {
            send_steps(&steps_tx, SaveStepsUpdate::Clear);
            let message = Msg::text(&Text::ImageBeingTranslatedWaitFinishThen);
            abort_save_ui(&self.ui, &self.state, &cancel, message);
            return AfterSave::Failed;
        }
        let checking = SaveSteps::checking();
        send_steps(&steps_tx, SaveStepsUpdate::Set(checking.clone()));
        let checking_rows = checking.rows().to_vec();
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| {
            window::show_running(app, &state, &Captions::reloading());
            app.set_saving(true);
            window::clear_save_failure(app, &state);
            window::show_headline(app, Msg::text(&Text::SavingChanges));
            app.set_headline_is_error(false);
            window::show_steps(app, &state, &checking_rows);
            window::show_guide(app);
        });

        let saved = self.target.clone();
        let check = cancel.clone();
        let runtime = self.layout.runtime();
        let workers_ready = self.supervisor.running().is_some_and(|running| running.translator.is_none())
            && self.pipeline.config().is_some_and(|active| matches!(&active.translator, ActiveTranslator::Api(_)));
        let previous_stale = shared(&self.state).stale_gguf;
        // An HTTPS client that did not start blocks only what sends requests:
        // `prepare` still lets a saved key be removed (no connection needed).
        let unavailable = api_unavailable(self.api_client.as_ref().err().map(AsRef::as_ref));
        let prepared = tokio::task::spawn_blocking(move || {
            let key_status = api_key::status(&runtime, saved_url(saved.as_ref()).as_deref());
            let request = Request {
                saved: saved.as_ref(),
                draft: &draft,
                key,
                consent: consent.as_deref(),
                key_status,
                api_unavailable: Some(&unavailable),
                workers_ready,
                previous_stale,
            };
            save::prepare(request, &check)
        })
        .await;
        // Before the plan exists nothing has stopped or been written.
        let check_failed = |message: Msg| {
            let failed = SaveSteps::check_failed(message);
            send_steps(&steps_tx, SaveStepsUpdate::Set(failed.clone()));
            let (rows, state) = (failed.rows().to_vec(), Arc::clone(&self.state));
            self.ui.update(move |app| window::show_steps(app, &state, &rows));
            Err((Msg::text(&Text::NotSavedConfigurationUseDidNot), Recovery::Untouched))
        };
        let mut consent_ask = None;
        let mut prepare_issues = Vec::new();
        let outcome = match prepared {
            Err(error) => check_failed(Msg::capture(|| say(&Text::InternalErrorWhileCheckingModel { error: arg(&error) }))),
            Ok(Err(PrepareError::Draft(issues))) => {
                let failure = check_failed(issues.first().map(|issue| issue.message.clone()).unwrap_or_default());
                prepare_issues = issues;
                failure
            }
            Ok(Err(error)) => check_failed(Msg::capture(|| error.to_string())),
            Ok(Ok(Prepared::Nothing)) => Ok(None),
            Ok(Ok(Prepared::NeedsConsent(ask))) => {
                consent_ask = Some(ask);
                Ok(None)
            }
            Ok(Ok(Prepared::Ready(plan))) => match self.apply_prepared(&plan, &cancel, &shutdown, &steps_tx).await {
                Ok(()) => Ok(Some(CommittedSave {
                    settings: plan.next().settings.clone(),
                    expected_api: plan.next().api_mode(),
                    verified_local: plan.verifies_local(),
                })),
                Err(error) => {
                    tracing::warn!(%error, "save failed");
                    Err((error.summary(), error.recovery))
                }
            },
        };

        let succeeded = outcome.is_ok() && consent_ask.is_none();
        let after = if outcome.is_err() { AfterSave::Failed } else { AfterSave::Ok };
        if shutdown.is_cancelled() {
            return AfterSave::Failed;
        }
        self.settle_save(outcome, &shutdown).await;
        self.jobs.set_accepting(true);
        self.finish_save(&cancel, succeeded, after, consent_ask, prepare_issues, &steps_tx).await;
        after
    }

    /// Whether starting the saved configuration loads the workers.
    fn loads_workers(&self) -> bool {
        self.target.as_ref().is_some_and(|target| {
            target.settings.translator.is_some() || (self.api_problem.is_none() && target.api.as_ref().is_some_and(|api| api.enabled))
        })
    }

    fn show_startup(&self, key_status: KeyStatus, note: Option<(Msg, bool)>, usage: Usage) {
        let captions = Captions::waiting(self.loads_workers());
        let first_run = self.target.is_none();
        let client_error = self.api_client.as_ref().err().map(Arc::clone);
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| {
            app.set_api_unavailable(api_unavailable(client_error.as_deref()).get().into());
            show_key_status(app, &key_status);
            window::show_api_usage(app, usage);
            window::show_saved(app, &state);
            window::show_running(app, &state, &captions);
            if first_run {
                window::show_headline(app, Msg::capture(view::choose_model));
            }
            if let Some((message, blocking)) = note {
                if blocking { window::alarm(app, message, window::Recovery::None); } else { window::show_last_error(app, &state, message); }
            }
            window::refresh(app, &state);
        });
    }

    /// Starts the runtime, then shows whether a key is still saved: API
    /// activation can remove an unreadable or mismatched key file.
    async fn start_and_show_key(&mut self, cancel: &CancellationToken) {
        self.start_saved_runtime(cancel).await;
        if cancel.is_cancelled() {
            return;
        }
        let key_status = api_key_status(&self.layout, self.target.as_ref()).await;
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| {
            show_key_status(app, &key_status);
            window::refresh(app, &state);
        });
    }

    /// Resolves what can run from the saved selection without changing its files.
    async fn runnable(&self, saved: &Target) -> Runnable {
        let api = if let Some(problem) = &self.api_problem {
            Err(problem.clone())
        } else if let Some(state) = saved.api.as_ref().filter(|state| state.enabled) {
            match &self.api_client {
                Ok(client) => resolve_api(self.layout.runtime(), state, client, &self.budget).await.map(Some).map_err(|error| error.0),
                Err(reason) => Err(Msg::capture(|| reason.to_string())),
            }
        } else {
            Ok(None)
        };
        let mut target = saved.clone();
        match api {
            Ok(api) => Runnable { target, api, off: None },
            Err(reason) => {
                if let Some(state) = &mut target.api {
                    state.enabled = false;
                }
                Runnable { target, api: None, off: Some(reason) }
            }
        }
    }

    /// Starts the saved configuration while the idle job queue is closed.
    async fn start_saved_runtime(&mut self, cancel: &CancellationToken) {
        if cancel.is_cancelled() || self.pipeline.config().is_some() || !self.jobs.close_if_idle() {
            return;
        }
        let journal = self.layout.save_journal();
        // A failed rollback leaves this file in place. Restarting workers from
        // a mix of restored and attempted settings would bypass recovery.
        if matches!(tokio::task::spawn_blocking(move || journal.try_exists()).await, Ok(Ok(false))) {
            self.run_saved(false, cancel).await;
        } else {
            let message = Msg::text(&Text::CouldNotConfirmSettingsWereRestored);
            self.ui.update(move |app| window::alarm(app, message, window::Recovery::None));
        }
        if !cancel.is_cancelled() {
            self.jobs.set_accepting(true);
        }
    }

    fn runtime_notice(&self, off: Option<Msg>, blocked: Option<Msg>) {
        if off.is_none() && blocked.is_none() {
            return;
        }
        self.ui.update(move |app| {
            if let Some(reason) = off {
                let message = Msg::capture(|| say(&Text::ApiModeOff { reason: reason.get().split_whitespace().collect::<Vec<_>>().join(" ") }));
                window::alarm(app, message, window::Recovery::None);
                if let Some(blocked) = blocked {
                    // Keep the API reason in System and the next action in the strip.
                    window::show_headline(app, blocked);
                    window::show_guide(app);
                }
            } else if let Some(blocked) = blocked {
                window::alarm(app, blocked, window::Recovery::None);
            }
        });
    }

    /// Reuses matching workers started by Save or rollback, or starts the
    /// effective target after checking that any Local GGUF is still unchanged.
    async fn run_saved(&mut self, reuse_workers: bool, cancel: &CancellationToken) {
        if cancel.is_cancelled() {
            return;
        }
        let Some(saved) = &self.target else {
            if let Some(problem) = &self.api_problem {
                self.runtime_notice(Some(problem.clone()), Some(no_translator()));
            }
            return;
        };
        let Runnable { target, api, off } = self.runnable(saved).await;
        if cancel.is_cancelled() {
            return;
        }
        let mut newly_stale = false;
        let blocked = match (api.as_ref(), target.local()) {
            (Some(_), _) => None,
            (None, None) => Some(no_translator()),
            (None, Some(local)) => {
                let already_stale = shared(&self.state).stale_gguf;
                match local_gguf_state(already_stale, &local.gguf).await {
                    LocalGguf::Ready => None,
                    LocalGguf::Stale => {
                        if !already_stale {
                            mark_saved_gguf_stale(&mut shared(&self.state));
                            newly_stale = true;
                        }
                        Some(stale_gguf())
                    }
                    LocalGguf::Unavailable(reason) => {
                        // Translation is off until Retry works: workers left from before
                        // must not keep reporting ready to the browser.
                        if self.supervisor.has_workers() && let Err(error) = self.supervisor.stop().await {
                            tracing::warn!(%error, "workers could not be stopped after translation was disabled");
                        }
                        self.show_runtime_captions();
                        if !cancel.is_cancelled() {
                            let message = Msg::text(&Text::CouldNotReadTranslationModelFile { reason: arg(&reason) });
                            self.ui.update(move |app| window::alarm(app, message, window::Recovery::Retry));
                        }
                        return;
                    }
                }
            }
        };
        if cancel.is_cancelled() {
            return;
        }
        if blocked.is_some() {
            if self.supervisor.has_workers() && let Err(error) = self.supervisor.stop().await {
                tracing::warn!(%error, "workers could not be stopped after translation was disabled");
            }
            self.show_runtime_captions();
            self.runtime_notice(off, blocked);
            if newly_stale {
                let state = Arc::clone(&self.state);
                self.ui.update(move |app| window::refresh(app, &state));
            }
            return;
        }
        self.runtime_notice(off, None);
        let workers_match = self.supervisor.running().is_some_and(|running| running.translator.is_some() == target.local().is_some());
        if (!reuse_workers || !workers_match)
            && let Err(error) = self.supervisor.start_checked(&target, cancel).await
        {
            if !cancel.is_cancelled() {
                if matches!(error, WorkerError::StaleGguf) {
                    mark_saved_gguf_stale(&mut shared(&self.state));
                    self.show_runtime_captions();
                    let state = Arc::clone(&self.state);
                    let message = stale_gguf();
                    self.ui.update(move |app| {
                        window::alarm(app, message, window::Recovery::None);
                        window::refresh(app, &state);
                    });
                } else {
                    let message = Msg::capture(|| error.to_string());
                    self.ui.update(move |app| window::alarm(app, message, window::Recovery::Retry));
                }
            }
            return;
        }
        if cancel.is_cancelled() {
            return;
        }
        self.activate(&target, api);
    }

    fn activate(&self, target: &Target, api: Option<ApiActive>) {
        let Some(running) = self.supervisor.running() else {
            return;
        };
        let translator = api.map(ActiveTranslator::Api).or_else(|| {
            target.local().zip(running.translator).map(|(translator, device)| ActiveTranslator::Local { translator: translator.clone(), device })
        });
        self.pipeline.set_active(translator.map(|translator| Active {
            settings: target.settings.clone(),
            running,
            bundle: self.bundle.clone(),
            translator,
            lost_gpu: self.supervisor.lost_gpu(),
        }));
        self.show_runtime_captions();
    }

    fn suspend_pipeline(&self) {
        let was_api = self.pipeline.config().is_some_and(|active| matches!(&active.translator, ActiveTranslator::Api(_)));
        self.pipeline.set_active(None);
        if was_api {
            self.ui.update(|app| window::show_api_translator_chip(app, None));
        }
    }

    fn show_runtime_captions(&self) {
        let active = self.pipeline.config();
        let captions = active.as_deref().map_or_else(
            || Captions::waiting(self.target.as_ref().is_some_and(|target| target.settings.translator.is_some())),
            |active| self.captions(active),
        );
        let is_api = active.is_some_and(|active| matches!(&active.translator, ActiveTranslator::Api(_)));
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| {
            window::show_running(app, &state, &captions);
            if is_api {
                window::show_api_translator_chip(app, Some(&captions.translator.text));
            }
        });
    }

    fn captions(&self, active: &Active) -> Captions {
        let settings = &active.settings;
        let health = |id| self.supervisor.process(id).map_or(Value::Null, |process| process.health().clone());
        let reported = |id, pointer| view::running_on(health(id).pointer(pointer));
        // Under Tự động only: a GPU chosen by hand stops the page instead.
        let stage = |id, caption: &dyn Fn() -> (String, bool)| {
            if active.lost_gpu.lost(id) { Caption::capture(view::lost_gpu_caption) } else { Caption::capture(caption) }
        };
        let caption = match &active.translator {
            ActiveTranslator::Local { translator, .. } => view::TranslatorCaption::Local { device: self.supervisor.translator_device(), chosen: translator.options.device },
            ActiveTranslator::Api(api) => view::TranslatorCaption::Api(&api.url),
        };
        // Every caption is kept in every language (rendered once per language
        // from the same facts), so a change of interface language redraws it.
        let detector_reported = reported(WorkerId::Detector, "/detector/execution");
        let ocr_reported = reported(WorkerId::Ocr, "/ocr/execution");
        let restorer_reported = reported(WorkerId::Restorer, "/restoration/execution");
        Captions {
            translator: Caption::capture(|| view::translator_caption(caption)),
            detector: stage(WorkerId::Detector, &|| view::stage_caption(&detector_reported, settings.detector.device, &view::detector_cpu_note(settings.detector.model))),
            ocr: stage(WorkerId::Ocr, &|| view::ocr_caption(&ocr_reported, settings.ocr.device, settings.ocr.model)),
            restoration: if settings.restoration {
                stage(WorkerId::Restorer, &|| view::restorer_caption(&restorer_reported, settings.restorer_device))
            } else {
                Caption::default()
            },
        }
    }

    async fn apply_prepared(
        &mut self,
        plan: &Plan,
        cancel: &CancellationToken,
        shutdown: &CancellationToken,
        steps_tx: &UnboundedSender<SaveStepsUpdate>,
    ) -> Result<(), SaveError> {
        let mut steps = SaveSteps::planned(&plan.steps());
        let ui = self.ui.clone();
        let shared_state = Arc::clone(&self.state);
        let tx = steps_tx.clone();
        let progress = move |row: Row, state: StepState| {
            steps.update(row, state);
            send_steps(&tx, SaveStepsUpdate::Set(steps.clone()));
            let rows = steps.rows().to_vec();
            let shared_state = Arc::clone(&shared_state);
            ui.update(move |app| window::show_steps(app, &shared_state, &rows));
        };
        self.suspend_pipeline();
        let runtime = SaveRuntime {
            supervisor: &mut self.supervisor,
            layout: &self.layout,
            client: self.api_client.as_ref().ok().map(Arc::clone),
            budget: Arc::clone(&self.budget),
            stale_gguf: false,
        };
        let mut runtime = UntilShutdown::new(runtime, shutdown.clone());
        save::apply(&self.layout, plan, &mut runtime, cancel, progress).await
    }

    async fn finish_save(
        &self,
        cancel: &CancellationToken,
        succeeded: bool,
        after: AfterSave,
        consent_ask: Option<ConsentAsk>,
        prepare_issues: Vec<Issue>,
        steps_tx: &UnboundedSender<SaveStepsUpdate>,
    ) {
        let key_status = api_key_status(&self.layout, self.target.as_ref()).await;
        let consent = consent_ask.map(|ask| (ask, self.pairing.view(Instant::now()).paired));
        let state = Arc::clone(&self.state);
        let cancel = cancel.clone();
        if succeeded || consent.is_some() {
            send_steps(steps_tx, SaveStepsUpdate::Clear);
        }
        self.ui.update(move |app| {
            let asked = consent.is_some();
            let mut consent = consent;
            let (has_saved, held_gguf, still_save_failed) = {
                let mut shared = shared(&state);
                let slot_cancelled = shared.save_cancel.take().is_some_and(|token| token.is_cancelled());
                let cancelled = cancel.is_cancelled() || slot_cancelled;
                if cancelled {
                    consent = None;
                }
                shared.consent_url = consent.as_ref().map(|(ask, _)| ask.url.clone());
                // Do not overwrite `save_failed` from the transaction outcome:
                // `show_save_failure` already set it with the Save failure text,
                // and a newer UI update (such as a download error) may have since
                // replaced that text and cleared the flag.
                (shared.saved.is_some(), shared.held_gguf.take(), shared.save_failed)
            };
            app.set_saving(false);
            show_key_status(app, &key_status);
            window::settle_headline(app, has_saved);
            if succeeded {
                window::clear_api_key(app);
                if has_saved {
                    window::show_saved(app, &state);
                }
            }
            if succeeded || asked {
                window::show_steps(app, &state, &[]);
            }
            window::refresh(app, &state);
            if !prepare_issues.is_empty() {
                window::show_save_issues(app, prepare_issues);
            }
            if let Some((ask, paired)) = consent {
                window::show_consent(app, &ask, paired);
            }
            if let Some(held) = held_gguf {
                let drain_after = if after == AfterSave::Failed && still_save_failed {
                    AfterSave::Failed
                } else {
                    AfterSave::Ok
                };
                window::apply_or_hold_gguf(app, &state, held, drain_after);
            }
            // A saved header that arrived while this Save held the form.
            window::apply_held_saved_header(app, &state);
        });
    }

    /// Runs what the Save left: the new configuration, the old one again, or nothing.
    async fn settle_save(&mut self, outcome: Result<Option<CommittedSave>, (Msg, Recovery)>, shutdown: &CancellationToken) {
        match outcome {
            Ok(Some(committed)) => self.reload_after_save(committed, shutdown).await,
            Ok(None) => self.show_runtime_captions(),
            Err((message, recovery)) => {
                if recovery == Recovery::PreviousStale {
                    mark_saved_gguf_stale(&mut shared(&self.state));
                }
                // A failed journal restore or stale previous GGUF must leave the pipeline inactive.
                if recovery == Recovery::Restarted || (recovery == Recovery::Untouched && self.pipeline.config().is_none() && self.supervisor.running().is_some()) {
                    self.run_saved(true, shutdown).await;
                } else {
                    self.show_runtime_captions();
                }
                let state = Arc::clone(&self.state);
                self.ui.update(move |app| window::show_save_failure(app, &state, message));
            }
        }
    }

    /// Reloads the committed API state, including a format negotiated by the probe.
    async fn reload_after_save(&mut self, committed: CommittedSave, shutdown: &CancellationToken) {
        let CommittedSave { settings, expected_api, verified_local } = committed;
        let runtime = self.layout.runtime();
        let (api, problem) = match tokio::task::spawn_blocking(move || api_config::load(&runtime)).await {
            Ok(Ok(None)) if expected_api => (None, Some(Msg::text(&Text::ApiSettingsFileJustSavedMissing))),
            Ok(Ok(api)) => (api, None),
            Ok(Err(error)) => (None, Some(Msg::capture(|| error.to_string()))),
            Err(_) => (None, Some(Msg::text(&Text::CouldNotFinishReadingApiSettings))),
        };
        let next = Target { settings, api };
        // A Save in API mode leaves the standby GGUF as it was.
        let stale = if expected_api {
            None
        } else {
            let previous_stale = shared(&self.state).stale_gguf;
            let check_target = next.clone();
            match tokio::task::spawn_blocking(move || stale_after_save(previous_stale, &check_target, verified_local)).await {
                Ok(stale) => Some(stale),
                Err(error) => {
                    tracing::warn!(%error, "standby GGUF stamp check did not finish after Save");
                    Some(next.local().is_some() && !verified_local)
                }
            }
        };
        {
            let mut shared = shared(&self.state);
            shared.saved = Some(save::draft_of(Some(&next.settings), next.api.as_ref()));
            shared.saved_gguf = saved_gguf(Some(&next));
            shared.saved_at_pick = shared.latest_pick_id;
            shared.gguf = shared.saved.as_ref().and_then(|draft| draft.gguf.clone());
            let saved_identity = shared.saved_gguf.as_ref().map(|gguf| (gguf.path.clone(), gguf.stamp));
            if shared.saved_header.as_ref().is_some_and(|header| Some((header.path.clone(), header.stamp)) != saved_identity) {
                shared.saved_header = None;
            }
            if let Some(stale) = stale {
                shared.stale_gguf = stale;
                if stale {
                    clear_inspected_for_saved(&mut shared);
                }
            }
        }
        self.target = Some(next);
        self.api_problem = problem;
        // Advance on every committed Save (including light Saves that skip
        // Supervisor::start_all); an extra advance after a full Save is harmless.
        self.generation.advance();
        self.run_saved(true, shutdown).await;
    }
}

struct CommittedSave {
    settings: Settings,
    expected_api: bool,
    verified_local: bool,
}

impl RuntimeCore for Core {
    fn summary(&self) -> CoreSummary {
        CoreSummary {
            saved_api: self.target.as_ref().and_then(|target| target.api.clone()),
            loads_workers: self.loads_workers(),
            should_start: self.target.is_some() || self.api_problem.is_some(),
        }
    }

    async fn start_runtime(&mut self, cancel: CancellationToken) {
        self.start_and_show_key(&cancel).await;
    }

    async fn save(&mut self, request: SaveCommand, shutdown: CancellationToken, steps_tx: UnboundedSender<SaveStepsUpdate>) -> AfterSave {
        let after = self.save_steps(request, shutdown.clone(), steps_tx).await;
        // Every outcome (done, failed, cancelled before it started, refused
        // while translating), after the form was given back: a startup read
        // that landed while this Save held the form was dropped, and nothing
        // else reads it again. It returns at once when the header already
        // shows the saved file, or when the app is closing.
        refresh_saved_header(&self.ui, &self.state, self.target.as_ref(), &shutdown);
        after
    }

    fn check_exited(&mut self) -> Option<WorkerId> {
        let dead = self.supervisor.exited()?;
        self.suspend_pipeline();
        Some(dead)
    }

    fn refresh_runtime(&mut self) {
        let Some(active) = self.pipeline.config() else {
            return;
        };
        // Read before drawing: a GPU lost meanwhile is seen at the next tick.
        let lost = active.lost_gpu.bits();
        if lost != self.shown_lost_gpu {
            self.shown_lost_gpu = lost;
            self.show_runtime_captions();
        }
    }

    fn show_runtime(&self) {
        self.show_runtime_captions();
    }

    async fn stop(&mut self) {
        if let Err(error) = self.supervisor.stop().await {
            tracing::warn!(%error, "workers not stopped cleanly on exit; their job objects end them");
        }
    }
}

impl Host for HostImpl {
    type GgufResult = HeldGguf;

    fn sync_pairing(&mut self) {
        let view = self.pairing.view(Instant::now());
        if view != self.shown_pairing {
            self.shown_pairing = view.clone();
            self.ui.update(move |app| window::show_pairing(app, &view));
        }
    }

    fn pair_deny(&mut self) {
        self.pairing.deny();
        self.sync_pairing();
    }

    async fn pair_forget(&mut self) {
        let pairing = Arc::clone(&self.pairing);
        match tokio::task::spawn_blocking(move || pairing.forget()).await {
            Ok(Ok(())) => self.sync_pairing(),
            Ok(Err(error)) => {
                let message = Msg::capture(|| error.to_string());
                self.ui.update(move |app| window::alarm(app, message, window::Recovery::None));
            }
            Err(error) => tracing::warn!(%error, "forgetting paired browsers did not finish"),
        }
    }

    fn tick_housekeeping(&mut self, ticks: u32) {
        // In memory, never waiting on a ledger write (`Budget::usage` reads a snapshot):
        // a stalled disk must not stop the loop from serving Cancel, Download or Quit.
        let usage = self.budget.usage(Day::today());
        let previous = std::mem::replace(&mut self.shown_usage, usage);
        if usage != previous && view::api_usage(usage) != view::api_usage(previous) {
            self.ui.update(move |app| window::show_api_usage(app, usage));
        }
        // `Store::get` waits while a preferences write holds the store: the tick
        // only reads the flag it keeps itself and writes it once, in the background.
        if self.jobs.translated() > 0
            && self.translated_once_task.as_ref().is_none_or(JoinHandle::is_finished)
            && !self.translated_once_recorded.swap(true, Ordering::AcqRel)
        {
            let store = Arc::clone(&self.preferences);
            let recorded = Arc::clone(&self.translated_once_recorded);
            self.translated_once_task = Some(tokio::task::spawn_blocking(move || {
                if let Err(error) = store.update(|preferences| preferences.translated_once = true) {
                    // Not saved (a full drive): a later tick tries again.
                    recorded.store(false, Ordering::Release);
                    tracing::warn!(%error, "first translation not recorded");
                }
            }));
        }
        // A cancelled job still inside a stage holds the Save too.
        let pending = self.jobs.busy();
        let changed = {
            let mut shared = shared(&self.state);
            std::mem::replace(&mut shared.pending, pending) != pending
        };
        if changed {
            let state = Arc::clone(&self.state);
            let line = view::queue_text(pending);
            self.ui.update(move |app| {
                app.set_queue_text(line.as_str().into());
                window::refresh(app, &state);
            });
        }
        if ticks.is_multiple_of(60) && self.cache_sweep_task.as_ref().is_none_or(JoinHandle::is_finished) {
            let cache = DiskCache::new(self.layout.cache());
            self.cache_sweep_task = Some(tokio::task::spawn_blocking(move || {
                if let Err(error) = cache.sweep() {
                    tracing::warn!(%error, "cache sweep failed");
                }
            }));
        }
    }

    fn show_preferences(&mut self, snapshot: preferences::Shared) {
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| window::show_preferences(app, &state, snapshot));
    }

    fn apply_interface(&mut self, preferences: preferences::Shared) {
        let client_error = self.api_client.as_ref().err().map(Arc::clone);
        relabel_window(&self.ui, &self.layout, &self.state, preferences, Some((client_error, self.shown_usage)));
    }

    fn show_save_steps(&mut self, steps: &SaveSteps) {
        let rows = steps.rows().to_vec();
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| window::show_steps(app, &state, &rows));
    }

    fn relabel_saving(&mut self) {
        let captions = Captions::reloading();
        let headline = Msg::text(&Text::SavingChanges);
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| {
            // If Save's finish callback already ran on the UI thread, do not
            // overwrite the settled captions or headline with "Saving changes".
            if !app.get_saving() {
                return;
            }
            window::show_running(app, &state, &captions);
            if !app.get_headline_is_error() {
                window::show_headline(app, headline);
            }
            window::show_guide(app);
        });
    }

    fn relabel_loading(&mut self, loads_workers: bool) {
        let captions = Captions::waiting(loads_workers);
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| window::show_running(app, &state, &captions));
    }

    fn alarm(&mut self, message: Msg, recovery: window::Recovery) {
        self.ui.update(move |app| window::alarm(app, message, recovery));
    }

    fn api_check(&mut self, draft: ApiDraft, key: Option<ApiKey>, cancel: CancellationToken, saved: Option<ApiState>, shutdown: CancellationToken) {
        if self.api_check_task.as_ref().is_some_and(|task| !task.is_finished()) {
            let message = Msg::text(&Text::PreviousCheckStillWaitingProviderTry);
            self.abort_api_check(&cancel, message);
            return;
        }
        let client = match &self.api_client {
            Ok(client) => Arc::clone(client),
            Err(reason) => {
                self.abort_api_check(&cancel, Msg::capture(|| reason.to_string()));
                return;
            }
        };
        let runtime = self.layout.runtime();
        let budget = Arc::clone(&self.budget);
        let ui = self.ui.clone();
        let state = Arc::clone(&self.state);
        self.api_check_task = Some(tokio::spawn(async move {
            let request = api_mode::CheckRequest {
                draft: &draft,
                typed_key: key,
                saved: saved.as_ref(),
            };
            // Shutdown aborts a request in flight inside the budgeted call, which
            // settles its reservation; dropping the future here would not.
            let result = api_mode::check(request, &runtime, &client, &budget, &cancel, &shutdown).await;
            let usage = Some(budget.usage(Day::today()));
            let (check_state, message) = match result {
                Ok(format) => (2, Msg::capture(|| window::api_check_ok(&draft.model, format))),
                Err(error) => (3, Msg::capture(|| error.to_string())),
            };
            ui.update(move |app| {
                if cancel.is_cancelled() {
                    return;
                }
                shared(&state).api_check = None;
                window::show_api_check(app, check_state, message);
                if let Some(usage) = usage {
                    window::show_api_usage(app, usage);
                }
            });
        }));
    }

    fn abort_api_check(&mut self, cancel: &CancellationToken, message: Msg) {
        abort_api_check_ui(&self.ui, &self.state, cancel, message);
    }

    fn inspect_gguf(&mut self, path: PathBuf, pick: u64) -> JoinHandle<HeldGguf> {
        // The pick this inspection serves: a later pick of the same file wins.
        let pick = Some(pick);
        tokio::task::spawn_blocking(move || {
            let result = gguf::inspect(&path);
            HeldGguf { path, result, pick }
        })
    }

    fn finish_gguf(&mut self, inspection: HeldGguf, after_save: AfterSave) {
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| window::apply_or_hold_gguf(app, &state, inspection, after_save));
    }

    fn set_download_cancel(&mut self, cancel: Option<CancellationToken>) {
        let mut guard = shared(&self.state);
        if let Some(token) = &cancel
            && guard.download_request == DownloadRequest::Cancelling
        {
            token.cancel();
            guard.download_request = DownloadRequest::Pending;
        }
        guard.download_cancel = cancel;
    }

    fn start_download(&mut self, cancel: CancellationToken) -> Option<JoinHandle<DownloadOutcome>> {
        let pinned = match download::default_model(&self.layout) {
            Ok(pinned) => pinned,
            Err(error) => {
                let message = Msg::capture(|| error.to_string());
                let state = Arc::clone(&self.state);
                self.ui.update(move |app| {
                    window::show_non_save_failure(app, &state, message);
                    window::clear_download_ui(app, &state);
                });
                return None;
            }
        };
        let folder = self.layout.runtime().join("models");
        window::resolve_download_pick(&self.state, folder.join(&pinned.file));
        let log = self.layout.logs().join("download.stderr.log");
        let start_name = pinned.name.clone();
        let total = pinned.bytes;
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| {
            // A new attempt replaces the message of the last one ("Đã hủy tải…").
            window::clear_save_failure(app, &state);
            app.set_downloading(true);
            shared(&state).download_line = Some(DownloadLine::Progress { name: start_name, done: 0, total });
            window::show_download(app, &state);
            window::show_guide(app);
        });
        let progress_ui = self.ui.clone();
        let progress_state = Arc::clone(&self.state);
        Some(tokio::spawn(async move {
            let name = pinned.name.clone();
            match download::fetch(&pinned, &folder, &log, &cancel, move |done, total| {
                let name = name.clone();
                let state = Arc::clone(&progress_state);
                progress_ui.update(move |app| {
                    if !app.get_downloading() {
                        return;
                    }
                    shared(&state).download_line = Some(DownloadLine::Progress { name, done, total });
                    window::show_download(app, &state);
                });
            })
            .await
            {
                Ok(path) => DownloadOutcome::Finished(path),
                Err(error) => DownloadOutcome::Failed(Msg::capture(|| error.to_string())),
            }
        }))
    }

    async fn drain_on_shutdown(&mut self) {
        let check = self.api_check_task.take();
        let jobs = &self.jobs;
        let drain = async move {
            jobs.wait_idle().await;
            if let Some(task) = check
                && let Err(error) = task.await
            {
                tracing::warn!(%error, "connection check did not finish cleanly on exit");
            }
        };
        if tokio::time::timeout(SHUTDOWN_DRAIN, drain).await.is_err() {
            tracing::warn!("jobs still running at exit; their token holds are settled on the next start");
        }
    }

    fn finish_download(&mut self, outcome: Result<DownloadOutcome, Msg>) -> Option<(PathBuf, u64)> {
        match outcome {
            Ok(DownloadOutcome::Finished(path)) => {
                // Taken before the picker reopens below: a manual pick made after
                // this is newer than the download's inspection.
                let pick = window::current_pick(&self.state);
                let state = Arc::clone(&self.state);
                self.ui.update(move |app| window::clear_download_ui(app, &state));
                Some((path, pick))
            }
            Ok(DownloadOutcome::Failed(message)) | Err(message) => {
                let layout = self.layout.clone();
                let state = Arc::clone(&self.state);
                self.ui.update(move |app| {
                    window::show_non_save_failure(app, &state, message);
                    // A cancelled or failed download changed the room on the drive.
                    window::show_machine(app, &layout);
                    window::clear_download_ui(app, &state);
                });
                None
            }
        }
    }

    fn cancel_deferred_save(&mut self, cancel: &CancellationToken) {
        cancel.cancel();
        let state = Arc::clone(&self.state);
        self.ui.update(move |app| {
            let (released, has_saved) = {
                let mut guard = shared(&state);
                // Only release the window's slot if it holds a cancelled token, so a
                // cancelled deferred Save never clears an unrelated running Save's slot.
                let released = guard.save_cancel.as_ref().is_some_and(CancellationToken::is_cancelled);
                if released {
                    guard.save_cancel = None;
                    guard.consent_url = None;
                }
                (released, guard.saved.is_some())
            };
            if released {
                app.set_saving(false);
                window::settle_headline(app, has_saved);
                window::refresh(app, &state);
                window::release_form(app, &state);
            }
        });
    }

    fn abort_save(&mut self, cancel: &CancellationToken, message: Msg) {
        abort_save_ui(&self.ui, &self.state, cancel, message);
    }

    fn close_jobs(&mut self, cancel_active: bool) {
        self.ready.store(false, Ordering::Release);
        self.pipeline.set_active(None);
        self.jobs.set_accepting(false);
        if cancel_active {
            self.jobs.cancel_all();
        }
    }
}
