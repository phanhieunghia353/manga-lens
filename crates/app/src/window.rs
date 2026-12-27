//! Reading and writing the Slint window. Runs on the UI thread only; the rules
//! behind every text live in [`crate::view`].

use std::cell::RefCell;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use manga_lens_core::text::{Text, arg, say};
use manga_lens_core::api_budget::Usage;
use manga_lens_core::api_config::{JsonFormat, KeyIntent, Mode, Provider};
use manga_lens_core::api_key::{ApiUrl, KeyError};
use manga_lens_core::gguf;
use manga_lens_core::i18n::Msg;
use manga_lens_core::paths::Layout;
use manga_lens_core::preferences::{self, Interface};
use manga_lens_core::save::{self, ConsentAsk, Row as CoreRow, StepState as CoreStep};
use manga_lens_core::settings::{Change, Changes, Device, Draft, Field, Issue, Settings, TranslatorOptions};
use manga_lens_core::workers::{Load, WorkerId};
use manga_lens_ui::{AppWindow, Choice, SaveStep, Segment, Stage, StageSetting, StageState, StepState, Tone};
use slint::{Model, ModelRc, SharedString, VecModel};
use tokio_util::sync::CancellationToken;

use crate::os::Browser;
use crate::preferences_writer::PreferenceField;
use crate::view::{self, Form};

/// A finished GGUF inspection whose UI update arrived while a Save owned the
/// form; applied on the UI thread once the Save ends.
#[derive(Debug)]
pub struct HeldGguf {
    /// Selected GGUF file path.
    pub path: std::path::PathBuf,
    /// Header inspection result, with the stamp of the bytes it read.
    pub result: Result<(gguf::Header, gguf::Stamp), gguf::GgufError>,
    /// [`Shared::latest_pick_id`] when this inspection started (`None`:
    /// untracked). A result for an older pick of the same file is dropped.
    pub pick: Option<u64>,
}

/// UI-side state of a default-model download before and during engine execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DownloadRequest {
    /// No download is requested or running.
    #[default]
    Idle,
    /// Download was requested on the UI thread (or is running in the engine).
    Pending,
    /// Download was requested and cancelled on the UI thread before the engine
    /// attached its cancellation token.
    Cancelling,
}

impl DownloadRequest {
    /// Whether a download is currently requested or running.
    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

/// A GGUF header read successfully, with the path and the [`gguf::Stamp`] of
/// the bytes it describes, so [`show_gguf`] draws it only for that file.
#[derive(Clone, Debug)]
pub struct Inspected {
    /// Path of the inspected GGUF file.
    pub path: std::path::PathBuf,
    /// Parsed header metadata.
    pub header: gguf::Header,
    /// Size and times of the bytes the header was read from.
    pub stamp: gguf::Stamp,
}

/// A desktop preferences write that failed and is not resolved yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreferenceError {
    /// The field the failed edit belonged to.
    pub field: PreferenceField,
    /// The refusal, in every language (drawn with the field's label).
    pub message: Msg,
    /// The store's `changedAt` stamp of the field when the edit was applied
    /// (0 for unstamped fields): a later commit of the field resolves it.
    pub baseline: u64,
}

/// Facts behind `download-text`, rendered by [`show_download`] and redrawn on
/// interface language switches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadLine {
    /// User clicked Download; the engine has not yet reported progress.
    Preparing,
    /// Active download progress or post-download SHA-256 verification.
    Progress {
        /// Display name of the model being downloaded.
        name: String,
        /// Bytes received so far.
        done: u64,
        /// Expected total bytes.
        total: u64,
    },
}

/// Recovery action offered alongside a status-strip alarm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Recovery {
    /// No recovery button.
    #[default]
    None,
    /// Retry starting the saved configuration.
    Retry,
    /// Restart after a worker exited unexpectedly.
    Restart,
}

impl Recovery {
    const fn code(self) -> i32 {
        match self {
            Self::None => 0,
            Self::Retry => 1,
            Self::Restart => 2,
        }
    }
}

/// Latest user-initiated GGUF selection, used to drop superseded inspection
/// results and to let a post-failure pick or download clear a Save failure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LatestPick {
    /// No user pick or download is currently pending inspection.
    #[default]
    None,
    /// A GGUF path picked by the user in the file dialog.
    Path(std::path::PathBuf),
    /// A default-model GGUF path resolved once a download starts; Discard does
    /// not invalidate it.
    Downloaded(std::path::PathBuf),
    /// The user clicked Download and the engine has not yet resolved the
    /// default model's target path: drop every older GGUF inspection result.
    Download,
}

/// What the UI thread and the engine both need to know.
#[derive(Default)]
#[expect(clippy::struct_excessive_bools, reason = "independent facts (stale file, Save failure, pick after it, form loaded) read and written separately; no state machine joins them")]
pub struct Shared {
    /// The saved configuration as a form draft; `None` before the first Save.
    pub saved: Option<Draft>,
    /// The GGUF of the form (the window shows only its name).
    pub gguf: Option<std::path::PathBuf>,
    /// Last GGUF header read by a pick or download.
    pub inspected: Option<Inspected>,
    /// The saved GGUF (the standby file in API mode too), written where
    /// [`Self::saved`] is written.
    pub saved_gguf: Option<gguf::Gguf>,
    /// Header of the saved GGUF read through a handle that matched its saved
    /// stamp (kept apart from `inspected`, so Discard draws it again).
    pub saved_header: Option<Inspected>,
    /// Unresolved desktop preference errors, at most one per field, newest last.
    pub preference_errors: Vec<PreferenceError>,
    /// [`Self::latest_pick_id`] when the saved GGUF was last committed: an
    /// inspection of an earlier pick cannot prove the saved file changed.
    pub saved_at_pick: u64,
    /// Live stage captions reported by the engine.
    pub captions: Captions,
    /// Facts behind `download-text`.
    pub download_line: Option<DownloadLine>,
    /// Newest preferences snapshot handed to the window, with its store
    /// revision: an older one is never recorded or drawn.
    pub shown_preferences: preferences::Shared,
    /// Window preference edits sent to the writer whose outcome has not come
    /// back yet. While non-zero, [`show_preferences`] records but does not draw.
    pub pending_edits: usize,
    /// [`show_saved`] has put the saved configuration into the form at least
    /// once: Save and Discard wait for it.
    pub form_loaded: bool,
    /// The saved GGUF changed on disk: a Save must check it again.
    pub stale_gguf: bool,
    /// Images queued or being translated.
    pub pending: usize,
    /// The window reserves the Save slot and exposes its cancellation in one step.
    pub save_cancel: Option<CancellationToken>,
    /// Canonical destination that the current dialog asks the user to approve.
    pub consent_url: Option<String>,
    /// The running connection check; cancelled by edits, Save and quit.
    pub api_check: Option<CancellationToken>,
    pub download_cancel: Option<CancellationToken>,
    /// UI-side download request state; blocks opening the GGUF picker immediately
    /// after clicking Download and records an early Cancel before the engine sets
    /// [`Self::download_cancel`].
    pub download_request: DownloadRequest,
    /// The port the extension API listens on, once open.
    pub api_port: Option<u16>,
    /// Newest GGUF inspection result held back while a Save or consent dialog owns the form.
    pub held_gguf: Option<HeldGguf>,
    /// The saved GGUF's header that arrived while a Save or consent dialog
    /// owned the form, drawn when the form is given back
    /// ([`apply_held_saved_header`]) if it is still the saved file.
    pub held_saved_header: Option<(gguf::Gguf, gguf::Header)>,
    /// Whether the window is currently showing a Save failure (kept in step
    /// with `save-failed` via [`show_save_failure`], [`clear_save_failure`],
    /// and [`show_non_save_failure`]), so a late `NotSaving` GGUF inspection
    /// cannot erase the Save's failure text, step list, or backend field issues.
    pub save_failed: bool,
    /// Whether [`Self::latest_pick`] was made after the Save failure currently
    /// on screen.
    pub pick_after_failure: bool,
    /// Latest user-initiated GGUF selection (set via [`set_latest_pick`],
    /// [`try_begin_download`], and [`resolve_download_pick`]).
    pub latest_pick: LatestPick,
    /// Grows with every change of [`Self::latest_pick`]: a path alone cannot
    /// tell a new pick of the same file from the older one still inspecting.
    pub latest_pick_id: u64,
    /// Save progress rows currently shown in the window.
    pub save_rows: Vec<(SaveRow, Option<CoreStep>)>,
}

