//! MangaLens.exe: one window, one engine.
//!
//! The UI thread runs the Slint event loop; the engine (workers, job queue,
//! extension API, Save) runs on a background tokio runtime and talks back
//! through `slint::invoke_from_event_loop`. Closing the window stops every model.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// OS calls that need `unsafe` live in manga-lens-sys only.
#![forbid(unsafe_code)]

use manga_lens_app::engine::{Command, PreferencesWatch, Ui};
use manga_lens_app::window::{SharedState, shared};
use manga_lens_app::{engine, log as applog, os, preferences_writer, view, window};

use manga_lens_core::text::{Text, arg, say};
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use manga_lens_core::api_config::{KeyIntent, Mode};
use manga_lens_core::api_key::ApiKey;
use manga_lens_core::i18n::{self, Msg};
use manga_lens_core::paths::Layout;
use manga_lens_core::preferences::{self, Store};
use manga_lens_ui::AppWindow;
use slint::ComponentHandle;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const VERSION: &str = concat!("Manga Lens ", env!("CARGO_PKG_VERSION"), " Beta 1");

/// How long closing the window waits for the models to stop before the app exits anyway.
const QUIT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long closing the window waits for queued preference edits to finish writing.
const PREFERENCES_DRAIN: Duration = Duration::from_secs(5);
/// Minimum time given to [`Store::close`] at exit for any remaining background writer.
const STORE_CLOSE_MIN: Duration = Duration::from_secs(1);
/// How long exit waits for the last log lines to reach the disk.
const LOG_FLUSH: Duration = Duration::from_secs(1);

/// The `app` folder next to `MangaLens.exe`. A debug build run from the
/// workspace uses the repository itself, so development needs no flag.
fn locate() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|error| say(&Text::CouldNotFindWhereApp { error: arg(&error) }))?;
    let portable = exe.parent().map(|folder| folder.join("app"));
    if let Some(root) = portable.filter(|root| root.join("reader").is_dir()) {
        return Ok(root);
    }
    #[cfg(debug_assertions)]
    {
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        if let Some(root) = workspace.parent().and_then(std::path::Path::parent).filter(|root| root.join("reader").is_dir()) {
            return Ok(root.to_path_buf());
        }
    }
    Err(say(&Text::AppFolderNextMangalensExeMissing))
}

fn send(sender: &mpsc::UnboundedSender<Command>, command: Command) {
    if sender.send(command).is_err() {
        tracing::debug!("engine already stopped");
    }
}

/// Connects every callback of the window.
fn wire(
    app: &AppWindow,
    layout: &Layout,
    sender: &mpsc::UnboundedSender<Command>,
    state: &SharedState,
    writer: Rc<preferences_writer::Writer>,
    closing: &CancellationToken,
) {
    preferences_writer::wire(app, state, writer);
    wire_model(app, sender, state);
    wire_save(app, sender, state);
    wire_pages(app, layout, state);
    wire_pairing(app, sender);
    wire_close(app, state, closing);
}

/// Browser pairing: refuse (or reopen after wrong codes) and forget. The
/// browser confirms with the code typed from the window; there is no Allow.
fn wire_pairing(app: &AppWindow, sender: &mpsc::UnboundedSender<Command>) {
    app.on_pair_deny({
        let sender = sender.clone();
        move || send(&sender, Command::PairDeny)
    });
    app.on_pair_forget({
        let sender = sender.clone();
        move || send(&sender, Command::PairForget)
    });
}

