//! Daily token budget for the "translate with your own API key" mode.
//!
//! - Check and reserve are one atomic step under a mutex: roll the
//!   calendar day if needed, check `used + held + tokens <= cap`, append the
//!   hold, and persist via [`crate::fsx::write_atomic`] before returning [`Hold`].
//!   If writing fails, no [`Hold`] is returned and nothing may be sent.
//! - [`estimate`] gives a conservative upper bound
//!   `body_bytes + max_tokens + 16 * messages` (saturating, as `u64`).
//! - Unreported usage, errors, cancellations, panics, or crashes count
//!   the reserved amount as used: `Hold::settle(Some(n))` adds `n` (even when
//!   larger than reserved); `Hold::settle(None)` and `Drop` without settling
//!   add the reserved amount and mark `estimated` (logging write errors with
//!   `tracing::warn!`, never panicking); [`Budget::load`] folds any holds left
//!   on disk from an earlier run into `used` and sets `estimated`.
//! - Counts are kept per local calendar [`Day`] for `[today-2,
//!   today+2]`; what counts against today's cap is the spend and holds of
//!   `[today, today+2]` (spend recorded on a later day happened under a clock
//!   that was ahead, so moving the clock back never gives a fresh cap). A
//!   genuine new day starts at 0. A hold is charged to the day it was reserved
//!   on; a hold whose day left the window settles to nothing.
//! - Fail closed: an unreadable, malformed, unknown-field, bad-day,
//!   duplicate-day, duplicate-hold, or over-64 KiB file spends today
//!   (`used = u64::MAX`, `held = 0`, `estimated = true`, `reserve` returns
//!   [`BudgetError::Unreadable`]) and the two days before it (a clock moved
//!   back); a genuine new day starts fresh and rewrites the file. A missing
//!   file starts at 0.
//! - `cap: None` never refuses a reservation, while still recording usage.
//! - At most [`MAX_HOLDS`] (32) concurrent holds; another returns
//!   [`BudgetError::Busy`].
//! - Errors are typed with `thiserror`; no panicking or lossy casts in product code.

use crate::text::{Text, arg, say};
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::fsx;

/// Usage ledger filename inside the app's private data folder.
pub const FILE: &str = "api-usage.json";
/// Maximum number of concurrent in-flight holds allowed at once.
pub const MAX_HOLDS: usize = 32;
/// Upper bound on `api-usage.json` size (64 KiB).
const MAX_BYTES: u64 = 64 * 1024;

/// A calendar day; serialized as `"YYYY-MM-DD"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
#[expect(clippy::struct_field_names, reason = "year, month and day are the names of a date's parts")]
pub struct Day {
    year: u16,
    month: u8,
    day: u8,
}

impl Day {
    const fn days_in_month(year: u16, month: u8) -> u8 {
        let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        match month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        }
    }

    /// Builds a calendar day when `year <= 9999` and `month`/`day` name a real
    /// day of the Gregorian calendar (no February 30).
    #[must_use]
    pub const fn new(year: u16, month: u8, day: u8) -> Option<Self> {
        let last = Self::days_in_month(year, month);
        if year <= 9999 && matches!(month, 1..=12) && day >= 1 && day <= last {
            Some(Self { year, month, day })
        } else {
            None
        }
    }

    /// The calendar day after `self`, saturating at `9999-12-31`.
    #[must_use]
    pub const fn next(self) -> Self {
        let last = Self::days_in_month(self.year, self.month);
        if self.day < last {
            Self { year: self.year, month: self.month, day: self.day + 1 }
        } else if self.month < 12 {
            Self { year: self.year, month: self.month + 1, day: 1 }
        } else if self.year < 9999 {
            Self { year: self.year + 1, month: 1, day: 1 }
        } else {
            self
        }
    }

    /// The calendar day before `self`, saturating at `0000-01-01`.
    #[must_use]
    pub const fn prev(self) -> Self {
        if self.day > 1 {
            Self { year: self.year, month: self.month, day: self.day - 1 }
        } else if self.month > 1 {
            Self { year: self.year, month: self.month - 1, day: Self::days_in_month(self.year, self.month - 1) }
        } else if self.year > 0 {
            Self { year: self.year - 1, month: 12, day: 31 }
        } else {
            self
        }
    }

    /// Today's local calendar day from `manga_lens_sys::local_date()`, falling
    /// back to `1970-01-01` if the OS reports an invalid date.
    #[must_use]
    pub fn today() -> Self {
        let (year, month, day) = manga_lens_sys::local_date();
        Self::new(year, month, day).unwrap_or(Self { year: 1970, month: 1, day: 1 })
    }
}

impl fmt::Display for Day {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl From<Day> for String {
    fn from(day: Day) -> Self {
        day.to_string()
    }
}

impl TryFrom<String> for Day {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        parse_day(&value).ok_or("expected YYYY-MM-DD")
    }
}