pub type SharedState = Arc<Mutex<Shared>>;

/// Plain bookkeeping, each update complete in one statement: a panic elsewhere
/// cannot leave it half-written.
pub fn shared(state: &SharedState) -> MutexGuard<'_, Shared> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Records the user's latest GGUF choice on the UI thread.
/// Returns the new pick's id, which travels with the inspection command.
pub fn set_latest_pick(state: &SharedState, pick: LatestPick) -> u64 {
    let mut guard = shared(state);
    guard.latest_pick = pick;
    guard.latest_pick_id = guard.latest_pick_id.wrapping_add(1);
    guard.pick_after_failure = true;
    guard.latest_pick_id
}

/// The pick an inspection starting now belongs to (see [`HeldGguf::pick`]).
#[must_use]
pub fn current_pick(state: &SharedState) -> u64 {
    shared(state).latest_pick_id
}

/// Binds a pending [`LatestPick::Download`] to its resolved target path once
/// the engine reads the lock file; does nothing if a newer user action already
/// replaced `Download`.
pub fn resolve_download_pick(state: &SharedState, target: std::path::PathBuf) {
    let mut guard = shared(state);
    if guard.latest_pick == LatestPick::Download {
        guard.latest_pick = LatestPick::Downloaded(target);
        guard.latest_pick_id = guard.latest_pick_id.wrapping_add(1);
        guard.pick_after_failure = true;
    }
}

/// Whether the user may open or apply a manual GGUF file pick right now.
#[must_use]
pub fn pick_gguf_allowed(app: &AppWindow, state: &SharedState) -> bool {
    if app.get_saving() || app.get_consent_open() || app.get_downloading() {
        return false;
    }
    let guard = shared(state);
    guard.save_cancel.is_none() && !guard.download_request.is_active() && guard.download_cancel.is_none()
}

/// Claims the UI download slot synchronously when the user clicks Download,
/// immediately hiding the GGUF picker and download button until the engine
/// takes over. Returns `false` if a Save, consent dialog, or download is active.
#[must_use]
pub fn try_begin_download(app: &AppWindow, state: &SharedState) -> bool {
    if app.get_saving() || app.get_consent_open() || app.get_downloading() {
        return false;
    }
    {
        let mut guard = shared(state);
        if guard.save_cancel.is_some() || guard.download_request.is_active() || guard.download_cancel.is_some() {
            return false;
        }
        guard.download_request = DownloadRequest::Pending;
        guard.latest_pick = LatestPick::Download;
        guard.latest_pick_id = guard.latest_pick_id.wrapping_add(1);
        guard.pick_after_failure = true;
        guard.download_line = Some(DownloadLine::Preparing);
    }
    app.set_downloading(true);
    show_download(app, state);
    show_guide(app);
    true
}

/// Cancels a running download, or records an early Cancel if the engine has not
/// yet attached its cancellation token.
pub fn cancel_download_ui(state: &SharedState) {
    let mut guard = shared(state);
    if let Some(cancel) = &guard.download_cancel {
        cancel.cancel();
    } else if guard.download_request == DownloadRequest::Pending {
        guard.download_request = DownloadRequest::Cancelling;
    }
}

/// Releases the UI download state after a download finishes or is refused.
pub fn clear_download_ui(app: &AppWindow, state: &SharedState) {
    {
        let mut guard = shared(state);
        guard.download_request = DownloadRequest::Idle;
        guard.download_line = None;
    }
    app.set_downloading(false);
    show_download(app, state);
    show_guide(app);
}

/// Single writer of `download-text` in production code, rendered from
/// [`Shared::download_line`] in the current interface language.
pub fn show_download(app: &AppWindow, state: &SharedState) {
    let line = shared(state).download_line.clone();
    let rendered = match line {
        None => String::new(),
        Some(DownloadLine::Preparing) => say(&Text::PreparingDownload),
        Some(DownloadLine::Progress { name, done, total }) => view::download_text(&name, done, total),
    };
    app.set_download_text(text(&rendered));
}

/// Single writer of `gguf-name` and `gguf-detail` in production code.
/// The detail line is non-empty only when [`Shared::inspected`] matches [`Shared::gguf`].
pub fn show_gguf(app: &AppWindow, state: &SharedState) {
    let (name, detail) = {
        let guard = shared(state);
        guard.gguf.as_deref().map_or_else(Default::default, |path| {
            let header = [guard.inspected.as_ref(), guard.saved_header.as_ref()].into_iter().flatten().find(|candidate| drawable(&guard, candidate, path)).map(|candidate| &candidate.header);
            view::gguf_text(path, header)
        })
    };
    app.set_gguf_name(text(&name));
    app.set_gguf_detail(text(&detail));
}

/// A header is drawn only for the form's file and, when that file is the
/// saved GGUF, only if it was read from the saved bytes and the file is not
/// known to have changed since.
fn drawable(guard: &Shared, candidate: &Inspected, path: &std::path::Path) -> bool {
    if candidate.path != path {
        return false;
    }
    match guard.saved_gguf.as_ref().filter(|saved| saved.path == path) {
        Some(saved) => !guard.stale_gguf && candidate.stamp == saved.stamp,
        None => true,
    }
}

/// Whether an inspection error proves the file at that path changed or cannot
/// be used: the saved file passed every check when it was saved, so any
/// content error means other bytes are there now. A transient read failure
/// or a cancel proves nothing.
fn proves_unusable(error: &gguf::GgufError) -> bool {
    match error {
        gguf::GgufError::Io(_) => gguf::means_changed(error),
        gguf::GgufError::Cancelled => false,
        gguf::GgufError::NotGgufFile
        | gguf::GgufError::Version
        | gguf::GgufError::Truncated
        | gguf::GgufError::Invalid(_)
        | gguf::GgufError::Split
        | gguf::GgufError::Template
        | gguf::GgufError::Context
        | gguf::GgufError::Changed => true,
    }
}

/// Whether an inspection started after the saved GGUF was last committed: only
/// such a read can prove the saved file changed since (an older pick may have
/// read the bytes the Save then replaced).
fn read_after_commit(guard: &Shared, pick: Option<u64>) -> bool {
    pick.is_some_and(|pick| pick > guard.saved_at_pick)
}

/// Clears `inspected` and `saved_header` when they describe `path`.
fn forget_headers_of(guard: &mut Shared, path: &std::path::Path) {
    if guard.inspected.as_ref().is_some_and(|inspected| inspected.path == path) {
        guard.inspected = None;
    }
    if guard.saved_header.as_ref().is_some_and(|header| header.path == path) {
        guard.saved_header = None;
    }
}

/// Records the header of the saved GGUF read at startup or after a Save
/// and redraws the GGUF line. Applied only while it still describes the
/// saved file: the form is loaded, no Save owns it, the saved GGUF is this
/// exact file (path and stamp) and is not known to have changed. Touches
/// nothing but [`Shared::saved_header`].
pub fn apply_saved_header(app: &AppWindow, state: &SharedState, saved: gguf::Gguf, header: gguf::Header) {
    {
        let mut guard = shared(state);
        if !guard.form_loaded || guard.stale_gguf || guard.saved_gguf.as_ref() != Some(&saved) {
            return;
        }
        // A Save or consent dialog owns the form: keep it for the moment the
        // form is given back, never drop it (nothing else reads it again).
        if guard.save_cancel.is_some() || guard.consent_url.is_some() {
            guard.held_saved_header = Some((saved, header));
            return;
        }
        guard.saved_header = Some(Inspected { path: saved.path, header, stamp: saved.stamp });
    }
    show_gguf(app, state);
}

/// Draws a saved GGUF header held while the form was owned, once the form is
/// free again; [`apply_saved_header`] checks it is still the saved file.
pub fn apply_held_saved_header(app: &AppWindow, state: &SharedState) {
    let held = {
        let mut guard = shared(state);
        if guard.save_cancel.is_some() || guard.consent_url.is_some() {
            return;
        }
        guard.held_saved_header.take()
    };
    if let Some((saved, header)) = held {
        apply_saved_header(app, state, saved, header);
    }
}

/// Gives the form to a new Save: the slot, no Save failure, no steps, and the
/// form's own validation in place of the field errors a previous failed Save
/// left (a retry without an edit never shows them again).
pub fn claim_save(app: &AppWindow, state: &SharedState, cancel: CancellationToken) {
    refresh(app, state);
    shared(state).save_cancel = Some(cancel);
    clear_save_failure(app, state);
    show_steps(app, state, &[]);
}