/// The Model page: edits, the GGUF and the default download.
fn wire_model(app: &AppWindow, sender: &mpsc::UnboundedSender<Command>, state: &SharedState) {
    let weak = app.as_weak();
    app.on_api_provider_changed({
        let (weak, state) = (weak.clone(), Arc::clone(state));
        move |index| {
            let (Some(app), Some(provider)) = (weak.upgrade(), view::provider_at(index)) else { return };
            if app.get_saving() || app.get_consent_open() || app.get_api_provider() == index {
                return;
            }
            cancel_api_check(&app, &state);
            app.set_api_provider(index);
            app.set_api_url(provider.url().unwrap_or_default().into());
            window::clear_api_key(&app);
            app.set_api_key_intent(0);
            app.invoke_draft_changed();
        }
    });
    let changed = Arc::clone(state);
    app.on_draft_changed({
        let weak = weak.clone();
        move || {
            let Some(app) = weak.upgrade() else { return };
            if app.get_saving() || shared(&changed).save_cancel.is_some() {
                return;
            }
            cancel_api_check(&app, &changed);
            window::refresh(&app, &changed);
        }
    });
    app.on_pick_gguf({
        let (weak, sender, state) = (weak.clone(), sender.clone(), Arc::clone(state));
        // The dialog runs inside this callback. UI Automation (screen readers,
        // test scripts) can still press the button while the window is
        // disabled; that press would open a second dialog inside the first.
        let picking = std::cell::Cell::new(false);
        move || {
            let Some(app) = weak.upgrade() else { return };
            if !window::pick_gguf_allowed(&app, &state) || picking.replace(true) {
                return;
            }
            let current = shared(&state).gguf.clone();
            let picked = os::pick_gguf(&app.window().window_handle(), current.as_deref());
            picking.set(false);
            if let Some(path) = picked
                && window::pick_gguf_allowed(&app, &state)
            {
                let pick = window::set_latest_pick(&state, window::LatestPick::Path(path.clone()));
                send(&sender, Command::Gguf(path, pick));
            }
        }
    });
    app.on_download_default({
        let (weak, sender, state) = (weak.clone(), sender.clone(), Arc::clone(state));
        move || {
            let Some(app) = weak.upgrade() else { return };
            if !window::try_begin_download(&app, &state) {
                return;
            }
            if sender.send(Command::Download).is_err() {
                window::show_non_save_failure(&app, &state, Msg::text(&Text::EngineHasStoppedReopenAppDownload));
                window::clear_download_ui(&app, &state);
            }
        }
    });
    app.on_cancel_download({
        let state = Arc::clone(state);
        move || window::cancel_download_ui(&state)
    });
}

/// The Save bar and the status strip's recovery button.
fn wire_save(app: &AppWindow, sender: &mpsc::UnboundedSender<Command>, state: &SharedState) {
    let weak = app.as_weak();
    app.on_api_check({
        let (weak, sender, state) = (weak.clone(), sender.clone(), Arc::clone(state));
        move || {
            let Some(app) = weak.upgrade() else { return };
            submit_api_check(&app, &sender, &state);
        }
    });
    app.on_save({
        let (weak, sender, state) = (weak.clone(), sender.clone(), Arc::clone(state));
        move || {
            let Some(app) = weak.upgrade() else { return };
            submit_save(&app, &sender, &state, None);
        }
    });
    app.on_consent_accept({
        let (weak, sender, state) = (weak.clone(), sender.clone(), Arc::clone(state));
        move || {
            let Some(app) = weak.upgrade() else { return };
            let consent = shared(&state).consent_url.take();
            app.set_consent_open(false);
            if let Some(url) = consent {
                submit_save(&app, &sender, &state, Some(url));
            }
            window::release_form(&app, &state);
        }
    });
    app.on_consent_cancel({
        let (weak, state) = (weak.clone(), Arc::clone(state));
        move || {
            let Some(app) = weak.upgrade() else { return };
            shared(&state).consent_url = None;
            app.set_consent_open(false);
            window::release_form(&app, &state);
        }
    });
    app.on_discard({
        let (weak, state) = (weak.clone(), Arc::clone(state));
        move || {
            let Some(app) = weak.upgrade() else { return };
            if !window::discard(&app, &state) {
                return;
            }
            cancel_api_check(&app, &state);
            window::refresh(&app, &state);
        }
    });
    app.on_cancel_save({
        let state = Arc::clone(state);
        move || {
            if let Some(cancel) = &shared(&state).save_cancel {
                cancel.cancel();
            }
        }
    });
    app.on_recover({
        let sender = sender.clone();
        move || send(&sender, Command::Recover)
    });
}