fn parse_day(text: &str) -> Option<Day> {
    let (year_str, rest) = text.split_once('-')?;
    let (month_str, day_str) = rest.split_once('-')?;
    if year_str.len() != 4 || month_str.len() != 2 || day_str.len() != 2 {
        return None;
    }
    if !year_str.bytes().all(|b| b.is_ascii_digit())
        || !month_str.bytes().all(|b| b.is_ascii_digit())
        || !day_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let year: u16 = year_str.parse().ok()?;
    let month: u8 = month_str.parse().ok()?;
    let day: u8 = day_str.parse().ok()?;
    Day::new(year, month, day)
}

/// Conservative upper-bound token estimate for one request:
/// `body_bytes + max_tokens + 16 * messages`, saturating on overflow.
#[must_use]
pub fn estimate(body_bytes: usize, max_tokens: u32, messages: usize) -> u64 {
    let body = u64::try_from(body_bytes).unwrap_or(u64::MAX);
    let max = u64::from(max_tokens);
    let overhead = u64::try_from(messages).unwrap_or(u64::MAX).saturating_mul(16);
    body.saturating_add(max).saturating_add(overhead)
}

/// What the window shows: tokens used today, held now, and whether any count is
/// an estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub used: u64,
    pub held: u64,
    pub estimated: bool,
}

/// Errors returned by [`Budget::reserve`] and [`Hold::settle`].
#[derive(Debug, Error)]
pub enum BudgetError {
    #[error("{}", say(&Text::TodaySCapTokensReached { cap: arg(&.cap) }))]
    Cap { cap: u64 },
    #[error("{}", say(&Text::CountTokensUsedCouldNotRead))]
    Unreadable,
    #[error("{}", say(&Text::TooManyApiRequestsAtOnce))]
    Busy,
    #[error("{}", say(&Text::CouldNotRecordTokensUsed { e0: arg(&.0) }))]
    Io(#[from] io::Error),
}

/// A hold as written in the file, under the bucket of its own day.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldRecord {
    id: String,
    tokens: u64,
}

/// The ledger file. The top-level fields are the bucket of `day` (the day of
/// the write); `others` holds the other kept days and is left out when empty,
/// so a ledger with one day keeps the single-day format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskState {
    day: Day,
    used: u64,
    estimated: bool,
    holds: Vec<HoldRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    others: Vec<DiskBucket>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskBucket {
    day: Day,
    used: u64,
    estimated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    holds: Vec<HoldRecord>,
}

/// Tokens recorded for one calendar day.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Bucket {
    used: u64,
    estimated: bool,
}

/// A reservation in flight, charged to the day it was made on.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LiveHold {
    id: String,
    tokens: u64,
    day: Day,
}

/// The ledger: per-day buckets near today, the holds in flight, and the day
/// whose count could not be read or written (fail closed for that day and the
/// two days before it).
#[derive(Clone, Debug, Default)]
struct State {
    buckets: BTreeMap<Day, Bucket>,
    holds: Vec<LiveHold>,
    unreadable: Option<Day>,
}

/// Days kept around `today`: `[today-2, today+2]`.
fn kept(today: Day, day: Day) -> bool {
    day >= today.prev().prev() && day <= today.next().next()
}

/// Days whose spend counts against `today`'s cap: `[today, today+2]`. Spend
/// recorded on a later day happened under a clock that was ahead.
fn counted(today: Day, day: Day) -> bool {
    day >= today && day <= today.next().next()
}

impl State {
    fn fail_closed_for(day: Day) -> Self {
        Self { unreadable: Some(day), ..Self::default() }
    }

    /// Whether `today` must not spend: the unreadable day counts against it.
    fn blocked(&self, today: Day) -> bool {
        self.unreadable.is_some_and(|day| counted(today, day))
    }

    /// A copy keeping only what the window of `today` keeps. The unreadable
    /// mark stays while its day is kept (`[today-2, today+2]`), so a clock
    /// moved back onto a day it blocks is still blocked; it blocks only the
    /// days it counts against ([`Self::blocked`]).
    fn windowed(&self, today: Day) -> Self {
        Self {
            buckets: self.buckets.iter().filter(|(day, _)| kept(today, **day)).map(|(day, bucket)| (*day, *bucket)).collect(),
            holds: self.holds.iter().filter(|hold| kept(today, hold.day)).cloned().collect(),
            unreadable: self.unreadable.filter(|day| kept(today, *day)),
        }
    }

    /// Exact sums for the cap: `None` when they overflow.
    fn counted_sums(&self, today: Day) -> (Option<u64>, Option<u64>) {
        let used = self.buckets.iter().filter(|(day, _)| counted(today, **day)).try_fold(0_u64, |total, (_, bucket)| total.checked_add(bucket.used));
        let held = self.holds.iter().filter(|hold| counted(today, hold.day)).try_fold(0_u64, |total, hold| total.checked_add(hold.tokens));
        (used, held)
    }