/// Shows a Save failure message in the form and records [`Shared::save_failed`]
/// when the message is non-empty so held/late GGUF inspections preserve it.
pub fn show_save_failure(app: &AppWindow, state: &SharedState, message: Msg) {
    let failed = !message.is_empty();
    {
        let mut guard = shared(state);
        guard.save_failed = failed;
        if failed {
            guard.pick_after_failure = false;
        }
    }
    app.set_save_failed(failed);
    app.set_save_failure(text(message.get()));
    keep(|kept| kept.save_failure = message);
}

/// Clears `save-failure`, `save-failed`, and [`Shared::save_failed`] together.
pub fn clear_save_failure(app: &AppWindow, state: &SharedState) {
    shared(state).save_failed = false;
    app.set_save_failed(false);
    app.set_save_failure(SharedString::default());
    keep(|kept| kept.save_failure = Msg::empty());
}

/// Shows a non-Save message (such as a GGUF file or download error) in
/// `save-failure` and clears [`Shared::save_failed`] / `save-failed`.
pub fn show_non_save_failure(app: &AppWindow, state: &SharedState, message: Msg) {
    shared(state).save_failed = false;
    app.set_save_failed(false);
    app.set_save_failure(text(message.get()));
    keep(|kept| kept.save_failure = message);
}

/// Messages the window keeps on screen, kept as data so an interface language
/// change draws them again in the new language ([`redraw_messages`]). Only the
/// UI thread reads or writes them: every writer of these properties is a
/// function of this module, called on that thread.
#[derive(Default)]
struct Kept {
    headline: Msg,
    last_error: Msg,
    save_failure: Msg,
    api_check: Msg,
    log_note: Msg,
    key_unreadable: Msg,
    /// The token line is drawn from these counts in the language of the moment.
    api_usage: Option<Usage>,
    /// Field errors a failed Save left beside the fields, until the next edit.
    save_issues: Option<SaveIssues>,
    /// The API translator chip's caption while it is shown (the stage
    /// captions are emptied while a Save reloads, the chip is not).
    api_chip: Option<Msg>,
}

/// The field errors of a failed Save, and whether a GGUF applied afterwards
/// replaced the GGUF fields with the form's own errors ([`FieldIssues::GgufOnly`]).
struct SaveIssues {
    issues: Vec<Issue>,
    gguf_recomputed: bool,
}

thread_local! {
    static KEPT: RefCell<Kept> = RefCell::new(Kept::default());
}

fn keep(change: impl FnOnce(&mut Kept)) {
    KEPT.with(|kept| change(&mut kept.borrow_mut()));
}

/// The status strip line. Leaves the error look and the recovery button as
/// they are (an alarm sets them: [`alarm`]).
pub fn show_headline(app: &AppWindow, message: Msg) {
    app.set_headline(text(message.get()));
    keep(|kept| kept.headline = message);
}

/// The last problem, shown on the System page.
pub fn show_last_error(app: &AppWindow, _state: &SharedState, message: Msg) {
    app.set_last_error(text(message.get()));
    keep(|kept| kept.last_error = message);
}

/// The note under Nhật ký (log) after turning it on or off or deleting it.
pub fn show_log_note(app: &AppWindow, message: Msg) {
    app.set_log_note(text(message.get()));
    keep(|kept| kept.log_note = message);
}

/// Why the saved API key cannot be used ("could not be read", "made on another
/// computer"); empty when it can.
pub fn show_key_unreadable(app: &AppWindow, message: Msg) {
    app.set_api_key_unreadable(text(message.get()));
    keep(|kept| kept.key_unreadable = message);
}

/// The answer of the API connection check (`state`: the check's state code).
pub fn show_api_check(app: &AppWindow, state: i32, message: Msg) {
    app.set_api_check_state(state);
    app.set_api_check_message(text(message.get()));
    keep(|kept| kept.api_check = message);
}

/// Draws every kept message again in the current language: the status
/// strip, the last error, the Save failure and its step rows, the API check
/// answer and the preference errors.
pub fn redraw_messages(app: &AppWindow, state: &SharedState) {
    KEPT.with(|kept| {
        let kept = kept.borrow();
        if !kept.headline.is_empty() {
            app.set_headline(text(kept.headline.get()));
        }
        app.set_last_error(text(kept.last_error.get()));
        app.set_save_failure(text(kept.save_failure.get()));
        app.set_api_check_message(text(kept.api_check.get()));
        app.set_log_note(text(kept.log_note.get()));
        app.set_api_key_unreadable(text(kept.key_unreadable.get()));
        if let Some(usage) = kept.api_usage {
            draw_api_usage(app, usage);
        }
    });
    let rows = shared(state).save_rows.clone();
    draw_steps(app, &rows);
    show_preference_errors(app, state);
}

/// Context in which a finished GGUF inspection is applied on the UI thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterSave {
    /// Arrived outside a Save (normal pick/download completion).
    NotSaving,
    /// Drained after a Save ended without leaving a Save failure on screen.
    Ok,
    /// Drained right after a Save left a failure message or failed step list on
    /// screen: preserve the Save's failure text, step list, and backend field issues.
    Failed,
}

/// Checks whether a finished inspection for `path` / `pick` is still current
/// against [`Shared::latest_pick`] and [`Shared::latest_pick_id`]. Returns
/// `None` when superseded (drop), or `Some(is_latest_pick)`.
fn match_latest_pick(guard: &Shared, path: &std::path::Path, pick: Option<u64>) -> Option<bool> {
    if pick.is_some_and(|id| id != guard.latest_pick_id) {
        return None;
    }
    match &guard.latest_pick {
        LatestPick::None => Some(false),
        LatestPick::Download => None,
        LatestPick::Path(latest) | LatestPick::Downloaded(latest) if latest != path => None,
        LatestPick::Path(_) | LatestPick::Downloaded(_) => Some(true),
    }
}

/// Applies a finished GGUF inspection on the UI thread, or holds it in
/// [`Shared::held_gguf`] (newest wins) while a Save or consent dialog owns the form.
pub fn apply_or_hold_gguf(app: &AppWindow, state: &SharedState, inspection: HeldGguf, context: AfterSave) {
    let HeldGguf { path, result, pick } = inspection;
    match result {
        Ok((header, stamp)) => {
            let context_length = header.context_length;
            let (changed_saved, changed_form, preserve_failure) = {
                let mut guard = shared(state);
                let Some(is_latest_pick) = match_latest_pick(&guard, &path, pick) else {
                    return;
                };
                if guard.save_cancel.is_some() || guard.consent_url.is_some() {
                    guard.held_gguf = Some(HeldGguf { path, result: Ok((header, stamp)), pick });
                    return;
                }
                // Other bytes at the saved path, read after the last commit: the saved file changed.
                if read_after_commit(&guard, pick) && guard.saved_gguf.as_ref().is_some_and(|saved| saved.path == path && saved.stamp != stamp) {
                    guard.stale_gguf = true;
                }
                let changed_saved = guard.saved.as_ref().and_then(|s| s.gguf.as_ref()) != Some(&path);
                let changed_form = guard.gguf.as_ref() != Some(&path);
                let answers_failure = is_latest_pick && guard.pick_after_failure;
                guard.gguf = Some(path.clone());
                guard.inspected = Some(Inspected { path, header, stamp });
                if is_latest_pick {
                    guard.latest_pick = LatestPick::None;
                    guard.pick_after_failure = false;
                }
                let preserve = context == AfterSave::Failed || (context == AfterSave::NotSaving && guard.save_failed && !answers_failure);
                (changed_saved, changed_form, preserve)
            };
            // A usable file answers an earlier "cannot use this file" message,
            // but must never wipe a Save failure, its failed step list, or its
            // backend field issues.
            if !preserve_failure {
                clear_save_failure(app, state);
            }
            show_gguf(app, state);
            // Model defaults for a newly chosen file only: the file already in
            // the form keeps the limits the user typed.
            if changed_saved && changed_form {
                let device = view::DEVICES.get(usize::try_from(app.get_translator().device).unwrap_or(0)).copied().unwrap_or(Device::Auto);
                let options = TranslatorOptions::for_model(device, context_length);
                app.set_context_size(text(&options.context_size.to_string()));
                app.set_max_tokens(text(&options.max_tokens.to_string()));
            }
            let field_issues = if preserve_failure {
                if changed_saved || changed_form { FieldIssues::GgufOnly } else { FieldIssues::Keep }
            } else {
                FieldIssues::All
            };
            refresh_form(app, state, field_issues);
        }
        Err(error) => {
            let (preserve_failure, marked_stale) = {
                let mut guard = shared(state);
                let Some(is_latest_pick) = match_latest_pick(&guard, &path, pick) else {
                    return;
                };
                if guard.save_cancel.is_some() || guard.consent_url.is_some() {
                    guard.held_gguf = Some(HeldGguf { path, result: Err(error), pick });
                    return;
                }
                // The saved file is gone or no longer a usable GGUF.
                let marked_stale = read_after_commit(&guard, pick) && guard.saved_gguf.as_ref().is_some_and(|saved| saved.path == path) && proves_unusable(&error);
                if marked_stale {
                    guard.stale_gguf = true;
                    forget_headers_of(&mut guard, &path);
                }
                let answers_failure = is_latest_pick && guard.pick_after_failure;
                if is_latest_pick {
                    guard.latest_pick = LatestPick::None;
                    guard.pick_after_failure = false;
                }
                (context == AfterSave::Failed || (context == AfterSave::NotSaving && guard.save_failed && !answers_failure), marked_stale)
            };
            // Keep the Save's failure text when draining after a failed Save;
            // the form still shows the previous file.
            if !preserve_failure {
                let message = Msg::capture(|| say(&Text::FileCannotUsed { error: arg(&error) }));
                show_non_save_failure(app, state, message);
            }
            if marked_stale {
                show_gguf(app, state);
                refresh_form(app, state, FieldIssues::Keep);
            }
        }
    }
}

