//! What the reader chose on the Ngôn ngữ và giao diện page: the comic's
//! language, the translation's, the interface language and light or dark.
//!
//! - Kept in `.runtime/preferences-v2.json` (importing legacy
//!   `.runtime/preferences.json` read-only with timestamps at `0`), apart from
//!   `settings.json`: nothing here reloads a model, so a change applies at
//!   once, with no Save.
//! - The app owns them. Every paired browser reads them from `GET /v5/health`
//!   and may change the two translation languages or the interface language
//!   (`PUT /v5/preferences`), which the app window then shows too. A browser
//!   keeps its last copy while the app is closed.
//! - Each change gets a new revision, and each shared group (`languages` and
//!   `interface`) carries the wall-clock click timestamp (`changedAt`) so a late
//!   write never overwrites a newer choice.
//! - Bắt đầu (the first-run guide) keeps its two facts in the same file: closed
//!   by the user, and a page translated. They stay in the app: the API never
//!   sends or takes them.

use crate::text::{Text, arg, say};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::watch;

use crate::fsx;
use crate::language::Language;

const SCHEMA_VERSION: u32 = 1;
const MAX_FILE: u64 = 4 * 1024;
const LEGACY_FILE: &str = "preferences.json";
const V2_FILE: &str = "preferences-v2.json";

/// Maximum lead an intent timestamp may have over the local clock (1 s).
pub const FUTURE_BOUND_MS: u64 = 1_000;

/// Languages the text reader reads. Manga OCR, `CharSpot` and NAR read Japanese only.
pub const READABLE: [Language; 1] = [Language::Ja];

/// Wall-clock unix-millisecond timestamps of the latest accepted user choice
/// for each preference group shared with paired browsers (`0` = default or
/// imported from a legacy file).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Stamps {
    pub languages: u64,
    pub interface: u64,
}

/// Click timestamps (unix ms) carried by one [`Store::update_stamped`] call.
/// Any group left `None` is not modified by that update; a `Some(t)` group
/// applies only when `t` is strictly greater than the stored stamp for that
/// group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Intent {
    pub languages: Option<u64>,
    pub interface: Option<u64>,
}

/// Current wall-clock time in milliseconds since the Unix epoch (always `> 0`).
///
/// # Errors
/// [`PreferencesError::Clock`] if the system clock is at or before the Unix
/// epoch or outside `u64` millisecond range.
pub fn now_ms() -> Result<u64, PreferencesError> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| PreferencesError::Clock)?;
    u64::try_from(elapsed.as_millis())
        .ok()
        .filter(|&ms| ms > 0)
        .ok_or(PreferencesError::Clock)
}

/// Where preferences live inside `runtime`: `preferences-v2.json` when it
/// exists, otherwise legacy `preferences.json` when it exists, otherwise the
/// `preferences-v2.json` path.
#[must_use]
pub fn path_in(runtime: &Path) -> PathBuf {
    let v2 = runtime.join(V2_FILE);
    if v2.exists() {
        return v2;
    }
    let legacy = runtime.join(LEGACY_FILE);
    if legacy.exists() {
        return legacy;
    }
    v2
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interface {
    #[default]
    Vi,
    En,
}

impl From<Interface> for crate::i18n::Lang {
    fn from(interface: Interface) -> Self {
        match interface {
            Interface::Vi => Self::Vi,
            Interface::En => Self::En,
        }
    }
}

impl Interface {
    pub const ALL: [Self; 2] = [Self::Vi, Self::En];

    /// The bundled translation of the window (`""` is the Vietnamese source).
    #[must_use]
    pub const fn bundle(self) -> &'static str {
        match self {
            Self::Vi => "",
            Self::En => "en",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follows the system's light or dark setting.
    #[default]
    Auto,
    Light,
    Dark,
}

impl Theme {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Light, Self::Dark];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    pub source: Language,
    pub target: Language,
    pub interface: Interface,
    pub theme: Theme,
    /// Bắt đầu was closed or skipped: the window no longer shows it.
    #[serde(skip)]
    pub guide_closed: bool,
    /// The app has translated a page at least once.
    #[serde(skip)]
    pub translated_once: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self { source: Language::Ja, target: Language::Vi, interface: Interface::Vi, theme: Theme::Auto, guide_closed: false, translated_once: false }
    }
}

impl Preferences {
    /// # Errors
    /// The comic's language is not one the text reader reads, or the
    /// translation would be into the same language.
    pub fn check(&self) -> Result<(), PreferencesError> {
        if !READABLE.contains(&self.source) {
            return Err(PreferencesError::Unreadable);
        }
        if self.target == self.source {
            return Err(PreferencesError::SameLanguage);
        }
        Ok(())
    }
}