    fn usage(&self, today: Day) -> Usage {
        if self.blocked(today) {
            return Usage { used: u64::MAX, held: 0, estimated: true };
        }
        let mut usage = Usage { used: 0, held: 0, estimated: false };
        for (_, bucket) in self.buckets.iter().filter(|(day, _)| counted(today, **day)) {
            usage.used = usage.used.saturating_add(bucket.used);
            usage.estimated |= bucket.estimated;
        }
        for hold in self.holds.iter().filter(|hold| counted(today, hold.day)) {
            usage.held = usage.held.saturating_add(hold.tokens);
        }
        usage
    }

    fn newest_day(&self) -> Option<Day> {
        let bucket = self.buckets.keys().next_back().copied();
        let hold = self.holds.iter().map(|hold| hold.day).max();
        bucket.max(hold)
    }
}

/// Reads a parsed file into a [`State`]: holds left from an earlier run are
/// folded into their own day as estimated. `None` on a duplicate day or hold
/// id (fail closed), checked before any windowing.
fn from_disk(disk: DiskState) -> Option<(State, bool)> {
    let main = DiskBucket { day: disk.day, used: disk.used, estimated: disk.estimated, holds: disk.holds };
    let mut buckets = BTreeMap::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut had_holds = false;
    for entry in std::iter::once(main).chain(disk.others) {
        let mut bucket = Bucket { used: entry.used, estimated: entry.estimated };
        for hold in entry.holds {
            if !ids.insert(hold.id) {
                return None;
            }
            had_holds = true;
            bucket.used = bucket.used.saturating_add(hold.tokens);
            bucket.estimated = true;
        }
        if buckets.insert(entry.day, bucket).is_some() {
            return None;
        }
    }
    Some((State { buckets, holds: Vec::new(), unreadable: None }, had_holds))
}

#[cfg(test)]
struct PauseHook(Mutex<Option<Box<dyn FnOnce() + Send>>>);

#[cfg(test)]
impl fmt::Debug for PauseHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PauseHook(..)")
    }
}

/// Persistent daily token budget backed by [`FILE`].
#[derive(Debug)]
pub struct Budget {
    file: PathBuf,
    state: Mutex<State>,
    /// Copy of the last committed state, updated under `state` (lock order:
    /// `state` -> `snapshot` only) so [`Self::usage`] never waits on disk I/O.
    snapshot: Mutex<State>,
    #[cfg(test)]
    pause_reserve: PauseHook,
    #[cfg(test)]
    pause_finish: PauseHook,
    #[cfg(test)]
    pause_write: PauseHook,
}

impl Budget {
    /// Loads the budget ledger from `runtime.join(FILE)` for `today`.
    ///
    /// Missing files start at 0; unreadable or invalid files fail closed for
    /// `today` (and the two days before it). Holds left on disk from an earlier
    /// run are folded into their own day with `estimated = true`; days outside
    /// `[today-2, today+2]` are dropped; a changed ledger is written back.
    #[must_use]
    pub fn load(runtime: &Path, today: Day) -> Arc<Self> {
        let file = runtime.join(FILE);
        let state = match fsx::read_limited(&file, MAX_BYTES) {
            Ok(None) => State::default(),
            // When an ancestor is a regular file, there is no ledger file yet;
            // reserve will fail with BudgetError::Io when trying to write.
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => State::default(),
            Err(error) => {
                tracing::warn!("could not read {}: {error}", file.display());
                State::fail_closed_for(today)
            }
            Ok(Some(bytes)) => match serde_json::from_slice::<DiskState>(fsx::strip_bom(&bytes)) {
                Err(error) => {
                    tracing::warn!("invalid {}: {error}", file.display());
                    State::fail_closed_for(today)
                }
                Ok(disk) => match from_disk(disk) {
                    None => {
                        tracing::warn!("invalid {}: a day or a hold appears twice", file.display());
                        State::fail_closed_for(today)
                    }
                    Some((read, had_holds)) => {
                        let state = read.windowed(today);
                        if (had_holds || state.buckets.len() != read.buckets.len())
                            && let Err(error) = write_disk(&file, today, &state)
                        {
                            tracing::warn!("could not rewrite recovered holds in {}: {error}", file.display());
                        }
                        state
                    }
                },
            },
        };
        let snapshot = state.clone();
        Arc::new(Self {
            file,
            state: Mutex::new(state),
            snapshot: Mutex::new(snapshot),
            #[cfg(test)]
            pause_reserve: PauseHook(Mutex::new(None)),
            #[cfg(test)]
            pause_finish: PauseHook(Mutex::new(None)),
            #[cfg(test)]
            pause_write: PauseHook(Mutex::new(None)),
        })
    }

