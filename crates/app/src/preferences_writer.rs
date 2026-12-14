//! Background FIFO writer for window preference changes.
//!
//! After the window exists, the UI thread never calls [`Store::update`] or
//! [`Store::get`]. Each callback sends an [`Edit`] through [`Writer`], a single
//! dedicated thread (`manga-lens-preferences`) applies edits in FIFO order.
//! While edits are in flight the controls keep the pending selection; the
//! outcome of the last one redraws them from
//! [`crate::window::Shared::shown_preferences`] ([`finish_edit`]).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use manga_lens_core::i18n::Msg;
use manga_lens_core::preferences::{self, Intent, Preferences, PreferencesError, Store};
use manga_lens_ui::AppWindow;

use crate::view;
use crate::window::{self, SharedState};

/// One preference edit sent from the UI thread to the writer thread.
pub type Edit = Box<dyn FnOnce(&mut Preferences) + Send>;

/// One-shot token given to a refusal callback so the UI closure can record that
/// the refusal reached the screen.
#[derive(Debug)]
pub struct RefusalAck(Arc<AtomicUsize>);

impl RefusalAck {
    /// Records that the user saw this refusal on the UI thread.
    pub fn acknowledge(self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

/// The field a window edit changes; its errors are kept apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreferenceField {
    /// Dịch từ / Dịch sang (one stamped group).
    Languages,
    /// The interface language (stamped).
    Interface,
    /// Tự động / Sáng / Tối.
    Theme,
    /// Bắt đầu closed or opened again.
    Guide,
}

impl PreferenceField {
    /// Whether the store stamps the field's changes (`changedAt`).
    #[must_use]
    pub const fn is_stamped(self) -> bool {
        matches!(self, Self::Languages | Self::Interface)
    }

    /// The field's `changedAt` stamp in `snapshot` (0 for unstamped fields).
    #[must_use]
    pub const fn stamp(self, snapshot: &preferences::Shared) -> u64 {
        match self {
            Self::Languages => snapshot.stamps.languages,
            Self::Interface => snapshot.stamps.interface,
            Self::Theme | Self::Guide => 0,
        }
    }
}

enum Change {
    Unstamped(Edit),
    Stamped { intent: Intent, edit: Edit },
    Failed(PreferencesError),
}

struct Message {
    field: PreferenceField,
    change: Change,
}

/// UI-thread handle to the preferences writer (held in an `Rc` by window callbacks).
pub struct Writer {
    sender: RefCell<Option<mpsc::Sender<Message>>>,
}

impl Writer {
    /// Queues one non-group edit; never blocks and never touches the store.
    /// Returns `false` when the edit was dropped (after [`Self::close`], or
    /// the thread is gone): no outcome will come back for it.
    #[must_use]
    pub fn send(&self, field: PreferenceField, edit: Edit) -> bool {
        self.send_message(Message { field, change: Change::Unstamped(edit) })
    }

    /// Queues one stamped group edit carrying the click timestamp captured on
    /// the UI thread; never blocks and never touches the store. Returns `false`
    /// when the edit was dropped (after [`Self::close`], or the thread is
    /// gone): no outcome will come back for it.
    #[must_use]
    pub fn send_stamped(&self, field: PreferenceField, intent: Intent, edit: Edit) -> bool {
        self.send_message(Message { field, change: Change::Stamped { intent, edit } })
    }

    fn send_message(&self, message: Message) -> bool {
        let sender = self.sender.borrow();
        let Some(tx) = sender.as_ref() else {
            tracing::debug!("preferences writer closed; edit dropped");
            return false;
        };
        if tx.send(message).is_err() {
            tracing::debug!("preferences writer thread stopped; edit dropped");
            return false;
        }
        true
    }

    /// Closes the channel so the writer thread finishes all queued edits and exits.
    pub fn close(&self) {
        drop(self.sender.borrow_mut().take());
    }
}

/// Outcome of waiting for the preferences writer thread at shutdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrainResult {
    /// Whether the writer thread finished every queued edit within the timeout.
    pub finished: bool,
    /// Number of refused edits that were never acknowledged on the UI thread.
    pub unseen_refusals: usize,
}

/// Owned by `main`: waits for the writer thread to finish queued edits.
pub struct Drain {
    done: mpsc::Receiver<()>,
    handle: JoinHandle<()>,
    refused: Arc<AtomicUsize>,
    acknowledged: Arc<AtomicUsize>,
}

