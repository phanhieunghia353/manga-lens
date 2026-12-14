//! The app's own log: English lines in `.runtime/logs/manga-lens.log`,
//! at most two files of [`LogConfig::max_bytes`], written by one background
//! thread. Nothing here can block a caller or fail an operation: a line that
//! does not fit the queue is dropped and counted, and a write error stops the
//! writer for the session ([`LogHandle::failed`]).
//!
//! What is written: app events and errors at INFO, WARN and ERROR (start, model
//! loading and device, Save steps, pairing events, API errors without content).
//! What is never written: keys or any secret, images, recognised text,
//! translations, prompts, page addresses; the user's home folder is written as
//! `%USERPROFILE%`. Every line is rendered in English
//! ([`manga_lens_core::i18n::render_in`]), whatever the interface language.
//! The user can turn it off ([`set_off`]) and delete it ([`LogHandle::delete`]).

use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use manga_lens_core::i18n::{self, Lang};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};

/// The app's log file inside the log folder.
pub const FILE: &str = "manga-lens.log";
/// The previous log file, replaced at each rotation.
pub const PREVIOUS: &str = "manga-lens.log.1";
/// Marker inside the app's runtime folder: present = logging is off.
pub const OFF_MARKER: &str = "logs-off";
/// No line is longer than this (bytes, before the newline).
pub const MAX_LINE: usize = 2048;

/// Where and how much to log.
#[derive(Clone, Debug)]
pub struct LogConfig {
    /// The log folder (`.runtime/logs`).
    pub dir: PathBuf,
    /// The user's home folder, written as `%USERPROFILE%`.
    pub home: Option<PathBuf>,
    /// Size of one file before it rotates.
    pub max_bytes: u64,
    /// Lines waiting for the writer; more are dropped.
    pub queue: usize,
    /// Whether lines are written at all.
    pub enabled: bool,
}

impl LogConfig {
    /// 1 MiB per file, 256 queued lines, home from `USERPROFILE`, on.
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, home: std::env::var_os("USERPROFILE").map(PathBuf::from), max_bytes: 1024 * 1024, queue: 256, enabled: true }
    }
}

/// Whether logging was turned off in `runtime` (the app's `.runtime` folder).
#[must_use]
pub fn is_off(runtime: &Path) -> bool {
    runtime.join(OFF_MARKER).is_file()
}

/// Whether an event comes from Manga Lens itself: its crates (`manga_lens_*`)
/// or its two programs. Events of dependencies are never written, whatever
/// they hold (a privacy boundary: only reviewed call sites reach the log).
fn own(target: &str) -> bool {
    target.starts_with("manga_lens_")
        || ["MangaLens", "Uninstall"].iter().any(|program| target == *program || target.strip_prefix(program).is_some_and(|rest| rest.starts_with("::")))
}

/// The System page's on/off switch. Each click records the latest choice
/// ([`Self::want`]); [`Self::apply`] applies the latest recorded choice under
/// one lock, so clicks applied by different threads in any order end in the
/// last choice made.
pub struct Switch {
    handle: LogHandle,
    runtime: PathBuf,
    wanted: AtomicBool,
    lock: Mutex<()>,
}

impl Switch {
    #[must_use]
    pub fn new(handle: LogHandle, runtime: PathBuf) -> Self {
        let wanted = AtomicBool::new(handle.enabled());
        Self { handle, runtime, wanted, lock: Mutex::new(()) }
    }

    /// Records the latest choice (cheap: the window thread calls it).
    pub fn want(&self, on: bool) {
        self.wanted.store(on, Ordering::SeqCst);
    }

    /// Applies the latest recorded choice (marker file, then the writer) and
    /// returns it.
    ///
    /// # Errors
    /// The marker file could not be written or removed; nothing changed.
    pub fn apply(&self) -> io::Result<bool> {
        let _turn = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let on = self.wanted.load(Ordering::SeqCst);
        set_off(&self.runtime, !on)?;
        self.handle.set_enabled(on);
        Ok(on)
    }

    /// Whether lines are written now.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.handle.enabled()
    }
}