    #[cfg(test)]
    /// Runs `hook` once during the next `reserve`, after the hold is persisted
    /// on disk and the mutex is released, before `Hold` is returned.
    pub(crate) fn pause_next_reserve(&self, hook: impl FnOnce() + Send + 'static) {
        *self.pause_reserve.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    /// Runs `hook` once at the start of the next [`Hold::settle`] or unsettled
    /// [`Hold`] drop, before acquiring the ledger lock or writing to disk.
    pub(crate) fn pause_next_finish(&self, hook: impl FnOnce() + Send + 'static) {
        *self.pause_finish.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    /// Runs `hook` once during the next `reserve` or `finish_hold`, right before
    /// writing the ledger to disk while the state lock is held.
    pub fn pause_next_write(&self, hook: impl FnOnce() + Send + 'static) {
        *self.pause_write.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    /// Atomically checks the daily cap and concurrency limit for `today`,
    /// records a new hold on disk, and returns a [`Hold`]. Works on a copy of
    /// the ledger: any error leaves the ledger, its snapshot and the file as
    /// they were.
    ///
    /// # Errors
    /// - [`BudgetError::Unreadable`] when a day counted against `today` could not be read or written.
    /// - [`BudgetError::Busy`] when [`MAX_HOLDS`] are already in flight.
    /// - [`BudgetError::Cap`] when the counted spend + held + `tokens` exceeds `cap` (or overflows).
    /// - [`BudgetError::Io`] when persisting the ledger fails (no hold is kept).
    pub fn reserve(
        self: &Arc<Self>,
        tokens: u64,
        cap: Option<u64>,
        today: Day,
    ) -> Result<Hold, BudgetError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.blocked(today) {
            return Err(BudgetError::Unreadable);
        }
        let mut next = state.windowed(today);
        if next.holds.len() >= MAX_HOLDS {
            return Err(BudgetError::Busy);
        }
        let (used, held) = next.counted_sums(today);
        check_cap(used, held, tokens, cap)?;

        let id = Uuid::new_v4().simple().to_string();
        next.holds.push(LiveHold { id: id.clone(), tokens, day: today });
        next.buckets.entry(today).or_default();
        #[cfg(test)]
        if let Some(hook) = self.pause_write.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            hook();
        }
        write_disk(&self.file, today, &next)?;
        *state = next;
        self.publish_snapshot(&state);
        drop(state);
        #[cfg(test)]
        if let Some(hook) = self.pause_reserve.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            hook();
        }

        Ok(Hold {
            budget: Arc::clone(self),
            id,
            tokens,
            settled: false,
            unsent: false,
        })
    }

    /// Returns what counts against `today`'s cap: tokens used on days
    /// `[today, today+2]`, tokens held for them, and whether any count is an
    /// estimate; `used = u64::MAX` when such a day could not be read.
    ///
    /// Reads the last committed in-memory snapshot without taking the ledger
    /// lock, so it never waits on a disk write in [`Self::reserve`] or
    /// [`Hold::settle`].
    #[must_use]
    pub fn usage(&self, today: Day) -> Usage {
        self.snapshot.lock().unwrap_or_else(PoisonError::into_inner).usage(today)
    }

    fn publish_snapshot(&self, state: &State) {
        state.clone_into(&mut self.snapshot.lock().unwrap_or_else(PoisonError::into_inner));
    }

    fn finish_hold(&self, id: &str, reserved: u64, actual: Option<u64>) -> Result<(), BudgetError> {
        #[cfg(test)]
        if let Some(hook) = self.pause_finish.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            hook();
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // A hold dropped with its day (the clock moved more than two days)
        // adds nothing.
        let Some(index) = state.holds.iter().position(|hold| hold.id == id) else {
            return Ok(());
        };
        let mut next = state.clone();
        let hold = next.holds.remove(index);
        let bucket = next.buckets.entry(hold.day).or_default();
        bucket.used = bucket.used.saturating_add(actual.unwrap_or(reserved));
        if actual.is_none() {
            bucket.estimated = true;
        }
        // The file is not trusted for this day any more: keep the count in
        // memory only (the file still holds the reservation, which the next
        // load folds as estimated).
        if next.unreadable.is_some_and(|day| counted(hold.day, day)) {
            *state = next;
            self.publish_snapshot(&state);
            return Ok(());
        }
        let main = next.newest_day().unwrap_or(hold.day);
        #[cfg(test)]
        if let Some(hook) = self.pause_write.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            hook();
        }
        let written = write_disk(&self.file, main, &next);
        if let Err(error) = written {
            // The file still holds the reservation, which may be less than what
            // was really spent: stop sending for this day (fail closed).
            next.unreadable = Some(hold.day.max(main));
            *state = next;
            self.publish_snapshot(&state);
            return Err(BudgetError::Io(error));
        }
        *state = next;
        self.publish_snapshot(&state);
        Ok(())
    }
}