/// Drains [`Shared::held_gguf`] once neither a Save nor the consent dialog owns
/// the form.
pub fn release_form(app: &AppWindow, state: &SharedState) {
    let next = {
        let mut guard = shared(state);
        if guard.save_cancel.is_some() || guard.consent_url.is_some() {
            None
        } else {
            guard.held_gguf.take().map(|held| (held, if guard.save_failed { AfterSave::Failed } else { AfterSave::Ok }))
        }
    };
    if let Some((held, after)) = next {
        apply_or_hold_gguf(app, state, held, after);
    }
    apply_held_saved_header(app, state);
}

fn text(value: &str) -> SharedString {
    SharedString::from(value)
}

fn list<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn devices(gpu: bool) -> ModelRc<Segment> {
    list(vec![
        Segment { label: text(&say(&Text::Automatic)), enabled: true },
        Segment { label: text("CPU"), enabled: true },
        Segment { label: text("GPU"), enabled: gpu },
    ])
}

/// The catalogs and device controls, in the interface language.
fn catalogs(app: &AppWindow) {
    app.set_api_providers(list(Provider::ALL.into_iter().map(|provider| {
        let title = match provider {
            Provider::Ollama => say(&Text::OllamaLocal),
            Provider::LmStudio => say(&Text::LmStudioLocal),
            Provider::Custom => say(&Text::Custom),
            _ => provider.name(),
        };
        Choice { title: text(&title), caption: SharedString::default(), enabled: true }
    }).collect()));
    app.set_detector_options(list(vec![
        Choice { title: text("PP-OCRv6 small"), caption: text(&say(&Text::DefaultFindsSmallTextSoundEffects)), enabled: true },
        Choice { title: text("CTD"), caption: text(&say(&Text::OneEarlierVersionsCpuOnly)), enabled: true },
    ]));
    app.set_ocr_options(list(vec![
        Choice { title: text("NAR R16"), caption: text(&say(&Text::DefaultMostAccurateWeightsNon)), enabled: true },
        Choice { title: text("CharSpot small"), caption: text(&say(&Text::FastLightSuitsCpuWeightsNon)), enabled: true },
        Choice { title: text("Manga OCR"), caption: text(&say(&Text::DefaultEarlierVersionsCpuOnly)), enabled: true },
    ]));
    app.set_translator_devices(devices(true));
    app.set_detector_devices(devices(true));
    app.set_ocr_devices(devices(true));
    app.set_restorer_devices(devices(true));
}

/// Everything that does not change while the app runs.
pub fn init(app: &AppWindow, layout: &Layout, version: &str) {
    catalogs(app);
    let stages = view::strip().into_iter().map(|name| Stage { name: text(&name), state: StageState::Off, detail: text(&view::load_detail(Load::Off)) }).collect();
    app.set_stages(list(stages));
    show_headline(app, Msg::text(&Text::Starting));
    app.set_browsers(list(Browser::ALL.iter().map(|browser| Segment { label: text(browser.name()), enabled: true }).collect()));
    app.set_browser(0);
    show_browser(app, layout);
    app.set_api_address(text(&say(&Text::OpeningConnectionPort)));
    app.set_queue_text(text(&view::queue_text(0)));
    app.set_data_folder(text(&layout.runtime().display().to_string()));
    app.set_version(text(version));
    app.set_save_steps(list(Vec::new()));
}

/// The Ngôn ngữ và giao diện page for a preferences snapshot. A snapshot
/// older than the one recorded in [`Shared::shown_preferences`] is ignored;
/// a newer or equal one is recorded and drawn once no edit of the window is
/// pending. Light or dark follows `theme-mode`, which is bound to
/// the theme of the whole window.
pub fn show_preferences(app: &AppWindow, state: &SharedState, snapshot: preferences::Shared) {
    let pending = {
        let mut guard = shared(state);
        // Engine posts and writer completions reach this thread in any order.
        if snapshot.revision < guard.shown_preferences.revision {
            return;
        }
        guard.shown_preferences = snapshot;
        // A newer commit of a stamped field resolves its error, even while
        // an edit is still on its way.
        guard.preference_errors.retain(|entry| !resolved_by(entry, &snapshot));
        guard.pending_edits
    };
    show_preference_errors(app, state);
    let preferences = snapshot.preferences;
    // A choice the user made is still on its way to the store: keep it on
    // screen. The last edit's outcome draws `shown_preferences` (see
    // `preferences_writer::finish_edit`).
    if pending > 0 {
        return;
    }
    let source = view::source_choices();
    let target = view::target_choices(preferences.source);
    let choices = |items: &[view::LanguageChoice]| list(items.iter().map(|item| Choice { title: text(&item.name), caption: text(&item.caption), enabled: item.enabled }).collect());
    app.set_source_options(choices(&source));
    app.set_source_language(view::choice_index(&source, preferences.source));
    app.set_target_options(choices(&target));
    app.set_target_language(view::choice_index(&target, preferences.target));
    app.set_ui_language(view::interface_index(preferences.interface));
    app.set_theme_mode(view::theme_index(preferences.theme));
    // Bắt đầu covers the window until closed; opened again, it starts over.
    if !preferences.guide_closed && !app.get_guide_open() {
        app.set_guide_step(0);
    }
    app.set_guide_open(!preferences.guide_closed);
    app.set_guide_translated(preferences.translated_once);
}

/// Whether `snapshot` — any snapshot, possibly older than the baseline —
/// shows a commit of `entry`'s stamped field newer than its baseline. A commit
/// made after the clock moved back below the baseline is not recognised here;
/// the field's next own successful edit resolves it ([`resolved_by_own_edit`]).
#[must_use]
pub fn resolved_by(entry: &PreferenceError, snapshot: &preferences::Shared) -> bool {
    entry.field.is_stamped() && entry.field.stamp(snapshot) > entry.baseline
}

/// Whether `snapshot`, returned by a later edit of `entry`'s field (the writer
/// runs desktop edits in order), shows that the field was committed since:
/// its stamp moved (`!=`, not `>`: a stamp from a clock that was ahead is
/// reset when the clock moves back; an older click dropped by the store leaves
/// it unchanged).
#[must_use]
pub fn resolved_by_own_edit(entry: &PreferenceError, snapshot: &preferences::Shared) -> bool {
    let stamp = entry.field.stamp(snapshot);
    entry.field.is_stamped() && stamp > 0 && stamp != entry.baseline
}