impl Drain {
    /// Waits at most `timeout` for the thread to finish every queued edit and
    /// reports whether it finished and how many refusals went unseen.
    #[must_use]
    pub fn wait(self, timeout: Duration) -> DrainResult {
        let finished = match self.done.recv_timeout(timeout) {
            Ok(()) => {
                if self.handle.join().is_err() {
                    tracing::warn!("preferences writer thread panicked while exiting");
                }
                true
            }
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => false,
        };
        let refused = self.refused.load(Ordering::Acquire);
        let acknowledged = self.acknowledged.load(Ordering::Acquire);
        DrainResult {
            finished,
            unseen_refusals: refused.saturating_sub(acknowledged),
        }
    }
}

/// Starts thread `manga-lens-preferences`. `refused(message)` runs on the
/// writer thread for each refused edit.
///
/// # Errors
/// Returns the OS error if the writer thread cannot be spawned.
pub fn spawn(
    store: Arc<Store>,
    refused: impl Fn(String) + Send + 'static,
) -> std::io::Result<(Writer, Drain)> {
    spawn_with_ack(store, move |_, _, outcome| {
        if let Err((message, _)) = outcome {
            refused(message.get().to_owned());
        }
    })
}

/// Starts thread `manga-lens-preferences`. `done` runs on the writer thread
/// once per edit, in order: `Ok(snapshot)` with the value [`Store::update`]
/// committed (or the current one when the edit changed nothing),
/// `Err((message, ack))` when it was refused; `ack` lets a UI closure record
/// that the user saw the refusal.
///
/// # Errors
/// Returns the OS error if the writer thread cannot be spawned.
pub fn spawn_with_ack(
    store: Arc<Store>,
    done: impl Fn(PreferenceField, u64, Result<preferences::Shared, (Msg, RefusalAck)>) + Send + 'static,
) -> std::io::Result<(Writer, Drain)> {
    let (edit_tx, edit_rx) = mpsc::channel::<Message>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let refused_count = Arc::new(AtomicUsize::new(0));
    let acknowledged = Arc::new(AtomicUsize::new(0));
    let thread_refused = Arc::clone(&refused_count);
    let thread_ack = Arc::clone(&acknowledged);
    let handle = thread::Builder::new()
        .name("manga-lens-preferences".to_owned())
        .spawn(move || {
            for Message { field, change } in edit_rx {
                let outcome = match change {
                    Change::Unstamped(edit) => store.update(edit),
                    Change::Stamped { intent, edit } => store.update_stamped(|| true, intent, edit),
                    Change::Failed(error) => Err(error),
                };
                // Read right after this edit: a refused edit wrote nothing, so this
                // is what it ran against, or newer if a browser commit landed
                // since (the error then stays until the field's next own success,
                // never vanishes). Desktop edits run in order on this thread.
                let baseline = field.stamp(&store.get());
                match outcome {
                    Ok(snapshot) => done(field, baseline, Ok(snapshot)),
                    Err(error) => {
                        thread_refused.fetch_add(1, Ordering::AcqRel);
                        done(field, baseline, Err((Msg::capture(|| error.to_string()), RefusalAck(Arc::clone(&thread_ack)))));
                    }
                }
            }
            if done_tx.send(()).is_err() {
                tracing::debug!("main thread no longer waits for preferences writer");
            }
        })?;
    Ok((
        Writer { sender: RefCell::new(Some(edit_tx)) },
        Drain { done: done_rx, handle, refused: refused_count, acknowledged },
    ))
}

/// UI side of one processed edit of `field`, in the order they were made:
/// `Ok` carries the snapshot the store committed (or kept), `Err` the refusal.
/// A refusal goes to the System page (`last-error`) and, unless a newer commit
/// of the field already resolved it, is kept as the field's error; an
/// `Ok` resolves the field's error when it shows a commit of the field after
/// its baseline (stamped fields) or at once (light/dark, Bắt đầu). Once no edit is
/// pending, the controls are drawn from the newest snapshot recorded in
/// [`window::Shared::shown_preferences`] (this one or a newer engine post);
/// the store itself is never read here.
pub fn finish_edit(app: &AppWindow, state: &SharedState, field: PreferenceField, baseline: u64, outcome: Result<preferences::Shared, Msg>) {
    let shown = {
        let mut guard = window::shared(state);
        guard.pending_edits = guard.pending_edits.saturating_sub(1);
        if let Ok(snapshot) = &outcome
            && snapshot.revision >= guard.shown_preferences.revision
        {
            guard.shown_preferences = *snapshot;
        }
        match &outcome {
            Err(message) => {
                let entry = window::PreferenceError { field, message: message.clone(), baseline };
                let shown = guard.shown_preferences;
                guard.preference_errors.retain(|old| old.field != field);
                if !window::resolved_by(&entry, &shown) {
                    guard.preference_errors.push(entry);
                }
            }
            Ok(snapshot) => guard.preference_errors.retain(|old| old.field != field || (field.is_stamped() && !window::resolved_by_own_edit(old, snapshot))),
        }
        guard.shown_preferences
    };
    if let Err(message) = outcome {
        window::show_last_error(app, state, message);
    }
    window::show_preference_errors(app, state);
    // Draws only when nothing is pending any more.
    window::show_preferences(app, state, shown);
}