/// Turns logging off (`true`) or on, for this and later starts.
///
/// # Errors
/// The marker file could not be written or removed.
pub fn set_off(runtime: &Path, off: bool) -> io::Result<()> {
    let marker = runtime.join(OFF_MARKER);
    if off {
        fs::create_dir_all(runtime)?;
        fs::write(marker, b"Manga Lens writes no log while this file exists.\n")
    } else {
        match fs::remove_file(marker) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

enum Item {
    Line(String),
    Enable(bool),
    /// Answers whether everything queued so far is on disk.
    Flush(mpsc::Sender<bool>),
    Delete(mpsc::Sender<io::Result<()>>),
}

struct Shared {
    sender: mpsc::Sender<Item>,
    enabled: AtomicBool,
    queued: AtomicUsize,
    capacity: usize,
    dropped: AtomicU64,
    failed: AtomicBool,
    home: Vec<String>,
}

/// A [`Subscriber`] writing the app's log. Install it once
/// (`tracing::subscriber::set_global_default`).
pub struct Logger {
    shared: Arc<Shared>,
}

/// Controls the log from the app (System page) and waits for it at exit.
#[derive(Clone)]
pub struct LogHandle {
    shared: Arc<Shared>,
}

impl Logger {
    /// Starts the writer thread (thread `manga-lens-log`). The folder is
    /// created by the writer; a folder that cannot be created only marks the
    /// log failed.
    ///
    /// # Errors
    /// The thread could not be started.
    pub fn new(config: LogConfig) -> io::Result<(Self, LogHandle)> {
        let (sender, receiver) = mpsc::channel();
        let home = config.home.iter().flat_map(|home| home_forms(home)).collect();
        let shared = Arc::new(Shared {
            sender,
            enabled: AtomicBool::new(config.enabled),
            queued: AtomicUsize::new(0),
            capacity: config.queue.max(1),
            dropped: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            home,
        });
        let writer = Writer { dir: config.dir, max_bytes: config.max_bytes.max(1), file: None, written: 0, reported_dropped: 0, shared: Arc::clone(&shared) };
        thread::Builder::new().name("manga-lens-log".to_owned()).spawn(move || writer.run(&receiver))?;
        Ok((Self { shared: Arc::clone(&shared) }, LogHandle { shared }))
    }
}

/// The home folder as it can appear in a line: with `\` and with `/`.
fn home_forms(home: &Path) -> Vec<String> {
    let text = home.to_string_lossy().trim_end_matches(['\\', '/']).to_owned();
    if text.len() < 3 {
        return Vec::new();
    }
    let slashed = text.replace('\\', "/");
    if slashed == text { vec![text] } else { vec![text, slashed] }
}

impl LogHandle {
    /// Turns writing on or off at once (the marker file is [`set_off`]'s job).
    pub fn set_enabled(&self, enabled: bool) {
        self.shared.enabled.store(enabled, Ordering::Release);
        if self.shared.sender.send(Item::Enable(enabled)).is_err() {
            self.shared.failed.store(true, Ordering::Release);
        }
    }

    /// Whether lines are written.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.shared.enabled.load(Ordering::Acquire)
    }

    /// Deletes the app's log files (`manga-lens.log` and `.1`), not the
    /// workers' own logs.
    ///
    /// # Errors
    /// A file could not be deleted, or the writer did not answer in 5 s.
    pub fn delete(&self) -> io::Result<()> {
        let (reply, answer) = mpsc::channel();
        self.shared.sender.send(Item::Delete(reply)).map_err(|_| io::Error::other("log writer stopped"))?;
        answer.recv_timeout(Duration::from_secs(5)).map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "log writer did not answer"))?
    }

    /// Waits at most `timeout` until every line queued so far is on disk.
    #[must_use]
    pub fn flush(&self, timeout: Duration) -> bool {
        let (reply, answer) = mpsc::channel();
        self.shared.sender.send(Item::Flush(reply)).is_ok() && answer.recv_timeout(timeout).unwrap_or(false)
    }

    /// Lines dropped because the queue was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Acquire)
    }

    /// Whether the writer stopped after a write error (nothing more is written
    /// this session).
    #[must_use]
    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }
}