/// Draws the unresolved preference errors (D): the Language page shows the
/// newest of the translation languages, the interface language and light/dark
/// with the field's label in the current language; step 1 of Bắt đầu shows
/// the interface language error; its footer shows the guide's own error.
pub fn show_preference_errors(app: &AppWindow, state: &SharedState) {
    let (page, interface, guide) = {
        let guard = shared(state);
        let message_of = |field: PreferenceField| guard.preference_errors.iter().find(|entry| entry.field == field).map(|entry| entry.message.get().to_owned()).unwrap_or_default();
        let page = guard.preference_errors.iter().rev().find(|entry| entry.field != PreferenceField::Guide).map(|entry| {
            let label = match entry.field {
                PreferenceField::Languages => say(&Text::TranslationLanguages),
                PreferenceField::Interface => say(&Text::InterfaceLanguage),
                PreferenceField::Theme | PreferenceField::Guide => say(&Text::LightDark),
            };
            format!("{label}: {}", entry.message.get())
        });
        (page.unwrap_or_default(), message_of(PreferenceField::Interface), message_of(PreferenceField::Guide))
    };
    app.set_preferences_error(text(&page));
    app.set_guide_language_error(text(&interface));
    app.set_guide_error(text(&guide));
}

/// Step 1 of Bắt đầu, from what the window shows now. Called after anything
/// that changes the model rows, the Save bar or the status strip.
pub fn show_guide(app: &AppWindow) {
    let gguf = app.get_gguf_name();
    let failure = if app.get_save_failure().is_empty() && app.get_headline_is_error() { app.get_headline() } else { app.get_save_failure() };
    let loads = loads(app);
    let model = view::guide_model(&view::GuideInput {
        translator: if app.get_translator_mode() == 1 {
            view::GuideTranslator::Api { running: app.get_api_running() }
        } else {
            view::GuideTranslator::Local(gguf.as_str())
        },
        downloading: app.get_downloading(),
        unsaved: app.get_changes() > 0,
        saving: app.get_saving(),
        failure: failure.as_str(),
        loads: &loads,
    });
    app.set_guide_model_caption(text(&model.caption));
    app.set_guide_model_tone(match model.tone {
        view::GuideTone::Normal => Tone::Normal,
        view::GuideTone::Caution => Tone::Caution,
        view::GuideTone::Alarm => Tone::Alarm,
    });
    app.set_guide_model_done(model.done);
}

/// The measured facts shown before the default download: where it goes, the
/// room on that drive, this computer's memory and GPUs.
pub fn show_machine(app: &AppWindow, layout: &Layout) {
    let folder = layout.runtime().join("models");
    match manga_lens_core::download::default_model(layout) {
        Ok(pinned) => {
            // The folder may not exist yet: its drive is what counts.
            let probe = folder.ancestors().find(|path| path.exists()).unwrap_or(&folder);
            let (line, short) = view::guide_disk(&folder, manga_lens_sys::disk_free(probe), pinned.bytes);
            app.set_guide_disk(text(&line));
            app.set_guide_disk_short(short);
        }
        Err(error) => {
            app.set_guide_disk(text(&error.to_string()));
            app.set_guide_disk_short(true);
        }
    }
    app.set_guide_machine(text(&view::guide_machine(manga_lens_sys::memory_total(), &manga_lens_sys::gpus())));
}

/// Selects the window's Slint translation bundle without touching the
/// process-wide `i18n` flag. Called once at startup after `main` sets `i18n`,
/// and from engine-posted relabel closures so no UI closure can flip `i18n`
/// back after a newer language change.
pub fn select_bundle(interface: Interface) {
    if let Err(error) = slint::select_bundled_translation(interface.bundle()) {
        tracing::warn!(%error, "bundled window translation not selected");
    }
}

/// Redraws the derived labels after the selected interface has been applied.
/// The model captions come from the engine,
/// which sends them again too.
pub fn relabel(app: &AppWindow, layout: &Layout, state: &SharedState, preferences: preferences::Shared) {
    catalogs(app);
    let stages = app.get_stages();
    for (index, name) in view::strip().into_iter().enumerate() {
        if let Some(mut stage) = stages.row_data(index) {
            stage.name = text(&name);
            stage.detail = text(&view::load_detail(load_of(stage.state)));
            stages.set_row_data(index, stage);
        }
    }
    // The strip names above replaced the API translator chip: put it back
    // from its own caption.
    if let Some(caption) = KEPT.with(|kept| kept.borrow().api_chip.clone()) {
        show_api_translator_chip(app, Some(&caption));
    }
    show_browser(app, layout);
    show_machine(app, layout);
    // A connection check in flight goes on: its result is a `Msg` and is drawn
    // in the language of the moment, and a finished one is redrawn below.
    let (port, pending, has_settings, save_rows) = {
        let shared = shared(state);
        (shared.api_port, shared.pending, shared.saved.is_some(), shared.save_rows.clone())
    };
    app.set_api_address(text(&view::api_address(port)));
    app.set_queue_text(text(&view::queue_text(pending)));
    show_preferences(app, state, preferences);
    show_download(app, state);
    // Every kept message (status strip, last error, Save failure and rows, API
    // check, preference errors) in the new language.
    redraw_messages(app, state);
    draw_steps(app, &save_rows);
    if !app.get_saving() {
        settle_headline(app, has_settings);
    }
    // A language change is not an edit: the field errors of a failed Save stay,
    // drawn in the new language; without any, every field is recomputed.
    if redraw_save_issues(app, state) {
        refresh_form(app, state, FieldIssues::Keep);
    } else {
        refresh(app, state);
    }
}

/// The install steps and folder of the chosen browser.
pub fn show_browser(app: &AppWindow, layout: &Layout) {
    let browser = usize::try_from(app.get_browser()).ok().and_then(|index| Browser::ALL.get(index).copied()).unwrap_or(Browser::Chrome);
    app.set_install_steps(list(browser.steps().iter().map(|step| text(step)).collect()));
    app.set_extension_folder(text(&browser.extension(layout.root()).display().to_string()));
}

#[must_use]
pub fn browser(app: &AppWindow) -> Browser {
    usize::try_from(app.get_browser()).ok().and_then(|index| Browser::ALL.get(index).copied()).unwrap_or(Browser::Chrome)
}

fn read_form(app: &AppWindow) -> Form {
    let (translator, detector, ocr) = (app.get_translator(), app.get_detector(), app.get_ocr());
    Form {
        translator_device: translator.device,
        detector: detector.choice,
        detector_device: detector.device,
        ocr: ocr.choice,
        ocr_device: ocr.device,
        restoration: app.get_restoration(),
        restorer_device: app.get_restorer_device(),
        context_size: app.get_context_size().to_string(),
        max_tokens: app.get_max_tokens().to_string(),
        temperature: app.get_temperature().to_string(),
        translator_mode: app.get_translator_mode(),
        api_provider: app.get_api_provider(),
        api_url: app.get_api_url().to_string(),
        api_model: app.get_api_model().to_string(),
        api_max_tokens: app.get_api_max_tokens().to_string(),
        api_cap: app.get_api_cap().to_string(),
        api_key_intent: app.get_api_key_intent(),
    }
}

/// Puts a draft into the form. Captions and GGUF lines are owned separately.
fn show_draft(app: &AppWindow, draft: &Draft) {
    let form = Form::from_draft(draft);
    let keep = |current: StageSetting, choice: i32, device: i32| StageSetting { choice, device, ..current };
    app.set_translator(keep(app.get_translator(), 0, form.translator_device));
    app.set_detector(keep(app.get_detector(), form.detector, form.detector_device));
    app.set_ocr(keep(app.get_ocr(), form.ocr, form.ocr_device));
    app.set_restoration(form.restoration);
    app.set_restorer_device(form.restorer_device);
    app.set_context_size(text(&form.context_size));
    app.set_max_tokens(text(&form.max_tokens));
    app.set_temperature(text(&form.temperature));
    app.set_translator_mode(form.translator_mode);
    app.set_api_provider(form.api_provider);
    app.set_api_url(text(&form.api_url));
    app.set_api_model(text(&form.api_model));
    app.set_api_max_tokens(text(&form.api_max_tokens));
    app.set_api_cap(text(&form.api_cap));
    clear_api_key(app);
    app.set_api_key_intent(0);
}

/// Loads [`Shared::saved`] into the form and updates the GGUF lines.
pub fn show_saved(app: &AppWindow, state: &SharedState) {
    let saved = {
        let mut guard = shared(state);
        guard.gguf = guard.saved.as_ref().and_then(|draft| draft.gguf.clone());
        guard.form_loaded = true;
        guard.saved.clone().unwrap_or_default()
    };
    show_draft(app, &saved);
    show_gguf(app, state);
}