/// Cancels any running API connection check and clears its display.
fn cancel_api_check(app: &AppWindow, state: &SharedState) {
    if let Some(cancel) = shared(state).api_check.take() {
        cancel.cancel();
    }
    window::clear_api_check(app);
}

/// Tests the API form as typed without saving or stopping workers.
fn submit_api_check(app: &AppWindow, sender: &mpsc::UnboundedSender<Command>, state: &SharedState) {
    {
        let guard = shared(state);
        if guard.save_cancel.is_some() || guard.consent_url.is_some() || guard.api_check.is_some() {
            return;
        }
    }
    let (draft, issues) = window::check_draft(app, state);
    if !issues.is_empty() {
        window::refresh(app, state);
        return;
    }
    if draft.mode != Mode::Api {
        return;
    }
    let key = if draft.api.key == KeyIntent::Replace {
        match ApiKey::new(&app.get_api_key_text()) {
            Ok(key) => Some(key),
            Err(error) => {
                app.set_api_key_format_error(true);
                window::refresh(app, state);
                app.set_api_key_error(error.to_string().as_str().into());
                return;
            }
        }
    } else {
        None
    };
    let cancel = CancellationToken::new();
    shared(state).api_check = Some(cancel.clone());
    window::show_api_check(app, 1, Msg::empty());
    if sender.send(Command::ApiCheck { draft: draft.api, key, cancel }).is_err() {
        shared(state).api_check = None;
        window::show_api_check(app, 3, Msg::text(&Text::EngineHasStoppedReopenAppTry));
    }
}

/// Both Save actions read the same form. Only this path reads the typed key.
fn submit_save(app: &AppWindow, sender: &mpsc::UnboundedSender<Command>, state: &SharedState, consent: Option<String>) {
    cancel_api_check(app, state);
    {
        let guard = shared(state);
        // Before the saved configuration reaches the form, its fields are the
        // window's initial values, not the user's configuration.
        if !guard.form_loaded || guard.save_cancel.is_some() || guard.consent_url.is_some() {
            return;
        }
    }
    let (draft, issues) = window::draft(app, state);
    if !issues.is_empty() {
        window::refresh(app, state);
        return;
    }
    let key = if draft.api.key == KeyIntent::Replace {
        match ApiKey::new(&app.get_api_key_text()) {
            Ok(key) => Some(key),
            Err(error) => {
                app.set_api_key_format_error(true);
                window::refresh(app, state);
                app.set_api_key_error(error.to_string().as_str().into());
                return;
            }
        }
    } else {
        None
    };
    // Claim the UI slot before enqueueing. The engine still owns the atomic
    // check that no translation job overlaps the transaction.
    let cancel = CancellationToken::new();
    window::claim_save(app, state, cancel.clone());
    app.set_saving(true);
    if sender.send(Command::Save { draft, key, consent, cancel }).is_err() {
        shared(state).save_cancel = None;
        app.set_saving(false);
        window::show_save_failure(app, state, Msg::text(&Text::EngineHasStoppedReopenAppSave));
        window::refresh(app, state);
    }
}