impl Subscriber for Logger {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if *metadata.level() <= Level::INFO && own(metadata.target()) { Interest::sometimes() } else { Interest::never() }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= Level::INFO && own(metadata.target()) && self.shared.enabled.load(Ordering::Relaxed) && !self.shared.failed.load(Ordering::Relaxed)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::INFO)
    }

    // The code uses no spans: they carry nothing to the log.
    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let shared = &self.shared;
        // The slot is taken before the line is made, so callers racing past a
        // separate check can never push the queue over its capacity.
        if shared.queued.fetch_add(1, Ordering::AcqRel) >= shared.capacity {
            shared.queued.fetch_sub(1, Ordering::AcqRel);
            shared.dropped.fetch_add(1, Ordering::AcqRel);
            return;
        }
        // Rendered here, on the caller's thread, in English: every localized
        // error's `Display` gives its English text.
        let line = i18n::render_in(Lang::En, || format_line(SystemTime::now(), event.metadata(), &Fields::of(event), &shared.home));
        if shared.sender.send(Item::Line(line)).is_err() {
            shared.queued.fetch_sub(1, Ordering::AcqRel);
            shared.failed.store(true, Ordering::Release);
        }
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

/// The message and the `key=value` fields of one event.
#[derive(Default)]
struct Fields {
    message: String,
    rest: String,
}

impl Fields {
    fn of(event: &Event<'_>) -> Self {
        let mut fields = Self::default();
        event.record(&mut fields);
        fields
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            // Writing to a String cannot fail.
            if write!(self.rest, " {}={value}", field.name()).is_err() {
                self.rest.push_str(" ?");
            }
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let written = if field.name() == "message" { write!(self.message, "{value:?}") } else { write!(self.rest, " {}={value:?}", field.name()) };
        if written.is_err() {
            self.rest.push_str(" ?");
        }
    }
}

fn format_line(now: SystemTime, metadata: &Metadata<'_>, fields: &Fields, home: &[String]) -> String {
    let mut line = format!("{} {} {}: {}{}", timestamp(now), metadata.level(), metadata.target(), fields.message, fields.rest);
    for form in home {
        line = replace_ignore_ascii_case(&line, form, "%USERPROFILE%");
    }
    let line = line.replace("\r\n", "\\n").replace(['\r', '\n'], "\\n");
    cap(line, MAX_LINE)
}

/// `text` with every `needle` (ASCII letters in any case) replaced by `with`.
fn replace_ignore_ascii_case(text: &str, needle: &str, with: &str) -> String {
    let (hay, pat) = (text.as_bytes(), needle.as_bytes());
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    let mut i = 0;
    while i + pat.len() <= hay.len() {
        let matched = hay.get(i..i + pat.len()).is_some_and(|window| window.eq_ignore_ascii_case(pat));
        if matched && text.is_char_boundary(i) && text.is_char_boundary(i + pat.len()) {
            out.push_str(text.get(start..i).unwrap_or_default());
            out.push_str(with);
            i += pat.len();
            start = i;
        } else {
            i += 1;
        }
    }
    out.push_str(text.get(start..).unwrap_or_default());
    out
}

/// At most `max` bytes, cut at a character boundary.
fn cap(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let end = text.char_indices().map(|(index, _)| index).take_while(|index| *index <= max).last().unwrap_or(0);
    text.get(..end).unwrap_or_default().to_owned()
}

/// `2026-12-10T09:12:33.123Z` (UTC).
fn timestamp(now: SystemTime) -> String {
    let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z", rest / 3600, rest % 3600 / 60, rest % 60, since.subsec_millis())
}

/// Calendar date of a day count since 1970-01-01 (H. Hinnant's algorithm,
/// days after the epoch only).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

struct Writer {
    dir: PathBuf,
    max_bytes: u64,
    file: Option<File>,
    written: u64,
    reported_dropped: u64,
    shared: Arc<Shared>,
}