/// Whether the saved configuration has reached the form ([`show_saved`]);
/// before that, a Save would send the window's initial values.
#[must_use]
pub fn form_loaded(state: &SharedState) -> bool {
    shared(state).form_loaded
}

/// Restores the form to [`Shared::saved`], dropping any pending file-picker
/// inspection and clearing Save failure and step rows. Returns `false` with no
/// change while a Save or the consent dialog owns the form, or before
/// [`show_saved`] first loaded the form.
#[must_use]
pub fn discard(app: &AppWindow, state: &SharedState) -> bool {
    let saved = {
        let mut guard = shared(state);
        if !guard.form_loaded || guard.save_cancel.is_some() || guard.consent_url.is_some() {
            return false;
        }
        guard.gguf = guard.saved.as_ref().and_then(|draft| draft.gguf.clone());
        if matches!(guard.latest_pick, LatestPick::Path(_)) {
            guard.latest_pick = LatestPick::None;
            guard.latest_pick_id = guard.latest_pick_id.wrapping_add(1);
            guard.pick_after_failure = false;
        }
        guard.saved.clone().unwrap_or_default()
    };
    show_draft(app, &saved);
    show_gguf(app, state);
    clear_save_failure(app, state);
    show_steps(app, state, &[]);
    true
}

/// Removes the typed secret and clears its input-format error.
pub fn clear_api_key(app: &AppWindow) {
    // Slint's SharedString cannot be wiped in place.
    app.set_api_key_text(SharedString::default());
    app.set_api_key_format_error(false);
}

struct ApiAddress {
    url: Option<ApiUrl>,
    key_matches: bool,
}

impl ApiAddress {
    /// `key_on_file`: a key file is saved, readable or not.
    fn new(draft: &Draft, saved: Option<&Draft>, key_on_file: bool) -> Self {
        let url = ApiUrl::parse(&draft.api.url).ok();
        let key_matches = key_on_file && matches!(&url, Some(ApiUrl::Https(address)) if
            saved.is_some_and(|saved| !saved.api.model.is_empty() && saved.api.url == address.as_str()));
        Self { url, key_matches }
    }

    fn issues(&self, app: &AppWindow, draft: &Draft) -> Vec<Issue> {
        let unavailable = app.get_api_unavailable();
        let mut issues = Vec::new();
        // Removing the saved key needs no connection: the HTTPS client may be down.
        let removing_key = draft.api.key == KeyIntent::Forget && self.key_matches;
        if !unavailable.is_empty() && !removing_key {
            issues.push(Issue { field: Field::Mode, message: Msg::capture(|| unavailable.to_string()) });
        }
        if matches!(&self.url, Some(ApiUrl::Https(_))) {
            let message = match draft.api.key {
                KeyIntent::Keep if !self.key_matches => Msg::text(&Text::EnterApiKeyAddress),
                KeyIntent::Replace if app.get_api_key_format_error() => Msg::capture(|| KeyError::Format.to_string()),
                _ => Msg::empty(),
            };
            if !message.is_empty() {
                issues.push(Issue { field: Field::ApiKey, message });
            }
        }
        issues
    }

    /// Why the saved key file cannot be read, when this draft needs it (keep it
    /// for the same address, or remove it for a local one). Shown, not blocking:
    /// Save reads the file again and refuses only if it still cannot.
    fn unreadable_note(&self, app: &AppWindow, draft: &Draft) -> String {
        let unreadable = app.get_api_key_unreadable();
        let needs_key_file = match &self.url {
            Some(ApiUrl::Loopback(_)) => true,
            Some(ApiUrl::Https(_)) => draft.api.key == KeyIntent::Keep && self.key_matches,
            None => false,
        };
        if needs_key_file { unreadable.to_string() } else { String::new() }
    }

    fn show(&self, app: &AppWindow) {
        app.set_api_loopback(matches!(&self.url, Some(ApiUrl::Loopback(_))));
        app.set_api_key_matches(self.key_matches);
        let destination = self.url.as_ref().map(|url| {
            say(&Text::TextImagesSentImagesStayComputer { host: arg(&url.host()) })
        }).unwrap_or_default();
        app.set_api_destination(text(&destination));
    }
}

/// The draft the form describes now, and its problems.
#[must_use]
pub fn draft(app: &AppWindow, state: &SharedState) -> (Draft, Vec<Issue>) {
    draft_for(app, state, Purpose::Save)
}

/// The draft for "Kiểm tra kết nối": only the visible API form is checked, so
/// edits left in the hidden Local tab (which hold a Save) do not hold it.
#[must_use]
pub fn check_draft(app: &AppWindow, state: &SharedState) -> (Draft, Vec<Issue>) {
    draft_for(app, state, Purpose::Check)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Save,
    Check,
}

fn draft_for(app: &AppWindow, state: &SharedState, purpose: Purpose) -> (Draft, Vec<Issue>) {
    let (gguf, saved) = {
        let shared = shared(state);
        (shared.gguf.clone(), shared.saved.clone())
    };
    let defaults = Draft::default();
    let baseline = saved.as_ref().unwrap_or(&defaults);
    let (mut draft, mut issues) = read_form(app).to_draft(gguf, baseline);
    // Before the first Save no key exists to replace, and the typed one was
    // cleared when the Local tab opened: a Local first Save keeps no key intent.
    if saved.is_none() && draft.mode == Mode::Local && draft.api.key == KeyIntent::Replace {
        draft.api.key = KeyIntent::Keep;
    }
    if draft.mode == Mode::Api {
        issues.extend(ApiAddress::new(&draft, saved.as_ref(), key_on_file(app)).issues(app, &draft));
    }
    // The same rule as `save::prepare`: edits left in the hidden tab hold Save
    // once a configuration is saved (none before the first Save).
    if saved.is_none() || purpose == Purpose::Check {
        issues.retain(|issue| !view::is_hidden_tab_unparsed(issue));
    }
    if purpose == Purpose::Check {
        // The check sends only what the API form says; nothing else can hold it.
        issues.retain(|issue| matches!(issue.field, Field::Mode | Field::ApiUrl | Field::ApiModel | Field::ApiKey | Field::ApiCap | Field::ApiMaxTokens));
        return (draft, issues);
    }
    if saved.is_some()
        && let Some(message) = save::dormant_edits(baseline, &draft)
    {
        let message = if draft.api.key == KeyIntent::Forget { save::forget_alone_message() } else { message };
        issues.push(Issue { field: Field::Mode, message });
    }
    // Removing a saved HTTPS key from the Local tab writes only the key and the
    // API state: no model is checked or started, so no GGUF is needed.
    if removes_saved_https_key(app, saved.as_ref(), &draft) {
        issues.retain(|issue| issue.field != Field::Gguf);
    }
    // A key removal is saved on its own (as `save::prepare` requires), in either tab.
    if let Some(saved) = saved.as_ref()
        && draft.api.key == KeyIntent::Forget
        && key_on_file(app)
        && matches!(ApiUrl::parse(&saved.api.url), Ok(ApiUrl::Https(_)))
        && !issues.iter().any(|issue| issue.field == Field::Mode)
    {
        let mut allowed = Changes::default().with(Change::ApiKey);
        if saved.mode != draft.mode {
            allowed = allowed.with(Change::Mode);
        }
        if Changes::between(Some(saved), &draft) != allowed {
            issues.push(Issue { field: Field::Mode, message: save::forget_alone_message() });
        }
    }
    (draft, issues)
}

/// A key file is saved for the saved address, readable or not.
fn key_on_file(app: &AppWindow) -> bool {
    app.get_api_key_saved() || !app.get_api_key_unreadable().is_empty()
}

/// The draft is "Xóa key" for the saved HTTPS address, from the Local tab.
fn removes_saved_https_key(app: &AppWindow, saved: Option<&Draft>, draft: &Draft) -> bool {
    draft.mode == Mode::Local
        && draft.api.key == KeyIntent::Forget
        && key_on_file(app)
        && saved.is_some_and(|saved| matches!(ApiUrl::parse(&saved.api.url), Ok(ApiUrl::Https(_))))
}

/// The field errors a failed Save found, beside their fields; kept so a change
/// of interface language draws them again (the next edit recomputes them).
pub fn show_save_issues(app: &AppWindow, issues: Vec<Issue>) {
    show_field_issues(app, &issues);
    keep(|kept| kept.save_issues = Some(SaveIssues { issues, gguf_recomputed: false }));
}