/// The Browser and System pages: folders, browsers, clipboard.
fn wire_pages(app: &AppWindow, layout: &Layout, state: &SharedState) {
    let weak = app.as_weak();
    app.on_browser_changed({
        let (weak, layout) = (weak.clone(), layout.clone());
        move || {
            if let Some(app) = weak.upgrade() {
                window::show_browser(&app, &layout);
            }
        }
    });
    let report = {
        let (weak, state) = (weak.clone(), Arc::clone(state));
        move |result: Result<(), Msg>| {
            if let (Err(message), Some(app)) = (result, weak.upgrade()) {
                window::show_last_error(&app, &state, message);
            }
        }
    };
    app.on_open_extension_folder({
        let (weak, layout, report) = (weak.clone(), layout.clone(), report.clone());
        move || {
            let Some(app) = weak.upgrade() else { return };
            let target = window::browser(&app).extension(layout.root());
            // Firefox picks the manifest file: open the folder that holds it.
            let folder = if target.is_dir() { target } else { target.parent().map(std::path::Path::to_path_buf).unwrap_or(target) };
            report(os::open(&folder));
        }
    });
    app.on_copy_extension_folder({
        let (weak, layout, report) = (weak.clone(), layout.clone(), report.clone());
        move || {
            let Some(app) = weak.upgrade() else { return };
            report(os::copy(&window::browser(&app).extension(layout.root()).display().to_string()));
        }
    });
    app.on_open_extensions_page({
        let (weak, report) = (weak.clone(), report.clone());
        move || {
            let Some(app) = weak.upgrade() else { return };
            report(window::browser(&app).open_extensions_page());
        }
    });
    app.on_open_data_folder({
        let (layout, report) = (layout.clone(), report.clone());
        move || report(os::open(&layout.runtime()))
    });
    app.on_open_logs({
        let (layout, report) = (layout.clone(), report.clone());
        move || {
            let logs = layout.logs();
            report(std::fs::create_dir_all(&logs).map_err(|error| Msg::capture(|| error.to_string())).and_then(|()| os::open(&logs)));
        }
    });
    app.on_open_licences({
        let (layout, report) = (layout.clone(), report);
        move || report(os::open(&layout.root().join("THIRD_PARTY.md")))
    });
}

/// Closing during a Save would leave the configuration half restarted.
/// An accepted close cancels `closing` at once, before the window hides: from
/// then on the job queue refuses every image and cancels the accepted ones,
/// whatever the engine is still busy with before it reads `Quit`.
fn wire_close(app: &AppWindow, state: &SharedState, closing: &CancellationToken) {
    let weak = app.as_weak();
    app.window().on_close_requested({
        let state = Arc::clone(state);
        let closing = closing.clone();
        move || {
            if shared(&state).save_cancel.is_some() {
                if let Some(app) = weak.upgrade() {
                    window::show_headline(&app, Msg::text(&Text::SavingConfigurationCloseAppOnceDone));
                }
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                if let Some(app) = weak.upgrade() {
                    cancel_api_check(&app, &state);
                } else if let Some(cancel) = shared(&state).api_check.take() {
                    cancel.cancel();
                }
                closing.cancel();
                slint::CloseRequestResponse::HideWindow
            }
        }
    });
}

/// Terminates the process without running destructors so the OS keeps
/// `app.lock` held until every lingering thread is gone.
#[expect(clippy::exit, reason = "must exit without dropping the single-instance lock while a writer or engine thread may still run")]
fn exit_holding_lock(_instance: os::Instance) -> ! {
    std::process::exit(1)
}

/// Installs the app's log once this process holds the folder (so two apps
/// never write one file). `None` when it could not start: the System page
/// says so and the app runs without a log.
fn start_log(layout: &Layout) -> Option<applog::LogHandle> {
    let mut config = applog::LogConfig::new(layout.logs());
    config.enabled = !applog::is_off(&layout.runtime());
    let (logger, handle) = applog::Logger::new(config).ok()?;
    tracing::subscriber::set_global_default(logger).ok()?;
    tracing::info!(version = VERSION, "Manga Lens started");
    Some(handle)
}