impl Writer {
    fn run(mut self, receiver: &mpsc::Receiver<Item>) {
        for item in receiver {
            match item {
                Item::Line(line) => {
                    self.shared.queued.fetch_sub(1, Ordering::AcqRel);
                    if self.shared.enabled.load(Ordering::Acquire) && !self.shared.failed.load(Ordering::Acquire) {
                        self.report_dropped();
                        self.write(&line);
                    }
                }
                Item::Enable(enabled) => {
                    if !enabled {
                        self.close();
                    }
                }
                Item::Flush(reply) => {
                    self.report_dropped();
                    if let Some(file) = self.file.as_mut()
                        && file.flush().is_err()
                    {
                        self.fail();
                    }
                    // Done only when nothing failed. The caller may have stopped waiting.
                    reply.send(!self.shared.failed.load(Ordering::Acquire)).ok();
                }
                Item::Delete(reply) => {
                    self.close();
                    // Every file is tried; the first error is reported.
                    let current = remove_if_there(&self.dir.join(FILE));
                    let previous = remove_if_there(&self.dir.join(PREVIOUS));
                    reply.send(current.and(previous)).ok();
                }
            }
        }
        self.close();
    }

    fn report_dropped(&mut self) {
        let dropped = self.shared.dropped.load(Ordering::Acquire);
        if dropped > self.reported_dropped && self.shared.enabled.load(Ordering::Acquire) && !self.shared.failed.load(Ordering::Acquire) {
            let lines = dropped - self.reported_dropped;
            self.reported_dropped = dropped;
            let line = format!("{} WARN manga_lens::log: {lines} lines dropped (queue full)", timestamp(SystemTime::now()));
            self.write(&line);
        }
    }

    fn write(&mut self, line: &str) {
        let bytes = u64::try_from(line.len()).unwrap_or(u64::MAX).saturating_add(1);
        // Opened first, so a file left by an earlier start counts its size.
        if self.file.is_none() {
            self.open();
        }
        if self.file.is_some() && self.written > 0 && self.written.saturating_add(bytes) > self.max_bytes {
            // A failed rotation stops the writer: this line is not written either.
            if !self.rotate() {
                return;
            }
            self.open();
        }
        let Some(file) = self.file.as_mut() else { return };
        if writeln!(file, "{line}").is_err() {
            self.fail();
            return;
        }
        self.written = self.written.saturating_add(bytes);
    }

    fn open(&mut self) {
        let opened = fs::create_dir_all(&self.dir).and_then(|()| OpenOptions::new().create(true).append(true).open(self.dir.join(FILE)));
        match opened.and_then(|file| file.metadata().map(|metadata| (file, metadata.len()))) {
            Ok((file, len)) => {
                self.written = len;
                self.file = Some(file);
            }
            Err(_) => self.fail(),
        }
    }

    /// Moves the current file to the previous one; `false` (and the writer
    /// stopped) when that fails.
    fn rotate(&mut self) -> bool {
        self.close();
        let (current, previous) = (self.dir.join(FILE), self.dir.join(PREVIOUS));
        if remove_if_there(&previous).and_then(|()| fs::rename(&current, &previous)).is_err() {
            self.fail();
            return false;
        }
        true
    }

    fn close(&mut self) {
        if let Some(mut file) = self.file.take()
            && file.flush().is_err()
        {
            self.shared.failed.store(true, Ordering::Release);
        }
        self.written = 0;
    }

    fn fail(&mut self) {
        self.file = None;
        self.shared.failed.store(true, Ordering::Release);
    }
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates_and_timestamps() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(20_797), (2026, 12, 10));
        assert_eq!(timestamp(UNIX_EPOCH + Duration::from_millis(1_796_900_000_123)), "2026-12-10T10:53:20.123Z");
    }

    #[test]
    fn replace_and_cap() {
        assert_eq!(replace_ignore_ascii_case(r"a C:\Users\Someone\x c:\users\someone\y", r"C:\Users\Someone", "%H%"), r"a %H%\x %H%\y");
        assert_eq!(cap("ăăă".to_owned(), 3), "ă");
        assert_eq!(home_forms(Path::new(r"C:\Users\Someone\")), vec![r"C:\Users\Someone".to_owned(), "C:/Users/Someone".to_owned()]);
    }
}