/// Draws the kept Save field errors in the language of the moment, as
/// [`refresh_form`] left them: true when there were some.
fn redraw_save_issues(app: &AppWindow, state: &SharedState) -> bool {
    let kept = KEPT.with(|kept| kept.borrow().save_issues.as_ref().map(|saved| (saved.issues.clone(), saved.gguf_recomputed)));
    let Some((issues, gguf_recomputed)) = kept else {
        return false;
    };
    show_field_issues(app, &issues);
    if gguf_recomputed {
        let (_, form_issues) = draft(app, state);
        show_gguf_field_issues(app, &form_issues);
    }
    true
}

/// The errors of the fields a newly applied GGUF changes (`ContextSize`,
/// `MaxTokens`, and why the hidden Local tab holds Save).
fn show_gguf_field_issues(app: &AppWindow, issues: &[Issue]) {
    app.set_context_error(text(&view::message(issues, Field::ContextSize)));
    app.set_max_tokens_error(text(&view::message(issues, Field::MaxTokens)));
    // A new pick can make the hidden Local tab hold Save: say why.
    let mode = view::message(issues, Field::Mode);
    if !mode.is_empty() {
        app.set_api_mode_error(text(&mode));
    }
}

/// Places validation issues beside the fields they describe.
pub fn show_field_issues(app: &AppWindow, issues: &[Issue]) {
    app.set_context_error(text(&view::message(issues, Field::ContextSize)));
    app.set_max_tokens_error(text(&view::message(issues, Field::MaxTokens)));
    app.set_temperature_error(text(&view::message(issues, Field::Temperature)));
    app.set_api_mode_error(text(&view::message(issues, Field::Mode)));
    app.set_api_url_error(text(&view::message(issues, Field::ApiUrl)));
    app.set_api_model_error(text(&view::message(issues, Field::ApiModel)));
    app.set_api_key_error(text(&view::message(issues, Field::ApiKey)));
    app.set_api_cap_error(text(&view::message(issues, Field::ApiCap)));
    app.set_api_max_tokens_error(text(&view::message(issues, Field::ApiMaxTokens)));
    // The key row is hidden in the Local tab: a refused key removal is shown
    // under the mode switch there, never lost.
    let key_issue = view::message(issues, Field::ApiKey);
    if app.get_translator_mode() == 0 && view::message(issues, Field::Mode).is_empty() && !key_issue.is_empty() {
        app.set_api_mode_error(text(&key_issue));
    }
}

#[derive(Clone, Copy)]
enum FieldIssues {
    /// Recompute every field error from the current form.
    All,
    /// Preserve unrelated backend field errors from a failed Save, recomputing
    /// only the fields affected by a newly applied GGUF (`ContextSize`, `MaxTokens`).
    GgufOnly,
    /// Keep every backend field error (same GGUF path as the failed Save checked,
    /// and `context-size` / `max-tokens` were not rewritten).
    Keep,
}

/// Field errors, the Save bar and the device controls, after any edit.
pub fn refresh(app: &AppWindow, state: &SharedState) {
    refresh_form(app, state, FieldIssues::All);
}

/// Recomputes the Save bar, API destination, and device controls; in
/// `FieldIssues::GgufOnly` mode recomputes only the GGUF-affected fields, and
/// in `FieldIssues::Keep` preserves every backend field issue from a failed Save.
fn refresh_form(app: &AppWindow, state: &SharedState, field_issues: FieldIssues) {
    let (draft, issues) = draft(app, state);
    let (saved, stale_gguf, pending) = {
        let guard = shared(state);
        (guard.saved.clone(), guard.stale_gguf, guard.pending)
    };
    let address = ApiAddress::new(&draft, saved.as_ref(), key_on_file(app));
    address.show(app);
    // "Xóa key" for the saved HTTPS address, from either tab, saved on its own.
    let forget_only = issues.is_empty()
        && draft.api.key == KeyIntent::Forget
        && key_on_file(app)
        && saved.as_ref().is_some_and(|saved| matches!(ApiUrl::parse(&saved.api.url), Ok(ApiUrl::Https(_))));
    match field_issues {
        FieldIssues::All => {
            show_field_issues(app, &issues);
            keep(|kept| kept.save_issues = None);
        }
        FieldIssues::GgufOnly => {
            show_gguf_field_issues(app, &issues);
            keep(|kept| {
                if let Some(saved) = kept.save_issues.as_mut() {
                    saved.gguf_recomputed = true;
                }
            });
        }
        FieldIssues::Keep => {}
    }
    if draft.mode == Mode::Api && app.get_api_key_error().is_empty() {
        app.set_api_key_error(text(&address.unreadable_note(app, &draft)));
    }
    // CTD and Manga OCR run on the CPU only: their GPU choice is off rather than an error.
    app.set_detector_devices(devices(draft.detector.model.supports_gpu()));
    app.set_ocr_devices(devices(draft.ocr.model.supports_gpu()));
    // Every edit counts, in either tab: one left in the hidden tab holds Save
    // (an issue above) instead of being dropped when Save writes the other.
    let mut changes = Changes::between(saved.as_ref(), &draft);
    if issues.iter().any(|issue| issue.field == Field::ApiCap) {
        changes = changes.with(Change::ApiCap);
    }
    if issues.iter().any(|issue| issue.field == Field::ApiMaxTokens) {
        changes = changes.with(Change::ApiMaxTokens);
    }
    let saved_api = saved.as_ref().is_some_and(|draft| draft.mode == Mode::Api);
    let mut bar = view::save_bar(draft.mode, changes, &issues, saved.is_none(), stale_gguf && !forget_only, pending, saved_api);
    if forget_only {
        bar.label = say(&Text::Save);
        bar.detail = say(&Text::DeletesSavedApiKeyTurnsApi);
    }
    app.set_changes(bar.changes);
    app.set_save_summary(text(&bar.summary));
    app.set_save_detail(text(&bar.detail));
    app.set_save_blocked(text(&bar.blocked));
    app.set_save_label(text(&bar.label));
    show_captions(app, state, &issues);
    show_gguf(app, state);
    show_guide(app);
}

/// Draws the token count for the current day.
pub fn show_api_usage(app: &AppWindow, usage: Usage) {
    draw_api_usage(app, usage);
    keep(|kept| kept.api_usage = Some(usage));
}

fn draw_api_usage(app: &AppWindow, usage: Usage) {
    let (line, warn) = view::api_usage(usage);
    app.set_api_usage(text(&line));
    app.set_api_usage_caution(warn);
}

/// Resets the API connection check display to idle.
pub fn clear_api_check(app: &AppWindow) {
    show_api_check(app, 0, Msg::empty());
}

/// User-facing name for the negotiated API response format.
#[must_use]
pub fn api_check_format(format: JsonFormat) -> String {
    match format {
        JsonFormat::JsonSchema => say(&Text::SchemaJson),
        JsonFormat::JsonObject => say(&Text::Json),
        JsonFormat::Text => say(&Text::PlainText),
    }
}

/// Result line shown when a connection check succeeds.
#[must_use]
pub fn api_check_ok(model: &str, format: JsonFormat) -> String {
    say(&Text::ConnectedAnsweredExpectedFormatCheckSaved { model: arg(&model.trim()), format: arg(&api_check_format(format)) })
}

/// Opens the consent dialog for exactly the address that prepare checked.
pub fn show_consent(app: &AppWindow, ask: &ConsentAsk, paired: usize) {
    app.set_consent_host(text(&ask.host));
    app.set_consent_url(text(&ask.url));
    app.set_consent_loopback(ask.loopback);
    app.set_consent_paired(i32::try_from(paired).unwrap_or(i32::MAX));
    app.set_consent_open(true);
}

const fn stage_state(load: Load) -> StageState {
    match load {
        Load::Off => StageState::Off,
        Load::Waiting => StageState::Waiting,
        Load::Loading => StageState::Loading,
        Load::Ready => StageState::Running,
        Load::Failed => StageState::Failed,
    }
}

const fn load_of(state: StageState) -> Load {
    match state {
        StageState::Off => Load::Off,
        StageState::Waiting => Load::Waiting,
        StageState::Loading => Load::Loading,
        StageState::Running => Load::Ready,
        StageState::Failed => Load::Failed,
    }
}