/// Hệ thống → Nhật ký: the switch, Delete, and the failed line (polled; the
/// writer stops on its own after a write error). File work runs off the UI
/// thread. The returned timer must live as long as the window.
fn wire_log(app: &AppWindow, layout: &Layout, log: Option<&applog::LogHandle>) -> slint::Timer {
    let timer = slint::Timer::default();
    let Some(handle) = log.cloned() else {
        app.set_log_enabled(false);
        app.set_log_failed(true);
        return timer;
    };
    app.set_log_enabled(handle.enabled());
    app.set_log_failed(handle.failed());
    let weak = app.as_weak();
    // One switch for every click: each click records its choice, and the
    // latest choice is what any of the threads applies (clicks in quick
    // succession end in the last one, whatever order the threads finish in).
    let switch = Arc::new(applog::Switch::new(handle.clone(), layout.runtime()));
    app.on_log_enabled_changed({
        let (weak, switch) = (weak.clone(), Arc::clone(&switch));
        move |on| {
            switch.want(on);
            let (worker_weak, worker_switch) = (weak.clone(), Arc::clone(&switch));
            let spawned = std::thread::Builder::new().name("manga-lens-log-switch".to_owned()).spawn(move || {
                let result = worker_switch.apply();
                if let Ok(applied) = result {
                    tracing::info!(on = applied, "log switched");
                }
                // The window shows what is in force when it draws, so an
                // older thread posting late never shows a stale state.
                let shown = worker_weak.upgrade_in_event_loop(move |app| {
                    app.set_log_enabled(worker_switch.enabled());
                    match result {
                        Ok(_) => window::show_log_note(&app, Msg::empty()),
                        Err(error) => window::show_log_note(&app, Msg::capture(|| say(&Text::LogSwitchFailed { error: arg(&error) }))),
                    }
                });
                if shown.is_err() {
                    tracing::debug!("window closed; log switch result not shown");
                }
            });
            if let Err(error) = spawned
                && let Some(app) = weak.upgrade()
            {
                // The choice was not applied: no other thread may apply it later.
                switch.want(switch.enabled());
                app.set_log_enabled(switch.enabled());
                window::show_log_note(&app, Msg::capture(|| say(&Text::LogSwitchFailed { error: arg(&error) })));
            }
        }
    });
    app.on_delete_logs({
        let (weak, handle, logs) = (weak, handle.clone(), layout.logs());
        move || {
            let (weak, handle, logs) = (weak.clone(), handle.clone(), logs.clone());
            let note_weak = weak.clone();
            let spawned = std::thread::Builder::new().name("manga-lens-log-delete".to_owned()).spawn(move || {
                // The workers' logs are tried even when the app's could not be removed.
                let app_logs = handle.delete();
                let worker_logs = delete_worker_logs(&logs);
                let result = app_logs.and(worker_logs);
                let note = match result {
                    Ok(()) => Msg::text(&Text::LogDeleted),
                    Err(error) => Msg::capture(|| say(&Text::LogDeleteFailed { error: arg(&error) })),
                };
                if weak.upgrade_in_event_loop(move |app| window::show_log_note(&app, note)).is_err() {
                    tracing::debug!("window closed; log delete result not shown");
                }
            });
            if let Err(error) = spawned {
                tracing::warn!("log delete thread could not start");
                if let Some(app) = note_weak.upgrade() {
                    window::show_log_note(&app, Msg::capture(|| say(&Text::LogDeleteFailed { error: arg(&error) })));
                }
            }
        }
    });
    let weak = app.as_weak();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(5), move || {
        if let Some(app) = weak.upgrade() {
            app.set_log_failed(handle.failed());
        }
    });
    timer
}