/// Counts the edit as pending (its outcome comes back through [`finish_edit`])
/// and queues it.
fn queue(state: &SharedState, writer: &Writer, field: PreferenceField, edit: Edit) {
    // Counted only once accepted: the outcome comes back through this same
    // UI thread, so it cannot arrive before the count.
    if writer.send(field, edit) {
        let mut guard = window::shared(state);
        guard.pending_edits = guard.pending_edits.saturating_add(1);
    }
}

/// Counts a stamped group edit as pending (its outcome comes back through
/// [`finish_edit`]) and queues it, or queues a typed clock failure.
fn queue_stamped(state: &SharedState, writer: &Writer, field: PreferenceField, intent: Result<Intent, PreferencesError>, edit: Edit) {
    let accepted = match intent {
        Ok(intent) => writer.send_stamped(field, intent, edit),
        Err(error) => writer.send_message(Message { field, change: Change::Failed(error) }),
    };
    if accepted {
        let mut guard = window::shared(state);
        guard.pending_edits = guard.pending_edits.saturating_add(1);
    }
}

/// Wires the Ngôn ngữ và giao diện page and Bắt đầu close/reopen callbacks so
/// every edit goes off the UI thread through `writer`. Language and interface
/// edits use the `*-chosen` callbacks and stamp the wall clock at activation.
pub fn wire(app: &AppWindow, state: &SharedState, writer: Rc<Writer>) {
    app.on_ui_language_chosen({
        let (writer, state) = (Rc::clone(&writer), Arc::clone(state));
        move |index| {
            let Some(interface) = view::interface_at(index) else { return };
            let intent = preferences::now_ms().map(|at| Intent { languages: None, interface: Some(at) });
            // Only write the store; the engine loop is the sole applier of
            // interface changes once running.
            queue_stamped(&state, &writer, PreferenceField::Interface, intent, Box::new(move |preferences| preferences.interface = interface));
        }
    });
    app.on_theme_mode_changed({
        let (writer, state) = (Rc::clone(&writer), Arc::clone(state));
        move |index| {
            let Some(theme) = view::theme_at(index) else { return };
            queue(&state, &writer, PreferenceField::Theme, Box::new(move |preferences| preferences.theme = theme));
        }
    });
    app.on_source_language_chosen({
        let (writer, state) = (Rc::clone(&writer), Arc::clone(state));
        move |index| {
            let Some(source) = view::choice_at(&view::source_choices(), index) else { return };
            let intent = preferences::now_ms().map(|at| Intent { languages: Some(at), interface: None });
            queue_stamped(&state, &writer, PreferenceField::Languages, intent, Box::new(move |preferences| preferences.source = source));
        }
    });
    // Bắt đầu closed (finished or skipped) is kept; Hệ thống can open it again.
    app.on_guide_close({
        let (writer, state) = (Rc::clone(&writer), Arc::clone(state));
        move || queue(&state, &writer, PreferenceField::Guide, Box::new(|preferences| preferences.guide_closed = true))
    });
    app.on_guide_reopen({
        let (writer, state) = (Rc::clone(&writer), Arc::clone(state));
        move || queue(&state, &writer, PreferenceField::Guide, Box::new(|preferences| preferences.guide_closed = false))
    });
    app.on_target_language_chosen({
        let state = Arc::clone(state);
        move |index| {
            let source = window::shared(&state).shown_preferences.preferences.source;
            let Some(target) = view::choice_at(&view::target_choices(source), index) else { return };
            let intent = preferences::now_ms().map(|at| Intent { languages: Some(at), interface: None });
            queue_stamped(&state, &writer, PreferenceField::Languages, intent, Box::new(move |preferences| preferences.target = target));
        }
    });
}