/// The preferences, revision and intent timestamps as the window and browsers
/// see them. The default (revision 0) is older than any value a [`Store`]
/// hands out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Shared {
    #[serde(flatten)]
    pub preferences: Preferences,
    pub revision: u64,
    #[serde(rename = "changedAt")]
    pub stamps: Stamps,
}

#[derive(Debug, Error)]
pub enum PreferencesError {
    #[error("{}", say(&Text::TextReadingSupportsJapaneseOnlyNow))]
    Unreadable,
    #[error("{}", say(&Text::TranslationMustIntoAnotherLanguageThan))]
    SameLanguage,
    #[error("{}", say(&Text::CouldNotSavePreferences { reason: arg(&.0) }))]
    Write(std::io::Error),
    #[error("{}", say(&Text::AppClosingPreferencesNoLongerSaved))]
    Closed,
    #[error("{}", say(&Text::PreferenceTimestampFutureNotApplied))]
    Future,
    #[error("{}", say(&Text::SystemClockInvalidPreferencesCouldNot))]
    Clock,
}

/// The file's fields spelled out: serde refuses unknown fields only without `flatten`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct File {
    schema_version: u32,
    source: Language,
    target: Language,
    interface: Interface,
    theme: Theme,
    // Missing in older preferences files that predate the guide.
    #[serde(default)]
    guide_closed: bool,
    #[serde(default)]
    translated_once: bool,
    // Missing in legacy preferences.json: stamps start at 0.
    #[serde(default)]
    changed_at: Stamps,
}

/// Closing gate shared across every writer on [`Store`] so no preferences
/// write survives past shutdown.
#[derive(Default)]
struct Gate {
    closed: bool,
    in_flight: usize,
}

/// Decrements [`Gate::in_flight`] on every return path of a [`Store`] write.
struct InFlight<'a>(&'a Store);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut gate = self.0.gate.lock().unwrap_or_else(PoisonError::into_inner);
        gate.in_flight = gate.in_flight.saturating_sub(1);
        if gate.in_flight == 0 {
            self.0.drained.notify_all();
        }
    }
}

/// What the app should tell the user about the file it loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadNote {
    /// The file could not be read or checked; the defaults are used and the
    /// file is replaced at the next change.
    Unreadable(String),
    /// A click time in the file was later than the clock allows; that group's
    /// time was reset to 0 (the choice itself is kept).
    StampsReset,
}

impl LoadNote {
    /// The sentence for the window, naming `file`.
    #[must_use]
    pub fn message(&self, file: &str) -> String {
        match self {
            Self::Unreadable(problem) => say(&Text::CouldNotReadUsingDefaults { file: arg(&file), problem: arg(&problem) }),
            Self::StampsReset => say(&Text::TimeFutureClockMovedBackReset { file: arg(&file) }),
        }
    }
}

/// The single owner of the preferences in a running app.
pub struct Store {
    path: PathBuf,
    sender: watch::Sender<Shared>,
    gate: Mutex<Gate>,
    drained: Condvar,
    /// One update at a time, from reading the current value to publishing the
    /// new one. Readers never take it: they see the last published value, and
    /// the watch lock is held only for the moment of publishing.
    writing: Mutex<()>,
}

impl Store {
    /// Opens the preferences in `runtime`: reads [`path_in`] (`preferences-v2.json`
    /// when present, otherwise importing legacy `preferences.json` read-only with
    /// timestamps at `0`) and always writes changes to `preferences-v2.json`.
    /// The legacy file is never written or deleted.
    #[must_use]
    pub fn open(runtime: &Path) -> (Self, Option<LoadNote>) {
        Self::from_paths(&path_in(runtime), runtime.join(V2_FILE))
    }

    /// Reads `path`, or starts from the defaults when it is missing. A file
    /// that cannot be read or checked is replaced at the next change; the
    /// second value says why it was not used. Writes go back to `path`.
    #[must_use]
    pub fn load(path: PathBuf) -> (Self, Option<LoadNote>) {
        let read_path = path.clone();
        Self::from_paths(&read_path, path)
    }