/// Tokens reserved for one in-flight request.
///
/// Dropping a [`Hold`] without calling [`Hold::settle`] counts its reserved
/// tokens as used and marks the ledger as estimated, unless
/// [`Hold::mark_unsent`] is active (in which case dropping releases the hold
/// at `0` without marking the ledger as estimated).
#[derive(Debug)]
pub struct Hold {
    budget: Arc<Budget>,
    id: String,
    tokens: u64,
    settled: bool,
    unsent: bool,
}

impl Hold {
    /// Number of tokens reserved by this hold.
    #[must_use]
    pub const fn tokens(&self) -> u64 {
        self.tokens
    }

    /// Marks this hold as not yet sent to the provider: dropping it without
    /// [`Self::settle`] releases the reservation at `0` without marking the
    /// ledger as estimated. Explicit [`Self::settle`] calls still record
    /// whatever `actual` value is passed.
    pub fn mark_unsent(&mut self) {
        self.unsent = true;
    }

    /// Marks this hold as in flight to the provider (the default after
    /// [`Budget::reserve`]): dropping it without [`Self::settle`] counts the
    /// full reserved estimate and marks the ledger as estimated.
    pub fn mark_sent(&mut self) {
        self.unsent = false;
    }

    /// Releases this hold and records `actual` tokens (or the reserved amount
    /// when `None`, marking the day's total as estimated) on the day it was
    /// reserved.
    ///
    /// # Errors
    /// [`BudgetError::Io`] if writing the updated ledger to disk fails.
    pub fn settle(mut self, actual: Option<u64>) -> Result<(), BudgetError> {
        self.settled = true;
        self.budget.finish_hold(&self.id, self.tokens, actual)
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let actual = self.unsent.then_some(0);
        if let Err(error) = self.budget.finish_hold(&self.id, self.tokens, actual) {
            tracing::warn!("could not record dropped api budget hold: {error}");
        }
    }
}

fn check_cap(used: Option<u64>, held: Option<u64>, tokens: u64, cap: Option<u64>) -> Result<(), BudgetError> {
    let Some(cap) = cap else {
        return Ok(());
    };
    let exact = used.zip(held).and_then(|(used, held)| used.checked_add(held)).and_then(|sum| sum.checked_add(tokens));
    match exact {
        Some(total) if total <= cap => Ok(()),
        _ => Err(BudgetError::Cap { cap }),
    }
}