/// One chip of the status strip, and the headline that follows from all chips.
pub fn set_load(app: &AppWindow, index: usize, load: Load) {
    let stages = app.get_stages();
    if let Some(mut stage) = stages.row_data(index) {
        stage.state = stage_state(load);
        stage.detail = text(&view::load_detail(load));
        stages.set_row_data(index, stage);
    }
    // While saving, the strip says so; the chips still move.
    if app.get_saving() {
        show_guide(app);
        return;
    }
    let loads = loads(app);
    if view::headline(&loads).is_some() {
        show_headline(app, Msg::capture(|| view::headline(&loads).unwrap_or_default()));
        app.set_headline_is_error(false);
        app.set_recovery_action(Recovery::None.code());
    }
    show_guide(app);
}

fn loads(app: &AppWindow) -> Vec<Load> {
    app.get_stages().iter().map(|stage| load_of(stage.state)).collect()
}

/// After a Save: the headline follows the chips again. An alarm raised during
/// the Save stays.
pub fn settle_headline(app: &AppWindow, has_settings: bool) {
    if app.get_headline_is_error() {
        return;
    }
    let loads = loads(app);
    show_headline(app, Msg::capture(|| view::headline(&loads).unwrap_or_else(|| if has_settings { say(&Text::ModelsNotRunning) } else { view::choose_model() })));
    show_guide(app);
}

/// The pairing bar and the paired count on the Browser page.
pub fn show_pairing(app: &AppWindow, view: &manga_lens_core::pairing::View) {
    app.set_pairing_code(text(&view.code.as_deref().map(manga_lens_core::pairing::display_code).unwrap_or_default()));
    app.set_pairing_conflict(view.conflict);
    app.set_pairing_refused(view.refused);
    app.set_pairing_locked(view.locked);
    app.set_paired_browsers(i32::try_from(view.paired).unwrap_or(i32::MAX));
}

/// A problem the user must act on, in the status strip.
pub fn alarm(app: &AppWindow, message: Msg, recovery: Recovery) {
    app.set_headline(text(message.get()));
    app.set_headline_is_error(true);
    app.set_recovery_action(recovery.code());
    app.set_last_error(text(message.get()));
    keep(|kept| {
        kept.headline = message.clone();
        kept.last_error = message;
    });
    show_guide(app);
}

fn step_state(state: &CoreStep) -> (StepState, String) {
    match state {
        CoreStep::Active => (StepState::Active, String::new()),
        CoreStep::Done => (StepState::Done, String::new()),
        CoreStep::Failed(message) => (StepState::Failed, message.get().to_owned()),
    }
}

/// Identity of one row in the Save progress list: the pre-apply model check,
/// or a step or undo row reported by [`manga_lens_core::save::apply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveRow {
    /// Hashing/checking the GGUF or validating the draft before applying.
    Check,
    /// A planned step or rollback row from `save::apply`.
    Apply(CoreRow),
}

impl SaveRow {
    /// Label of this row in the current interface language.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Check => say(&Text::CheckModel),
            Self::Apply(row) => row.label(),
        }
    }
}

/// The Save list: stores `steps` in [`Shared::save_rows`] and renders every
/// planned step in the current interface language.
pub fn show_steps(app: &AppWindow, state: &SharedState, steps: &[(SaveRow, Option<CoreStep>)]) {
    shared(state).save_rows = steps.to_vec();
    draw_steps(app, steps);
}

fn draw_steps(app: &AppWindow, steps: &[(SaveRow, Option<CoreStep>)]) {
    let rows = steps
        .iter()
        .map(|(row, state)| {
            let (state, detail) = state.as_ref().map_or((StepState::Pending, String::new()), step_state);
            SaveStep { label: text(&row.label()), state, detail: text(&detail) }
        })
        .collect();
    app.set_save_steps(list(rows));
}

/// Shows the host on the translator chip and marks it ready for API jobs.
/// With no API caption, resets the chip for the next runtime.
pub fn show_api_translator_chip(app: &AppWindow, caption: Option<&Msg>) {
    keep(|kept| kept.api_chip = caption.cloned());
    app.set_api_running(caption.is_some());
    let index = view::strip_index(WorkerId::Translator);
    let stages = app.get_stages();
    if let Some(mut stage) = stages.row_data(index) {
        stage.name = match caption {
            Some(caption) => text(caption.get()),
            None => text(&say(&Text::Translate)),
        };
        stages.set_row_data(index, stage);
    }
    set_load(app, index, if caption.is_some() { Load::Ready } else { Load::Off });
}

/// Single writer of stage `actual`/`tone` and `restoration-actual` in
/// production code: renders [`Shared::captions`], with a device issue of the
/// form taking the place of its row's caption.
pub fn show_captions(app: &AppWindow, state: &SharedState, issues: &[Issue]) {
    let captions = shared(state).captions.clone();
    let tone = |caution: bool| if caution { Tone::Caution } else { Tone::Normal };
    app.set_translator(StageSetting { actual: text(captions.translator.text.get()), tone: tone(captions.translator.caution), ..app.get_translator() });
    let row = |field: Field, caption: &Caption, current: StageSetting| {
        let issue = view::message(issues, field);
        if issue.is_empty() {
            StageSetting { actual: text(caption.text.get()), tone: tone(caption.caution), ..current }
        } else {
            StageSetting { actual: text(&issue), tone: Tone::Alarm, ..current }
        }
    };
    app.set_detector(row(Field::DetectorDevice, &captions.detector, app.get_detector()));
    app.set_ocr(row(Field::OcrDevice, &captions.ocr, app.get_ocr()));
    app.set_restoration_actual(text(captions.restoration.text.get()));
    app.set_restoration_tone(tone(captions.restoration.caution));
}

/// What each stage really runs, from the worker health of a started runtime.
/// Stores `captions` in [`Shared::captions`] and draws through [`show_captions`]
/// so an active device alarm of the form is never overwritten.
pub fn show_running(app: &AppWindow, state: &SharedState, captions: &Captions) {
    shared(state).captions = captions.clone();
    let (_, issues) = draft(app, state);
    show_captions(app, state, &issues);
}

/// One "what is running" line, in every language: drawn again in the new
/// language when the interface language changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Caption {
    pub text: Msg,
    /// "Tự động" ended on the CPU where a GPU was possible, or the device
    /// could not be read.
    pub caution: bool,
}

impl Caption {
    /// Runs `render` once per language, from the same facts each time.
    pub fn capture(render: impl Fn() -> (String, bool)) -> Self {
        Self { text: Msg::capture(|| render().0), caution: render().1 }
    }
}

impl From<Msg> for Caption {
    fn from(text: Msg) -> Self {
        Self { text, caution: false }
    }
}

/// The caption of each row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Captions {
    pub translator: Caption,
    pub detector: Caption,
    pub ocr: Caption,
    pub restoration: Caption,
}

impl Captions {
    /// Before anything runs.
    #[must_use]
    pub fn waiting(settings: Option<&Settings>) -> Self {
        if settings.is_some_and(|settings| settings.translator.is_some()) {
            Self::reloading()
        } else {
            Self::with(&Text::LoadsOnceThereTranslationModel)
        }
    }

    /// While a Save stops and restarts the stages: nothing runs yet.
    #[must_use]
    pub fn reloading() -> Self {
        Self::with(&Text::WaitingLoad)
    }

    fn with(line: &Text) -> Self {
        let line = Caption::from(Msg::text(line));
        Self { translator: Caption::default(), detector: line.clone(), ocr: line.clone(), restoration: line }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_check_format_and_ok_message_cover_all_formats() {
        assert_eq!(api_check_format(JsonFormat::JsonSchema), "JSON có khuôn");
        assert_eq!(api_check_format(JsonFormat::JsonObject), "JSON");
        assert_eq!(api_check_format(JsonFormat::Text), "chữ thường");
        assert_eq!(
            api_check_ok("gpt-4o-mini", JsonFormat::JsonSchema),
            "Kết nối được: gpt-4o-mini trả lời đúng dạng JSON có khuôn. Lần kiểm không lưu gì."
        );
        assert_eq!(
            api_check_ok("deepseek-chat", JsonFormat::JsonObject),
            "Kết nối được: deepseek-chat trả lời đúng dạng JSON. Lần kiểm không lưu gì."
        );
        assert_eq!(
            api_check_ok("local-model", JsonFormat::Text),
            "Kết nối được: local-model trả lời đúng dạng chữ thường. Lần kiểm không lưu gì."
        );
    }
}