    fn from_paths(read_path: &Path, write_path: PathBuf) -> (Self, Option<LoadNote>) {
        let legacy_import = read_path != write_path;
        let (preferences, stamps, problem) = match read(read_path) {
            Ok(Some((preferences, stamps))) => {
                let stamps = if legacy_import { Stamps::default() } else { stamps };
                let (stamps, problem) = bounded_stamps(stamps);
                (preferences, stamps, problem)
            }
            Ok(None) => (Preferences::default(), Stamps::default(), None),
            Err(problem) => (Preferences::default(), Stamps::default(), Some(LoadNote::Unreadable(problem))),
        };
        let (sender, _) = watch::channel(Shared { preferences, revision: 1, stamps });
        (
            Self {
                path: write_path,
                sender,
                gate: Mutex::new(Gate::default()),
                drained: Condvar::new(),
                writing: Mutex::new(()),
            },
            problem,
        )
    }

    #[must_use]
    pub fn get(&self) -> Shared {
        *self.sender.borrow()
    }

    /// Wakes on every change, wherever it came from.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Shared> {
        self.sender.subscribe()
    }

    /// Refuses every subsequent write with [`PreferencesError::Closed`] and
    /// waits at most `timeout` for in-flight updates to finish. Returns `true`
    /// once no update remains in flight.
    #[must_use]
    pub fn close(&self, timeout: Duration) -> bool {
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        gate.closed = true;
        if gate.in_flight == 0 {
            return true;
        }
        let (gate, _) = self
            .drained
            .wait_timeout_while(gate, timeout, |state| state.in_flight > 0)
            .unwrap_or_else(PoisonError::into_inner);
        gate.in_flight == 0
    }

    fn enter(&self, admit: impl FnOnce() -> bool) -> Result<InFlight<'_>, PreferencesError> {
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        if gate.closed || !admit() {
            return Err(PreferencesError::Closed);
        }
        gate.in_flight = gate.in_flight.saturating_add(1);
        Ok(InFlight(self))
    }

    /// Applies non-group edits (`theme`, `guide_closed`, `translated_once`),
    /// writes the file and tells every subscriber. Any change the closure made
    /// to a stamped group (`source`, `target`, `interface`) is reset to the
    /// current value: groups change only through [`Self::update_stamped`].
    ///
    /// Writes to disk: call it off the async runtime (`spawn_blocking`).
    ///
    /// # Errors
    /// [`PreferencesError`]: the store is closed, the result does not check, or
    /// the file was not written. Nothing changes then.
    pub fn update(&self, change: impl FnOnce(&mut Preferences)) -> Result<Shared, PreferencesError> {
        self.update_stamped(|| true, Intent::default(), change)
    }

    /// Applies `change` with per-group click timestamps in `intent`, writes the
    /// file when either preferences or timestamps changed, and tells every
    /// subscriber.
    ///
    /// Under the writing mutex:
    /// - Any stamp greater than `now_ms() + FUTURE_BOUND_MS` is refused with
    ///   [`PreferencesError::Future`] before anything changes.
    /// - For each group (`languages` = `source` + `target`; `interface`), if
    ///   `intent` carries `Some(t)` with `t > stored`, the group's fields from
    ///   `change` apply and the stored stamp advances to `t` even when the
    ///   value is unchanged; otherwise (`None` or `t <= stored`) the group's
    ///   fields are reset to the current value.
    /// - Non-group fields (`theme`, `guide_closed`, `translated_once`) apply
    ///   unconditionally.
    ///
    /// `admit` is asked while the closing gate is held, so an update it admits
    /// is one [`Self::close`] waits for, and one it refuses writes nothing.
    ///
    /// Writes to disk: call it off the async runtime (`spawn_blocking`).
    ///
    /// # Errors
    /// [`PreferencesError::Closed`] when closed or `admit` refuses;
    /// [`PreferencesError::Future`] or [`PreferencesError::Clock`] on an
    /// invalid timestamp or clock; [`PreferencesError::Unreadable`] or
    /// [`PreferencesError::SameLanguage`] if the result does not check;
    /// [`PreferencesError::Write`] if saving fails. Nothing changes on error.
    pub fn update_stamped(
        &self,
        admit: impl FnOnce() -> bool,
        intent: Intent,
        change: impl FnOnce(&mut Preferences),
    ) -> Result<Shared, PreferencesError> {
        let _in_flight = self.enter(admit)?;
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let mut max_allowed = None;
        if intent.languages.is_some() || intent.interface.is_some() {
            let limit = now_ms()?.saturating_add(FUTURE_BOUND_MS);
            if intent.languages.is_some_and(|stamp| stamp > limit)
                || intent.interface.is_some_and(|stamp| stamp > limit)
            {
                return Err(PreferencesError::Future);
            }
            max_allowed = Some(limit);
        }
        // Only updates holding `writing` publish: the value read here stays
        // current until the publish below.
        let current = self.get();
        let mut next = current.preferences;
        change(&mut next);
        let mut stamps = current.stamps;
        // A stored time later than the clock allows (loaded while the clock
        // was unreadable) never outranks a real click: it counts as 0.
        if let Some(limit) = max_allowed {
            if stamps.languages > limit {
                stamps.languages = 0;
            }
            if stamps.interface > limit {
                stamps.interface = 0;
            }
        }
        match intent.languages {
            Some(stamp) if stamp > stamps.languages => stamps.languages = stamp,
            _ => {
                next.source = current.preferences.source;
                next.target = current.preferences.target;
            }
        }
        match intent.interface {
            Some(stamp) if stamp > stamps.interface => stamps.interface = stamp,
            _ => next.interface = current.preferences.interface,
        }
        if next == current.preferences && stamps == current.stamps {
            return Ok(current);
        }
        next.check()?;
        write(&self.path, next, stamps).map_err(PreferencesError::Write)?;
        let committed = Shared { preferences: next, revision: current.revision.saturating_add(1), stamps };
        self.sender.send_replace(committed);
        Ok(committed)
    }

    /// Sets the first-start interface language detected from the operating
    /// system without advancing [`Stamps::interface`] (stamp stays `0`, a
    /// default rather than a user choice). Does nothing once any interface
    /// choice has been stamped (`stamps.interface > 0`), so a default can never
    /// overwrite a user choice.
    ///
    /// Writes to disk when the value changes: call it off the async runtime.
    ///
    /// # Errors
    /// [`PreferencesError::Closed`] when the store is closed, or
    /// [`PreferencesError::Write`] when saving fails.
    pub fn init_interface(&self, interface: Interface) -> Result<Shared, PreferencesError> {
        let _in_flight = self.enter(|| true)?;
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let current = self.get();
        if current.stamps.interface > 0 || current.preferences.interface == interface {
            return Ok(current);
        }
        let mut next = current.preferences;
        next.interface = interface;
        next.check()?;
        write(&self.path, next, current.stamps).map_err(PreferencesError::Write)?;
        let committed = Shared { preferences: next, revision: current.revision.saturating_add(1), stamps: current.stamps };
        self.sender.send_replace(committed);
        Ok(committed)
    }
}