/// Writes `state` with `main` as the top-level day: its bucket and holds at
/// the top, every other non-empty kept day in `others`.
fn write_disk(file: &Path, main: Day, state: &State) -> io::Result<()> {
    let holds_of = |day: Day| -> Vec<HoldRecord> {
        state.holds.iter().filter(|hold| hold.day == day).map(|hold| HoldRecord { id: hold.id.clone(), tokens: hold.tokens }).collect()
    };
    let top = state.buckets.get(&main).copied().unwrap_or_default();
    let mut days: Vec<Day> = state.buckets.keys().copied().chain(state.holds.iter().map(|hold| hold.day)).filter(|day| *day != main).collect();
    days.sort_unstable();
    days.dedup();
    let others = days
        .into_iter()
        .map(|day| {
            let bucket = state.buckets.get(&day).copied().unwrap_or_default();
            DiskBucket { day, used: bucket.used, estimated: bucket.estimated, holds: holds_of(day) }
        })
        .filter(|entry| entry.used > 0 || entry.estimated || !entry.holds.is_empty())
        .collect();
    let payload = DiskState { day: main, used: top.used, estimated: top.estimated, holds: holds_of(main), others };
    let bytes = serde_json::to_vec(&payload).map_err(io::Error::other)?;
    fsx::write_atomic(file, &bytes)
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;

    fn day(y: u16, m: u8, d: u8) -> Day {
        Day::new(y, m, d).unwrap()
    }

    #[test]
    fn concurrent_reserves_enforce_cap_atomically() {
        let folder = tempfile::tempdir().unwrap();
        let today = day(2026, 11, 28);
        std::fs::write(
            folder.path().join(FILE),
            br#"{"day":"2026-11-28","used":30,"estimated":false,"holds":[]}"#,
        )
        .unwrap();
        let budget = Budget::load(folder.path(), today);
        assert_eq!(budget.usage(today), Usage { used: 30, held: 0, estimated: false });

        let barrier = Barrier::new(3);
        let outcomes: Vec<Result<Hold, BudgetError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..3)
                .map(|_| {
                    let budget = Arc::clone(&budget);
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        budget.reserve(40, Some(100), today)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let mut ok_holds = Vec::new();
        let mut cap_errors = 0_usize;
        for outcome in outcomes {
            match outcome {
                Ok(hold) => ok_holds.push(hold),
                Err(BudgetError::Cap { cap: 100 }) => cap_errors += 1,
                Err(other) => panic!("unexpected error: {other}"),
            }
        }
        assert_eq!(ok_holds.len(), 1);
        assert_eq!(cap_errors, 2);
        assert_eq!(budget.usage(today), Usage { used: 30, held: 40, estimated: false });

        ok_holds.pop().unwrap().settle(Some(12)).unwrap();
        assert_eq!(budget.usage(today), Usage { used: 42, held: 0, estimated: false });
    }

    #[test]
    fn settle_actual_smaller_and_larger_than_reserved() {
        let folder = tempfile::tempdir().unwrap();
        let today = day(2026, 11, 28);
        let budget = Budget::load(folder.path(), today);

        let smaller = budget.reserve(40, Some(1000), today).unwrap();
        assert_eq!(smaller.tokens(), 40);
        assert_eq!(budget.usage(today), Usage { used: 0, held: 40, estimated: false });
        smaller.settle(Some(5)).unwrap();
        assert_eq!(budget.usage(today), Usage { used: 5, held: 0, estimated: false });

        let larger = budget.reserve(40, Some(1000), today).unwrap();
        larger.settle(Some(60)).unwrap();
        assert_eq!(budget.usage(today), Usage { used: 65, held: 0, estimated: false });
    }

    #[test]
    fn settle_none_and_drop_count_reserved_and_mark_estimated() {
        let folder_a = tempfile::tempdir().unwrap();
        let today = day(2026, 11, 28);
        let budget_a = Budget::load(folder_a.path(), today);
        let hold_a = budget_a.reserve(25, Some(100), today).unwrap();
        hold_a.settle(None).unwrap();
        assert_eq!(budget_a.usage(today), Usage { used: 25, held: 0, estimated: true });

        let folder_b = tempfile::tempdir().unwrap();
        let budget_b = Budget::load(folder_b.path(), today);
        let hold_b = budget_b.reserve(15, Some(100), today).unwrap();
        drop(hold_b);
        assert_eq!(budget_b.usage(today), Usage { used: 15, held: 0, estimated: true });
    }

    #[test]
    fn restart_folds_abandoned_holds_into_used_and_clears_file() {
        let folder = tempfile::tempdir().unwrap();
        let today = day(2026, 11, 28);
        let budget = Budget::load(folder.path(), today);
        let hold = budget.reserve(50, Some(200), today).unwrap();
        #[expect(clippy::mem_forget, reason = "simulate a crash before Hold::drop runs")]
        std::mem::forget(hold);

        let reloaded = Budget::load(folder.path(), today);
        assert_eq!(reloaded.usage(today), Usage { used: 50, held: 0, estimated: true });

        let raw = std::fs::read(folder.path().join(FILE)).unwrap();
        let disk: DiskState = serde_json::from_slice(&raw).unwrap();
        assert_eq!(disk.day, today);
        assert_eq!(disk.used, 50);
        assert!(disk.estimated);
        assert_eq!(disk.holds, Vec::new());
    }

    #[test]
    fn broken_file_fails_closed_today_and_resets_next_day() {
        let folder = tempfile::tempdir().unwrap();
        let today = day(2026, 11, 28);
        let tomorrow = day(2026, 11, 29);
        let payloads: [Vec<u8>; 4] = [
            b"not json".to_vec(),
            br#"{"day":"2026-11-28","used":0,"estimated":false,"holds":[],"extra":1}"#.to_vec(),
            br#"{"day":"2026-13-01","used":0,"estimated":false,"holds":[]}"#.to_vec(),
            vec![b' '; 70 * 1024],
        ];

        for bytes in payloads {
            std::fs::write(folder.path().join(FILE), bytes).unwrap();
            let budget = Budget::load(folder.path(), today);
            assert_eq!(budget.usage(today), Usage { used: u64::MAX, held: 0, estimated: true });
            assert!(matches!(budget.reserve(10, Some(100), today), Err(BudgetError::Unreadable)));

            assert_eq!(budget.usage(tomorrow), Usage { used: 0, held: 0, estimated: false });
            let hold = budget.reserve(10, Some(100), tomorrow).unwrap();
            hold.settle(Some(7)).unwrap();
            assert_eq!(budget.usage(tomorrow), Usage { used: 7, held: 0, estimated: false });

            let reloaded = Budget::load(folder.path(), tomorrow);
            assert_eq!(reloaded.usage(tomorrow), Usage { used: 7, held: 0, estimated: false });
        }
    }

    #[test]
    fn day_roll_resets_usage_and_ignores_old_day_settle() {
        let folder = tempfile::tempdir().unwrap();
        let day1 = day(2026, 11, 28);
        let day2 = day(2026, 11, 29);
        let budget = Budget::load(folder.path(), day1);

        budget.reserve(30, Some(100), day1).unwrap().settle(Some(30)).unwrap();
        let old_hold_settle = budget.reserve(20, Some(100), day1).unwrap();
        let old_hold_drop = budget.reserve(10, Some(100), day1).unwrap();
        assert_eq!(budget.usage(day1), Usage { used: 30, held: 30, estimated: false });

        assert_eq!(budget.usage(day2), Usage { used: 0, held: 0, estimated: false });
        let new_hold = budget.reserve(15, Some(100), day2).unwrap();
        old_hold_settle.settle(Some(99)).unwrap();
        drop(old_hold_drop);

        assert_eq!(budget.usage(day2), Usage { used: 0, held: 15, estimated: false });
        new_hold.settle(Some(12)).unwrap();
        assert_eq!(budget.usage(day2), Usage { used: 12, held: 0, estimated: false });
    }

    #[test]
    fn no_cap_never_refuses_but_still_records() {
        let folder = tempfile::tempdir().unwrap();
        let today = day(2026, 11, 28);
        let budget = Budget::load(folder.path(), today);
        let amount = 1_000_000_000_000_u64;

        let hold = budget.reserve(amount, None, today).unwrap();
        assert_eq!(budget.usage(today), Usage { used: 0, held: amount, estimated: false });
        hold.settle(Some(amount)).unwrap();
        assert_eq!(budget.usage(today), Usage { used: amount, held: 0, estimated: false });
    }

    #[test]
    fn thirty_third_concurrent_hold_is_busy() {
        let folder = tempfile::tempdir().unwrap();
        let today = day(2026, 11, 28);
        let budget = Budget::load(folder.path(), today);

        let mut holds = Vec::with_capacity(MAX_HOLDS);
        for _ in 0..MAX_HOLDS {
            holds.push(budget.reserve(1, None, today).unwrap());
        }
        assert!(matches!(budget.reserve(1, None, today), Err(BudgetError::Busy)));

        holds.pop().unwrap().settle(Some(1)).unwrap();
        let replacement = budget.reserve(1, None, today).unwrap();
        holds.push(replacement);
        for hold in holds {
            hold.settle(Some(1)).unwrap();
        }
        assert_eq!(budget.usage(today), Usage { used: 33, held: 0, estimated: false });
    }

    #[test]
    fn write_failure_returns_io_and_leaves_usage_unchanged() {
        let folder = tempfile::tempdir().unwrap();
        let blocker = folder.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let runtime = blocker.join("runtime");
        let today = day(2026, 11, 28);
        let budget = Budget::load(&runtime, today);

        let error = budget.reserve(10, Some(100), today).unwrap_err();
        assert!(matches!(error, BudgetError::Io(_)));
        assert_eq!(budget.usage(today), Usage { used: 0, held: 0, estimated: false });
    }

    #[test]
    fn a_settlement_that_cannot_be_written_stops_sending_for_the_day() {
        let folder = tempfile::tempdir().unwrap();
        let today = day(2026, 11, 28);
        let budget = Budget::load(folder.path(), today);
        let hold = budget.reserve(10, Some(1000), today).unwrap();
        // The ledger path becomes a folder: the atomic rename onto it fails.
        let ledger = folder.path().join(FILE);
        std::fs::remove_file(&ledger).unwrap();
        std::fs::create_dir(&ledger).unwrap();

        assert!(matches!(hold.settle(Some(500)), Err(BudgetError::Io(_))));
        assert!(matches!(budget.reserve(1, None, today), Err(BudgetError::Unreadable)));
        assert_eq!(budget.usage(today).used, u64::MAX);
        std::fs::remove_dir(&ledger).unwrap();
        assert!(budget.reserve(1, Some(1000), day(2026, 11, 29)).is_ok());
    }

    #[test]
    fn estimate_matches_formula_and_saturates() {
        assert_eq!(estimate(6000, 4096, 2), 10_128);
        assert_eq!(estimate(usize::MAX, u32::MAX, usize::MAX), u64::MAX);
    }

    #[test]
    fn day_validation_display_and_serde() {
        assert!(Day::new(2026, 2, 28).is_some());
        assert!(Day::new(2026, 2, 29).is_none());
        assert!(Day::new(2028, 2, 29).is_some());
        assert!(Day::new(2100, 2, 29).is_none());
        assert!(Day::new(2000, 2, 29).is_some());
        assert!(Day::new(2026, 2, 31).is_none());
        assert!(Day::new(2026, 4, 31).is_none());
        assert!(Day::new(2026, 12, 31).is_some());
        assert!(Day::new(2026, 13, 1).is_none());
        assert!(Day::new(2026, 0, 1).is_none());
        assert!(Day::new(2026, 1, 0).is_none());
        assert!(Day::new(2026, 1, 32).is_none());

        let march_fifth = day(2026, 3, 5);
        assert_eq!(march_fifth.to_string(), "2026-03-05");
        let json = serde_json::to_string(&march_fifth).unwrap();
        assert_eq!(json, "\"2026-03-05\"");
        assert_eq!(serde_json::from_str::<Day>(&json).unwrap(), march_fifth);
        assert!(serde_json::from_str::<Day>("\"2026-1-5\"").is_err());

        let today = Day::today();
        assert_eq!(today.to_string().len(), 10);
    }

    #[test]
    fn usage_does_not_block_while_ledger_write_stalls() {
        let folder = tempfile::tempdir().unwrap();
        let today = day(2026, 11, 28);
        let budget = Budget::load(folder.path(), today);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        budget.pause_next_write(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });

        let reserve_budget = Arc::clone(&budget);
        let reserve_thread = std::thread::spawn(move || reserve_budget.reserve(50, Some(1000), today));
        entered_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();

        let (usage_tx, usage_rx) = std::sync::mpsc::channel();
        let usage_budget = Arc::clone(&budget);
        let usage_thread = std::thread::spawn(move || {
            let usage = usage_budget.usage(today);
            // Receiver may have timed out before the stalled write is released.
            let _sent: Result<(), std::sync::mpsc::SendError<Usage>> = usage_tx.send(usage);
        });
        let mid_usage = usage_rx.recv_timeout(std::time::Duration::from_secs(10));

        release_tx.send(()).unwrap();
        let hold = reserve_thread.join().unwrap().unwrap();
        usage_thread.join().unwrap();

        assert_eq!(
            mid_usage,
            Ok(Usage { used: 0, held: 0, estimated: false }),
            "budget.usage must not block while a ledger write stalls"
        );
        assert_eq!(budget.usage(today), Usage { used: 0, held: 50, estimated: false });
        hold.settle(Some(0)).unwrap();
    }

    #[test]
    fn unsent_hold_dropped_settles_zero_and_marked_sent_charges_estimate() {
        let today = day(2026, 11, 28);

        let folder_unsent = tempfile::tempdir().unwrap();
        let budget_unsent = Budget::load(folder_unsent.path(), today);
        let mut hold_unsent = budget_unsent.reserve(25, Some(100), today).unwrap();
        hold_unsent.mark_unsent();
        assert_eq!(budget_unsent.usage(today), Usage { used: 0, held: 25, estimated: false });
        drop(hold_unsent);
        assert_eq!(budget_unsent.usage(today), Usage { used: 0, held: 0, estimated: false });
        let reloaded_unsent = Budget::load(folder_unsent.path(), today);
        assert_eq!(reloaded_unsent.usage(today), Usage { used: 0, held: 0, estimated: false });

        let folder_sent = tempfile::tempdir().unwrap();
        let budget_sent = Budget::load(folder_sent.path(), today);
        let mut hold_sent = budget_sent.reserve(25, Some(100), today).unwrap();
        hold_sent.mark_unsent();
        hold_sent.mark_sent();
        drop(hold_sent);
        assert_eq!(budget_sent.usage(today), Usage { used: 25, held: 0, estimated: true });
        let reloaded_sent = Budget::load(folder_sent.path(), today);
        assert_eq!(reloaded_sent.usage(today), Usage { used: 25, held: 0, estimated: true });
    }

    #[test]
    fn day_next_handles_month_year_leap_and_max_boundaries() {
        assert_eq!(day(2026, 1, 31).next(), day(2026, 2, 1));
        assert_eq!(day(2026, 2, 28).next(), day(2026, 3, 1));
        assert_eq!(day(2028, 2, 28).next(), day(2028, 2, 29));
        assert_eq!(day(2028, 2, 29).next(), day(2028, 3, 1));
        assert_eq!(day(2026, 12, 31).next(), day(2027, 1, 1));
        assert_eq!(day(9999, 12, 31).next(), day(9999, 12, 31));
    }

    #[test]
    fn midnight_race_charges_yesterday_and_counts_today_against_it() {
        let folder = tempfile::tempdir().unwrap();
        let d0 = day(2026, 11, 27);
        let d1 = day(2026, 11, 28);
        let d2 = day(2026, 11, 29);
        let before = day(2026, 11, 26);
        let budget = Budget::load(folder.path(), d2);

        budget.reserve(30, Some(100), d2).unwrap().settle(Some(30)).unwrap();
        assert_eq!(budget.usage(d1), Usage { used: 30, held: 0, estimated: false });

        let late_hold = budget.reserve(10, Some(100), d1).unwrap();
        late_hold.settle(Some(10)).unwrap();
        assert_eq!(budget.usage(d1), Usage { used: 40, held: 0, estimated: false });
        assert_eq!(budget.usage(d2), Usage { used: 30, held: 0, estimated: false });

        let raw = std::fs::read(folder.path().join(FILE)).unwrap();
        let disk: DiskState = serde_json::from_slice(&raw).unwrap();
        assert_eq!(disk.day, d2, "the newest kept day is the top-level day");
        assert_eq!(disk.used, 30);
        assert_eq!(disk.others.len(), 1);

        // Two days back still counts d1 and d2.
        assert_eq!(budget.usage(d0), Usage { used: 40, held: 0, estimated: false });
        // Three days back: d2 is outside [before, before+2]; d1 still counts.
        let far_back = budget.reserve(5, Some(100), before).unwrap();
        far_back.settle(Some(5)).unwrap();
        assert_eq!(budget.usage(before), Usage { used: 15, held: 0, estimated: false });
    }
}