/// Deletes the workers' own logs (`*.stderr.log`). A running worker's log is
/// opened with delete sharing (std default), so its name goes now and what it
/// still writes is gone when it closes; the worker starts a new log at its next
/// start. A file that cannot be deleted is an error, never a silent keep.
fn delete_worker_logs(logs: &std::path::Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(logs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    // Every worker log is tried; the first failure is reported so the note
    // never says "deleted" while a file is still there.
    let mut first_error = None;
    for entry in entries {
        let removed = entry.and_then(|entry| {
            let worker_log = entry.file_name().to_str().is_some_and(|name| name.ends_with(".stderr.log"));
            if !worker_log {
                return Ok(());
            }
            match std::fs::remove_file(entry.path()) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            }
        });
        if let Err(error) = removed {
            tracing::warn!(%error, "a worker log could not be deleted");
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Pre-lock, read-only lookup so a single-instance failure alert speaks the
/// user's language without writing or retaining a `Store` before the lock.
fn set_pre_lock_language(runtime: &std::path::Path) {
    let preferences_file = preferences::path_in(runtime);
    let interface = if preferences_file.exists() {
        Store::load(preferences_file).0.get().preferences.interface
    } else {
        view::interface_for_system(manga_lens_sys::ui_language())
    };
    i18n::set(i18n::Lang::from(interface));
}

/// Bounded shutdown of the preferences writer, engine, and store closing gate.
/// Drops `instance` only when every wait succeeded; otherwise exits holding it.
struct Shutdown {
    instance: os::Instance,
    log: Option<applog::LogHandle>,
    closing: CancellationToken,
    sender: mpsc::UnboundedSender<Command>,
    writer: Rc<preferences_writer::Writer>,
    pref_drain: preferences_writer::Drain,
    engine_done: std::sync::mpsc::Receiver<()>,
    engine: std::thread::JoinHandle<()>,
    store: Arc<Store>,
}

fn finish(shown: Result<(), slint::PlatformError>, shutdown: Shutdown) -> ExitCode {
    let Shutdown { instance, log, closing, sender, writer, pref_drain, engine_done, engine, store } = shutdown;
    let started = Instant::now();
    closing.cancel();
    send(&sender, Command::Quit);
    writer.close();
    let pref_result = pref_drain.wait(PREFERENCES_DRAIN);
    let remaining_engine = QUIT_TIMEOUT.saturating_sub(started.elapsed());
    let engine_ok = match engine_done.recv_timeout(remaining_engine) {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(%error, seconds = QUIT_TIMEOUT.as_secs(), "engine did not stop in time; exiting without it");
            false
        }
    };
    let store_timeout = QUIT_TIMEOUT.saturating_sub(started.elapsed()).max(STORE_CLOSE_MIN);
    let store_closed = store.close(store_timeout);
    if !pref_result.finished {
        tracing::error!("preferences writer did not finish in time; exiting holding the lock");
    }
    if !store_closed {
        tracing::error!("preferences store still had an in-flight write at exit; exiting holding the lock");
    }
    if !pref_result.finished || pref_result.unseen_refusals > 0 {
        os::alert(&say(&Text::SomePreferencesChangedRightBeforeClosing));
    }
    tracing::info!("Manga Lens closing");
    if let Some(log) = &log
        && !log.flush(LOG_FLUSH)
    {
        tracing::debug!("log not flushed in time at exit");
    }
    if !pref_result.finished || !engine_ok || !store_closed {
        exit_holding_lock(instance);
    }
    let stopped = engine.join();
    drop(instance);
    match (shown, stopped) {
        (Ok(()), Ok(())) => ExitCode::SUCCESS,
        (Err(error), _) => {
            os::alert(&say(&Text::WindowStoppedError { error: arg(&error) }));
            ExitCode::FAILURE
        }
        (_, Err(_)) => ExitCode::FAILURE,
    }
}

/// Starts the background preferences writer and hooks its refusal callback to
/// the UI event loop with acknowledgement tracking.
fn spawn_preferences_writer(
    app: &AppWindow,
    state: &SharedState,
    store: &Arc<Store>,
) -> std::io::Result<(Rc<preferences_writer::Writer>, preferences_writer::Drain)> {
    let (weak, state) = (app.as_weak(), Arc::clone(state));
    let (writer, drain) = preferences_writer::spawn_with_ack(Arc::clone(store), move |field, baseline, outcome| {
        let state = Arc::clone(&state);
        if weak
            .upgrade_in_event_loop(move |app| match outcome {
                Ok(snapshot) => preferences_writer::finish_edit(&app, &state, field, baseline, Ok(snapshot)),
                Err((message, ack)) => {
                    preferences_writer::finish_edit(&app, &state, field, baseline, Err(message));
                    ack.acknowledge();
                }
            })
            .is_err()
        {
            tracing::debug!("window closed; preferences outcome not shown");
        }
    })?;
    Ok((Rc::new(writer), drain))
}

fn main() -> ExitCode {
    let root = match locate() {
        Ok(root) => root,
        Err(message) => {
            os::alert(&message);
            return ExitCode::FAILURE;
        }
    };
    let layout = Layout::new(root);
    let runtime = layout.runtime();
    set_pre_lock_language(&runtime);
    // One app per folder, taken before anything is written: an Uninstall.exe
    // holding the lock is deleting this tree.
    let instance = match os::single_instance(&runtime) {
        Ok(instance) => instance,
        Err(error) => {
            os::alert(&error.message());
            return ExitCode::FAILURE;
        }
    };
    let log = start_log(&layout);
    let preferences_file = preferences::path_in(&runtime);
    let first_start = !preferences_file.exists();
    let (store, unreadable) = Store::open(&runtime);
    let store = Arc::new(store);
    // A first start speaks the language of Windows (default, stamp stays 0);
    // Bắt đầu then asks.
    if first_start {
        let interface = view::interface_for_system(manga_lens_sys::ui_language());
        if let Err(error) = store.init_interface(interface) {
            tracing::warn!(%error, "first-start interface language not kept");
        }
    }
    // Subscribe and read atomically before the window applies preferences or
    // any callback or browser can write to `store`, so no change is missed.
    let mut pref_changes = store.subscribe();
    let snapshot = *pref_changes.borrow_and_update();
    let preferences = snapshot.preferences;
    i18n::set(i18n::Lang::from(preferences.interface));
    let app = match AppWindow::new() {
        Ok(app) => app,
        Err(error) => {
            os::alert(&say(&Text::CouldNotOpenWindow { error: arg(&error) }));
            return ExitCode::FAILURE;
        }
    };
    let state: SharedState = SharedState::default();
    window::select_bundle(preferences.interface);
    window::init(&app, &layout, VERSION);
    let log_timer = wire_log(&app, &layout, log.as_ref());
    window::show_preferences(&app, &state, snapshot);
    window::show_machine(&app, &layout);
    window::show_guide(&app);
    if let Some(note) = unreadable {
        let file = preferences_file.file_name().and_then(std::ffi::OsStr::to_str).unwrap_or("preferences-v2.json");
        window::show_last_error(&app, &state, Msg::capture(|| note.message(file)));
    }
    let (writer, pref_drain) = match spawn_preferences_writer(&app, &state, &store) {
        Ok(pair) => pair,
        Err(error) => {
            os::alert(&say(&Text::CouldNotStartPreferencesWriterThread { error: arg(&error) }));
            return ExitCode::FAILURE;
        }
    };
    let (sender, commands) = mpsc::unbounded_channel();
    // Cancelled when the window accepts a close (and again when the event loop
    // ends): the engine's shutdown token and the job queue's closing state.
    let closing = CancellationToken::new();
    wire(&app, &layout, &sender, &state, Rc::clone(&writer), &closing);

    let (finished, engine_done) = std::sync::mpsc::channel::<()>();
    let engine = {
        let (layout, ui, state, store, closing) = (layout.clone(), Ui::new(&app), Arc::clone(&state), Arc::clone(&store), closing.clone());
        let watch = PreferencesWatch { changes: pref_changes, applied_interface: preferences.interface };
        std::thread::Builder::new().name("manga-lens-engine".to_owned()).spawn(move || {
            engine::run(layout, VERSION, engine::FromWindow { commands, closing }, ui, state, store, watch);
            if finished.send(()).is_err() {
                tracing::debug!("main thread no longer waits for the engine");
            }
        })
    };
    let engine = match engine {
        Ok(engine) => engine,
        Err(error) => {
            writer.close();
            let drained = pref_drain.wait(PREFERENCES_DRAIN);
            let closed = store.close(STORE_CLOSE_MIN);
            os::alert(&say(&Text::CouldNotStartEngine { error: arg(&error) }));
            if !drained.finished || !closed {
                exit_holding_lock(instance);
            }
            return ExitCode::FAILURE;
        }
    };
    let shown = app.run();
    drop(log_timer);
    finish(shown, Shutdown { instance, log, closing, sender, writer, pref_drain, engine_done, engine, store })
}