/// A stamp from the file later than the clock allows (a file edited by hand,
/// or a clock moved back since) would make every later choice of that group
/// look older: it is reset to 0 for the group, with a message.
fn bounded_stamps(stamps: Stamps) -> (Stamps, Option<LoadNote>) {
    let Ok(now) = now_ms() else { return (stamps, None) };
    let limit = now.saturating_add(FUTURE_BOUND_MS);
    let mut bounded = stamps;
    if bounded.languages > limit {
        bounded.languages = 0;
    }
    if bounded.interface > limit {
        bounded.interface = 0;
    }
    let note = (bounded != stamps).then_some(LoadNote::StampsReset);
    (bounded, note)
}

fn read(path: &Path) -> Result<Option<(Preferences, Stamps)>, String> {
    let Some(bytes) = fsx::read_limited(path, MAX_FILE).map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    let file: File = serde_json::from_slice(fsx::strip_bom(&bytes)).map_err(|error| error.to_string())?;
    if file.schema_version != SCHEMA_VERSION {
        return Err(format!("schema {}", file.schema_version));
    }
    let preferences = Preferences {
        source: file.source,
        target: file.target,
        interface: file.interface,
        theme: file.theme,
        guide_closed: file.guide_closed,
        translated_once: file.translated_once,
    };
    preferences.check().map_err(|error| error.to_string())?;
    Ok(Some((preferences, file.changed_at)))
}

fn write(path: &Path, preferences: Preferences, changed_at: Stamps) -> std::io::Result<()> {
    let file = File {
        schema_version: SCHEMA_VERSION,
        source: preferences.source,
        target: preferences.target,
        interface: preferences.interface,
        theme: preferences.theme,
        guide_closed: preferences.guide_closed,
        translated_once: preferences.translated_once,
        changed_at,
    };
    let bytes = serde_json::to_vec_pretty(&file).map_err(std::io::Error::other)?;
    fsx::write_atomic(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_means_the_defaults_and_a_change_is_written_once() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("preferences.json");
        let (store, problem) = Store::load(path.clone());
        assert!(problem.is_none());
        assert_eq!(store.get(), Shared { preferences: Preferences::default(), revision: 1, stamps: Stamps::default() });

        let changes = store.subscribe();
        let stamp = now_ms().unwrap().saturating_sub(1_000);
        let shared = store
            .update_stamped(|| true, Intent { languages: Some(stamp), interface: None }, |p| p.target = Language::En)
            .unwrap();
        assert_eq!((shared.preferences.target, shared.revision, shared.stamps.languages), (Language::En, 2, stamp));
        assert!(changes.has_changed().unwrap());
        // The same stamp again: no write, no new revision.
        assert_eq!(
            store.update_stamped(|| true, Intent { languages: Some(stamp), interface: None }, |p| p.target = Language::En).unwrap().revision,
            2,
        );

        let (again, _) = Store::load(path);
        assert_eq!(again.get().preferences.target, Language::En);
        assert_eq!(again.get().stamps.languages, stamp);
    }

    #[test]
    fn a_change_that_does_not_check_leaves_everything_as_it_was() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("preferences.json");
        let (store, _) = Store::load(path.clone());
        let stamp = now_ms().unwrap().saturating_sub(1_000);
        let languages = Intent { languages: Some(stamp), interface: None };
        assert!(matches!(store.update_stamped(|| true, languages, |p| p.source = Language::Ko), Err(PreferencesError::Unreadable)));
        assert!(matches!(store.update_stamped(|| true, languages, |p| p.target = Language::Ja), Err(PreferencesError::SameLanguage)));
        assert_eq!(store.get().revision, 1);
        assert_eq!(store.get().stamps, Stamps::default());
        assert!(!path.exists());
    }

    #[test]
    fn a_broken_or_foreign_file_is_reported_and_not_used() {
        let folder = tempfile::tempdir().unwrap();
        for bad in [
            r#"{"schemaVersion":1,"source":"ja","target":"vi","interface":"vi","theme":"auto","extra":1}"#,
            r#"{"schemaVersion":1,"source":"ja","target":"vi","interface":"vi","theme":"auto","changedAt":{"languages":1,"interface":0,"extra":2}}"#,
            "not json",
            r#"{"schemaVersion":2,"source":"ja","target":"vi","interface":"vi","theme":"auto"}"#,
            r#"{"schemaVersion":1,"source":"ja","target":"ja","interface":"vi","theme":"auto"}"#,
        ] {
            let path = folder.path().join("preferences.json");
            std::fs::write(&path, bad).unwrap();
            let (store, problem) = Store::load(path);
            assert!(problem.is_some(), "{bad}");
            assert_eq!(store.get().preferences, Preferences::default());
        }
        let path = folder.path().join("good.json");
        std::fs::write(&path, r#"{"schemaVersion":1,"source":"ja","target":"en","interface":"en","theme":"dark"}"#).unwrap();
        let (store, problem) = Store::load(path);
        assert!(problem.is_none());
        // An older file with no guide fields: the guide shows, nothing translated yet.
        assert_eq!(store.get().preferences, Preferences { source: Language::Ja, target: Language::En, interface: Interface::En, theme: Theme::Dark, ..Preferences::default() });
        assert_eq!(store.get().stamps, Stamps::default());
    }

    #[test]
    fn the_guide_state_is_kept() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("preferences.json");
        let (store, _) = Store::load(path.clone());
        store.update(|p| p.translated_once = true).unwrap();
        store.update(|p| p.guide_closed = true).unwrap();
        let (again, problem) = Store::load(path);
        assert!(problem.is_none());
        assert!(again.get().preferences.guide_closed && again.get().preferences.translated_once);
    }

    #[test]
    fn init_interface_sets_default_with_zero_stamp_and_yields_to_user_choice() {
        let folder = tempfile::tempdir().unwrap();
        let (store, problem) = Store::open(folder.path());
        assert!(problem.is_none());

        let init = store.init_interface(Interface::En).unwrap();
        assert_eq!(init.preferences.interface, Interface::En);
        assert_eq!(init.stamps.interface, 0);
        assert_eq!(init.revision, 2);

        // Any positive user stamp supersedes the stamp-0 default.
        let stamp = now_ms().unwrap().saturating_sub(2_000);
        let chosen = store
            .update_stamped(|| true, Intent { languages: None, interface: Some(stamp) }, |p| p.interface = Interface::Vi)
            .unwrap();
        assert_eq!(chosen.preferences.interface, Interface::Vi);
        assert_eq!(chosen.stamps.interface, stamp);

        // Once stamped, init_interface cannot overwrite the user choice.
        let ignored = store.init_interface(Interface::En).unwrap();
        assert_eq!(ignored.preferences.interface, Interface::Vi);
        assert_eq!(ignored.stamps.interface, stamp);
    }
}
