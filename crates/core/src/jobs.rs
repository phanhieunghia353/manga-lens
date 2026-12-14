//! Translation jobs sent by the browser extension.
//!
//! - At most [`MAX_PENDING`] jobs queued or running, at most [`MAX_RUNNING`]
//!   running. Waiting jobs start in arrival order.
//! - Each model stage serves one image at a time ([`Stages`]), so three images
//!   overlap at different stages instead of fighting for one model.
//! - A job is visible and cancellable only by the session and client that made
//!   it; any other caller gets "not found", as if the id did not exist.
//! - Finished jobs stay [`KEEP_FINISHED`], at most [`MAX_FINISHED`] of them.
//! - Results go to the disk cache only if the runtime that produced them is
//!   still the one running ([`Generation`]). A cache error never fails a job.
//! - A job runs with the configuration in force when it was accepted
//!   ([`Pipeline::Config`], taken under the queue's lock), never one set later:
//!   its cache key and every stage use that one.
//! - A job must echo the translator shown in the browser. The same lock
//!   protects the comparison, API admission buckets, and queue insertion.
//! - A Save closes the queue only when no job's task still runs, a cancelled
//!   one still inside a stage included, in the same step as the check
//!   ([`Jobs::close_if_idle`]).

use crate::i18n::{Lang, Msg};
use crate::text::{Text, arg, say};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Serialize, Serializer};
use thiserror::Error;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cache::{DiskCache, Key};

pub const MAX_PENDING: usize = 12;
pub const MAX_RUNNING: usize = 3;
pub const MAX_FINISHED: usize = 64;
/// Finished results kept in memory, by [`Pipeline::weight`]. A page with
/// restoration patches can weigh 16 MB; 64 of them would hold a gigabyte.
pub const MAX_FINISHED_BYTES: usize = 256 * 1024 * 1024;
pub const KEEP_FINISHED: Duration = Duration::from_mins(30);

/// A model stage of the pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum StageId {
    #[serde(rename = "detecting")]
    Detect,
    #[serde(rename = "recognizing")]
    Recognize,
    #[serde(rename = "translating")]
    Translate,
    #[serde(rename = "restoring")]
    Restore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Done,
    Error,
    Cancelled,
}

impl Status {
    const fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Error | Self::Cancelled)
    }
}

/// Who made a job: the API session and the paired client (hash of its secret).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub session: String,
    pub client: String,
}

/// The translation backend a paired browser can display and echo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum TranslatorView {
    Local,
    Api { host: String },
}

pub trait JobInput: Send + 'static {
    fn translator(&self) -> &TranslatorView;
}

/// A random job id (UUID v4: 122 random bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JobId(Uuid);

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(f)
    }
}

#[derive(Debug, PartialEq, Eq, Error)]
#[error("{}", say(&Text::InvalidTaskId))]
pub struct InvalidJobId;

impl FromStr for JobId {
    type Err = InvalidJobId;

    /// Only the lowercase hyphenated form the API hands out.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let id = Uuid::try_parse(text).map_err(|_| InvalidJobId)?;
        if id.hyphenated().to_string() == text { Ok(Self(id)) } else { Err(InvalidJobId) }
    }
}

impl Serialize for JobId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Changes whenever the runtime restarts, so results of an older runtime are
/// not cached under the current configuration.
#[derive(Clone, Debug, Default)]
pub struct Generation(Arc<AtomicU64>);

impl Generation {
    #[must_use]
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    pub fn advance(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

/// A pipeline failure with a short code for the browser extension toolbar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobError {
    pub code: &'static str,
    pub message: Msg,
}

impl JobError {
    /// Creates a job error with an explicit short code and user-facing message.
    #[must_use]
    pub const fn with_code(code: &'static str, message: Msg) -> Self {
        Self { code, message }
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message.get())
    }
}

impl From<Msg> for JobError {
    fn from(message: Msg) -> Self {
        Self::with_code("job", message)
    }
}

/// What the job queue needs from the image pipeline.
pub trait Pipeline: Send + Sync + 'static {
    type Input: JobInput;
    type Output: Serialize + DeserializeOwned + Send + Sync + 'static;
    /// What a job runs with, taken once when the job is accepted.
    type Config: Send + Sync + 'static;

    /// The configuration in force now; `None` while there is none (models not
    /// ready, settings being saved), and then no job is accepted.
    fn config(&self) -> Option<Self::Config>;
    fn translator_view(&self, config: &Self::Config) -> TranslatorView;
    /// `None` skips the cache for this job.
    fn cache_key(&self, config: &Self::Config, input: &Self::Input) -> Option<Key>;
    /// A cached result can still be refused, e.g. one in the wrong target language.
    fn usable(&self, input: &Self::Input, cached: &Self::Output) -> bool;
    /// Whether `output` may be written to the disk cache (e.g. `false` when a
    /// stage ran on a different or unconfirmed device than the job's cache key).
    fn cacheable(&self, _output: &Self::Output) -> bool {
        true
    }
    /// Approximate memory a finished result holds, for [`MAX_FINISHED_BYTES`].
    fn weight(&self, output: &Self::Output) -> usize;
    /// Runs the stages through `stages` with `config`. Errors are messages for the user.
    fn run(&self, config: Self::Config, input: Self::Input, stages: &Stages) -> impl Future<Output = Result<Self::Output, JobError>> + Send;
}

/// A pipeline shared with its owner, who changes its configuration
/// (`ImagePipeline::set_active`) while the queue runs it.
impl<P: Pipeline> Pipeline for Arc<P> {
    type Input = P::Input;
    type Output = P::Output;
    type Config = P::Config;

    fn config(&self) -> Option<Self::Config> {
        (**self).config()
    }

    fn translator_view(&self, config: &Self::Config) -> TranslatorView {
        (**self).translator_view(config)
    }

    fn cache_key(&self, config: &Self::Config, input: &Self::Input) -> Option<Key> {
        (**self).cache_key(config, input)
    }

    fn usable(&self, input: &Self::Input, cached: &Self::Output) -> bool {
        (**self).usable(input, cached)
    }

    fn cacheable(&self, output: &Self::Output) -> bool {
        (**self).cacheable(output)
    }

    fn weight(&self, output: &Self::Output) -> usize {
        (**self).weight(output)
    }

    fn run(&self, config: Self::Config, input: Self::Input, stages: &Stages) -> impl Future<Output = Result<Self::Output, JobError>> + Send {
        (**self).run(config, input, stages)
    }
}

// ------------------------------------------------------------------ timing

/// Durations only, never page content.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimingSnapshot {
    pub schema_version: u32,
    pub complete: bool,
    pub total_ms: f64,
    pub queue_ms: f64,
    pub cache_hit: Option<bool>,
    pub stages: Vec<StageTiming>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageTiming {
    pub id: StageId,
    pub status: Status,
    /// Waiting for the stage's model to be free.
    pub queue_ms: f64,
    pub request_ms: f64,
    pub total_ms: f64,
}

fn milliseconds(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 100_000.0).round() / 100.0
}

use progress::Progress;

mod progress {
    use std::time::Instant;

    use super::{StageId, StageTiming, Status, TimingSnapshot, milliseconds};
    use crate::i18n::Msg;
    use crate::text::Text;

    struct StageRecord {
        id: StageId,
        status: Status,
        started: Instant,
        entered: Option<Instant>,
        ended: Option<Instant>,
    }

    /// Progress of one job, shared between the queue and its [`super::Stages`].
    ///
    /// Once [`Self::finish`] sets `finished = Some(_)`, every subsequent
    /// mutation is a no-op, so a late stage transition can never overwrite a
    /// terminal label or append an orphaned stage record.
    pub(super) struct Progress {
        stage: Option<StageId>,
        label: Msg,
        created: Instant,
        started: Option<Instant>,
        finished: Option<Instant>,
        cache_hit: Option<bool>,
        stages: Vec<StageRecord>,
    }

    impl Progress {
        pub(super) fn new() -> Self {
            Self {
                stage: None,
                label: Msg::text(&Text::WaitingTurn),
                created: Instant::now(),
                started: None,
                finished: None,
                cache_hit: None,
                stages: Vec::new(),
            }
        }

        pub(super) const fn stage(&self) -> Option<StageId> {
            self.stage
        }

        pub(super) const fn label(&self) -> &Msg {
            &self.label
        }

        pub(super) fn start_running(&mut self, now: Instant, label: Msg) {
            if self.finished.is_some() {
                return;
            }
            self.started = Some(now);
            self.label = label;
        }

        pub(super) fn begin_stage(&mut self, stage: StageId, label: Msg, cancelled: bool) -> Option<usize> {
            if self.finished.is_some() || cancelled {
                return None;
            }
            self.stage = Some(stage);
            self.label = label;
            self.stages.push(StageRecord {
                id: stage,
                status: Status::Running,
                started: Instant::now(),
                entered: None,
                ended: None,
            });
            Some(self.stages.len() - 1)
        }

        pub(super) fn enter_stage(&mut self, index: usize, label: &Msg, cancelled: bool) -> bool {
            if self.finished.is_some() || cancelled {
                return false;
            }
            label.clone_into(&mut self.label);
            if let Some(record) = self.stages.get_mut(index) {
                record.entered = Some(Instant::now());
            }
            true
        }

        pub(super) fn end_stage(&mut self, index: usize, status: Status) {
            if self.finished.is_some() {
                return;
            }
            if let Some(record) = self.stages.get_mut(index).filter(|record| record.status == Status::Running) {
                record.ended = Some(Instant::now());
                record.status = status;
            }
        }

        pub(super) const fn set_cache_hit(&mut self, hit: bool) {
            if self.finished.is_none() {
                self.cache_hit = Some(hit);
            }
        }

        pub(super) fn finish(&mut self, status: Status, label: Msg, now: Instant) {
            if self.finished.is_some() {
                return;
            }
            self.label = label;
            // A cancel drops the stage future before it records its own end.
            for record in self.stages.iter_mut().filter(|record| record.status == Status::Running) {
                record.status = status;
                record.ended = Some(now);
            }
            self.finished = Some(now);
        }

        pub(super) fn timing(&self) -> TimingSnapshot {
            let now = Instant::now();
            let end = self.finished.unwrap_or(now);
            TimingSnapshot {
                schema_version: 1,
                complete: self.finished.is_some(),
                total_ms: milliseconds(end.saturating_duration_since(self.created)),
                queue_ms: milliseconds(self.started.unwrap_or(end).saturating_duration_since(self.created)),
                cache_hit: self.cache_hit,
                stages: self
                    .stages
                    .iter()
                    .map(|stage| {
                        let ended = stage.ended.unwrap_or(now);
                        let entered = stage.entered.unwrap_or(ended);
                        StageTiming {
                            id: stage.id,
                            status: stage.status,
                            queue_ms: milliseconds(entered.saturating_duration_since(stage.started)),
                            request_ms: milliseconds(ended.saturating_duration_since(entered)),
                            total_ms: milliseconds(ended.saturating_duration_since(stage.started)),
                        }
                    })
                    .collect(),
            }
        }
    }
}

/// Every lock here guards plain bookkeeping that each update leaves complete,
/// so a panic in another holder cannot leave a half-written value behind.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------------ stages

/// One model per stage, one image at a time.
struct Gates {
    detect: Semaphore,
    recognize: Semaphore,
    translate: Semaphore,
    restore: Semaphore,
}

impl Gates {
    const fn new() -> Self {
        Self { detect: Semaphore::const_new(1), recognize: Semaphore::const_new(1), translate: Semaphore::const_new(1), restore: Semaphore::const_new(1) }
    }

    const fn gate(&self, stage: StageId) -> &Semaphore {
        match stage {
            StageId::Detect => &self.detect,
            StageId::Recognize => &self.recognize,
            StageId::Translate => &self.translate,
            StageId::Restore => &self.restore,
        }
    }
}

#[cfg(test)]
type StageHook = (StageId, Box<dyn FnOnce() + Send>);

#[cfg(test)]
struct StageAcquireHook(Mutex<Option<StageHook>>);

/// Handed to [`Pipeline::run`]: runs each stage behind its gate, records its
/// timing and shows its label.
pub struct Stages {
    progress: Arc<Mutex<Progress>>,
    gates: Arc<Gates>,
    cancel: CancellationToken,
    #[cfg(test)]
    after_acquire: Arc<StageAcquireHook>,
}

#[must_use]
pub fn cancelled() -> Msg {
    Msg::text(&Text::Cancelled)
}

impl Stages {
    #[must_use]
    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Waits for the stage's model, then runs `work`. Cancelling the job stops
    /// the wait at once; work already sent to a worker runs to its end first.
    ///
    /// # Errors
    /// The error of `work`, or [`cancelled`].
    pub async fn run<T>(&self, stage: StageId, label: Msg, work: impl Future<Output = Result<T, Msg>> + Send) -> Result<T, Msg> {
        let gate = self.gates.gate(stage);
        let initial_label = if gate.available_permits() == 0 {
            Msg::capture(|| say(&Text::WaitingTurn2 { label: arg(&label) }))
        } else {
            label.clone()
        };
        let Some(index) = lock(&self.progress).begin_stage(stage, initial_label, self.cancel.is_cancelled()) else {
            return Err(cancelled());
        };
        let result = tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(cancelled()),
            permit = gate.acquire() => match permit {
                Err(_) => Err(cancelled()),
                Ok(_permit) => {
                    #[cfg(test)]
                    {
                        let hook = {
                            let mut slot = lock(&self.after_acquire.0);
                            if slot.as_ref().is_some_and(|(target, _)| *target == stage) {
                                slot.take().map(|(_, hook)| hook)
                            } else {
                                None
                            }
                        };
                        if let Some(hook) = hook {
                            hook();
                        }
                    }
                    let entered = lock(&self.progress).enter_stage(index, &label, self.cancel.is_cancelled());
                    if entered {
                        // Not cancellable once started: the worker keeps computing a dropped
                        // request, so the gate stays taken until it answers (or times out).
                        // Otherwise Cancel and resend would pile up work on one model.
                        let result = work.await;
                        if self.cancel.is_cancelled() { Err(cancelled()) } else { result }
                    } else {
                        Err(cancelled())
                    }
                }
            },
        };
        let final_status = match &result {
            Ok(_) => Status::Done,
            Err(_) if self.cancel.is_cancelled() => Status::Cancelled,
            Err(_) => Status::Error,
        };
        lock(&self.progress).end_stage(index, final_status);
        result
    }
}

// ------------------------------------------------------------------ queue

/// A job as it stands. Its texts are kept in every language; what
/// `GET /jobs/{id}` sends is [`Snapshot::wire`], in the requester's language.
#[derive(Debug)]
pub struct Snapshot<O> {
    pub id: JobId,
    pub status: Status,
    pub stage: Option<StageId>,
    pub label: Msg,
    pub timing: TimingSnapshot,
    pub cached: bool,
    pub result: Option<Arc<O>>,
    pub error: Option<Msg>,
    pub code: Option<&'static str>,
}

impl<O> Snapshot<O> {
    /// The snapshot as the extension reads it, every text in `lang` (also the
    /// texts kept inside the result, such as a page's warnings).
    #[must_use]
    pub fn wire(&self, lang: Lang) -> WireSnapshot<'_, O> {
        WireSnapshot {
            id: self.id,
            status: self.status,
            stage: self.stage,
            label: self.label.in_lang(lang),
            timing: &self.timing,
            cached: self.cached,
            result: self.result.as_deref().map(|value| InLang { value, lang }),
            error: self.error.as_ref().map(|message| message.in_lang(lang)),
            code: self.code,
        }
    }
}

/// What `GET /jobs/{id}` returns ([`Snapshot::wire`]).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireSnapshot<'a, O> {
    id: JobId,
    status: Status,
    stage: Option<StageId>,
    label: &'a str,
    timing: &'a TimingSnapshot,
    cached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<InLang<'a, O>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
}

/// A value serialized with every [`Msg`] inside it in one language.
#[derive(Debug)]
pub struct InLang<'a, O> {
    value: &'a O,
    lang: Lang,
}

impl<O: Serialize> Serialize for InLang<'_, O> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        crate::i18n::serialize_in(self.lang, || self.value.serialize(serializer))
    }
}

#[derive(Debug, PartialEq, Eq, Error)]
pub enum SubmitError {
    #[error("{}", say(&Text::QueueFullWaitEarlierImagesFinish))]
    Full,
    #[error("{}", say(&Text::AppSavingConfigurationClosingTryAgain))]
    Closed,
    #[error("{}", say(&Text::ModelsNotReadyOpenMangaLens))]
    NotReady,
    #[error("{}", say(&Text::AppSWayTranslatingJustChanged))]
    TranslatorChanged,
    #[error("{}", say(&Text::TooManyImagesGoingApiTry { n: arg(&.retry_after_secs) }))]
    RateLimited { retry_after_secs: u64 },
}

const MAX_CLIENT_BUCKETS: usize = 64;
const CLIENT_BURST: u64 = 12;
const CLIENT_REFILL_SECS: u64 = 5;
const INSTALLATION_BURST: u64 = 24;
const INSTALLATION_REFILL_SECS: u64 = 3;

#[derive(Clone, Copy)]
struct Bucket {
    tokens: u64,
    burst: u64,
    refill_secs: u64,
    updated: Instant,
}

impl Bucket {
    const fn full(burst: u64, refill_secs: u64, now: Instant) -> Self {
        Self { tokens: burst, burst, refill_secs, updated: now }
    }

    fn refilled(mut self, now: Instant) -> Self {
        let gained = now.duration_since(self.updated).as_secs() / self.refill_secs;
        self.tokens = self.tokens.saturating_add(gained).min(self.burst);
        // Keep partial progress toward the next token unless the bucket is full.
        self.updated = if self.tokens == self.burst { now } else { self.updated + Duration::from_secs(gained * self.refill_secs) };
        self
    }

    fn retry_after_secs(self, now: Instant) -> u64 {
        if self.tokens > 0 {
            return 0;
        }
        // At an integral-second refill boundary, subtracting the floor of the
        // time already elapsed gives the remaining wait rounded up.
        self.refill_secs.saturating_sub(now.duration_since(self.updated).as_secs())
    }
}

struct ApiLimits {
    installation: Bucket,
    /// Ordered from least to most recently accepted. Refusals do not change it.
    clients: VecDeque<(String, Bucket)>,
    #[cfg(test)]
    clock: Option<Box<dyn Fn() -> Instant + Send + Sync>>,
}

impl ApiLimits {
    fn new(now: Instant) -> Self {
        Self {
            installation: Bucket::full(INSTALLATION_BURST, INSTALLATION_REFILL_SECS, now),
            clients: VecDeque::new(),
            #[cfg(test)]
            clock: None,
        }
    }

    fn charge(&mut self, client: &str) -> Result<(), SubmitError> {
        #[cfg(not(test))]
        let now = Instant::now();
        #[cfg(test)]
        let now = self.clock.as_ref().map_or_else(Instant::now, |clock| clock());
        let index = self.clients.iter().position(|(id, _)| id == client);
        let mut browser = index.and_then(|index| self.clients.get(index)).map_or_else(
            || Bucket::full(CLIENT_BURST, CLIENT_REFILL_SECS, now),
            |(_, bucket)| bucket.refilled(now),
        );
        let mut installation = self.installation.refilled(now);
        let retry_after_secs = browser.retry_after_secs(now).max(installation.retry_after_secs(now));
        if retry_after_secs > 0 {
            return Err(SubmitError::RateLimited { retry_after_secs });
        }

        let existing = index.and_then(|index| self.clients.remove(index));
        if self.clients.len() == MAX_CLIENT_BUCKETS {
            let evict = self.clients.iter().position(|(_, bucket)| bucket.refilled(now).tokens == bucket.burst).unwrap_or_default();
            drop(self.clients.remove(evict));
        }
        browser.tokens = browser.tokens.saturating_sub(1);
        installation.tokens = installation.tokens.saturating_sub(1);
        self.installation = installation;
        let client = existing.map_or_else(|| client.to_owned(), |(id, _)| id);
        self.clients.push_back((client, browser));
        Ok(())
    }
}

struct Entry<O> {
    owner: Owner,
    status: Status,
    cached: bool,
    result: Option<Arc<O>>,
    error: Option<Msg>,
    code: Option<&'static str>,
    finished_at: Option<Instant>,
    /// [`Pipeline::weight`] of the kept result.
    bytes: usize,
    cancel: CancellationToken,
    progress: Arc<Mutex<Progress>>,
}

struct Table<O> {
    jobs: HashMap<JobId, Entry<O>>,
    api_limits: ApiLimits,
    accepting: bool,
    /// Jobs that ended with a result since the app started (Bắt đầu ticks its
    /// last step on the first one).
    translated: u64,
    /// Job tasks still alive: every queued or running job, and a cancelled one
    /// still inside a stage. Counted down by [`Executing`] when a task ends.
    executing: usize,
}

impl<O> Table<O> {
    fn pending(&self) -> usize {
        self.jobs.values().filter(|entry| !entry.status.finished()).count()
    }

    fn prune(&mut self, now: Instant) {
        self.jobs.retain(|_, entry| entry.finished_at.is_none_or(|at| now.duration_since(at) < KEEP_FINISHED));
        let mut finished: Vec<(Instant, JobId)> = self.jobs.iter().filter_map(|(id, entry)| entry.finished_at.map(|at| (at, *id))).collect();
        finished.sort_unstable_by_key(|(at, _)| *at);
        let mut count = finished.len();
        let mut bytes = self.jobs.values().filter(|entry| entry.finished_at.is_some()).fold(0_usize, |sum, entry| sum.saturating_add(entry.bytes));
        for (_, id) in finished {
            if count <= MAX_FINISHED && bytes <= MAX_FINISHED_BYTES {
                break;
            }
            if let Some(entry) = self.jobs.remove(&id) {
                bytes = bytes.saturating_sub(entry.bytes);
                count -= 1;
            }
        }
    }
}

struct Inner<P: Pipeline> {
    pipeline: P,
    cache: Option<Arc<DiskCache>>,
    generation: Generation,
    running: Semaphore,
    gates: Arc<Gates>,
    table: Mutex<Table<P::Output>>,
    idle: Notify,
    /// Cancelled once, when the app closes: from then on [`Jobs::submit`]
    /// refuses everything, and every job's token (a child of it) is cancelled.
    closing: CancellationToken,
    #[cfg(test)]
    after_acquire: Arc<StageAcquireHook>,
}

pub struct Jobs<P: Pipeline> {
    inner: Arc<Inner<P>>,
}

impl<P: Pipeline> Clone for Jobs<P> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

enum Finish<O> {
    Done { result: Arc<O>, cached: bool },
    Failed(JobError),
    Cancelled,
}

impl<P: Pipeline> Jobs<P> {
    /// A queue closed for good when `closing` is cancelled (the app closing):
    /// no later [`Self::set_accepting`] or Save can open it again, and every
    /// job accepted before is cancelled at that moment. There is no queue
    /// without `closing`: a job path that ignores the app closing cannot be
    /// built.
    #[must_use]
    pub fn new(pipeline: P, cache: Option<Arc<DiskCache>>, generation: Generation, closing: CancellationToken) -> Self {
        let table = Mutex::new(Table { jobs: HashMap::new(), api_limits: ApiLimits::new(Instant::now()), accepting: true, translated: 0, executing: 0 });
        Self {
            inner: Arc::new(Inner {
                pipeline,
                cache,
                generation,
                running: Semaphore::new(MAX_RUNNING),
                gates: Arc::new(Gates::new()),
                table,
                idle: Notify::new(),
                closing,
                #[cfg(test)]
                after_acquire: Arc::new(StageAcquireHook(Mutex::new(None))),
            }),
        }
    }

    /// Whether the app is closing: the queue then refuses every job.
    #[must_use]
    pub fn closing(&self) -> bool {
        self.inner.closing.is_cancelled()
    }

    #[cfg(test)]
    fn with_clock(pipeline: P, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        let jobs = Self::new(pipeline, None, Generation::default(), CancellationToken::new());
        let mut limits = ApiLimits::new(clock());
        limits.clock = Some(Box::new(clock));
        lock(&jobs.inner.table).api_limits = limits;
        jobs
    }

    #[cfg(test)]
    /// Runs `hook` once during the next [`Stages::run`] for `stage`, right after
    /// the stage gate permit is acquired and before the stage label is updated.
    pub fn pause_after_stage_acquire(&self, stage: StageId, hook: impl FnOnce() + Send + 'static) {
        *lock(&self.inner.after_acquire.0) = Some((stage, Box::new(hook)));
    }

    /// The translator for the configuration in force now, if any.
    #[must_use]
    pub fn translator(&self) -> Option<TranslatorView> {
        self.inner.pipeline.config().map(|config| self.inner.pipeline.translator_view(&config))
    }

    /// Queues a job. Must be called inside a tokio runtime.
    ///
    /// # Errors
    /// The queue is full or closed, the models are not ready, the displayed
    /// translator has changed, or the API admission rate is exhausted.
    pub fn submit(&self, owner: Owner, input: P::Input) -> Result<Snapshot<P::Output>, SubmitError> {
        let mut table = lock(&self.inner.table);
        // First, under the lock: once the app closes nothing is charged,
        // queued or spawned, whatever reopened the queue.
        if self.inner.closing.is_cancelled() {
            return Err(SubmitError::Closed);
        }
        table.prune(Instant::now());
        if !table.accepting {
            return Err(SubmitError::Closed);
        }
        if table.pending() >= MAX_PENDING {
            return Err(SubmitError::Full);
        }
        // Under the queue's lock: a Save that closes the queue sees this job,
        // and the job gets the configuration in force now, never a later one.
        let Some(config) = self.inner.pipeline.config() else { return Err(SubmitError::NotReady) };
        let translator = self.inner.pipeline.translator_view(&config);
        if &translator != input.translator() {
            return Err(SubmitError::TranslatorChanged);
        }
        if matches!(translator, TranslatorView::Api { .. }) {
            table.api_limits.charge(&owner.client)?;
        }
        // Taken with the configuration: a result made after the runtime
        // restarted is not cached under this job's key.
        let generation = self.inner.generation.current();
        let id = JobId(Uuid::new_v4());
        // A child of `closing`: the app closing cancels the job at once.
        let cancel = self.inner.closing.child_token();
        let progress = Arc::new(Mutex::new(Progress::new()));
        let entry = Entry { owner, status: Status::Queued, cached: false, result: None, error: None, code: None, finished_at: None, bytes: 0, cancel: cancel.clone(), progress: Arc::clone(&progress) };
        let snapshot = snapshot(id, &entry);
        table.jobs.insert(id, entry);
        table.executing = table.executing.saturating_add(1);
        drop(table);
        let executing = Executing(Arc::clone(&self.inner), id);
        let accepted = Accepted { config, generation };
        let stages = Stages {
            progress,
            gates: Arc::clone(&self.inner.gates),
            cancel,
            #[cfg(test)]
            after_acquire: Arc::clone(&self.inner.after_acquire),
        };
        tokio::spawn(Self::execute(Arc::clone(&self.inner), id, accepted, input, stages, executing));
        Ok(snapshot)
    }

    /// `None` for an unknown id or another owner's job. Once the app closes,
    /// the snapshot carries no result (decided under the lock).
    #[must_use]
    pub fn get(&self, owner: &Owner, id: JobId) -> Option<Snapshot<P::Output>> {
        let mut table = lock(&self.inner.table);
        table.prune(Instant::now());
        table.jobs.get(&id).filter(|entry| entry.owner == *owner).map(|entry| self.shown(id, entry))
    }

    /// Cancels a queued or running job; a finished job is returned unchanged.
    #[must_use]
    pub fn cancel(&self, owner: &Owner, id: JobId) -> Option<Snapshot<P::Output>> {
        let mut table = lock(&self.inner.table);
        let entry = table.jobs.get_mut(&id).filter(|entry| entry.owner == *owner)?;
        if !entry.status.finished() {
            // Seal terminal progress before waking waiters on `entry.cancel`.
            mark(entry, Finish::Cancelled);
            entry.cancel.cancel();
        }
        Some(self.shown(id, entry))
    }

    /// What a caller may see of `entry`: no result once the app is closing.
    fn shown(&self, id: JobId, entry: &Entry<P::Output>) -> Snapshot<P::Output> {
        let mut shown = snapshot(id, entry);
        if self.inner.closing.is_cancelled() {
            shown.result = None;
        }
        shown
    }

    /// Jobs queued or running, as the extension sees them.
    #[must_use]
    pub fn pending(&self) -> usize {
        lock(&self.inner.table).pending()
    }

    /// Job tasks still alive, a cancelled job still inside a stage included
    /// (it may still be waiting for a worker's answer). A Save waits for zero.
    #[must_use]
    pub fn busy(&self) -> usize {
        lock(&self.inner.table).executing
    }

    /// Waits until no job task is alive ([`Self::busy`] reaches 0).
    pub async fn wait_idle(&self) {
        loop {
            let mut notified = std::pin::pin!(self.inner.idle.notified());
            // Register in the wait list before checking `busy()`, so a
            // `notify_waiters()` between the check and `.await` cannot be lost.
            let already_notified = notified.as_mut().enable();
            if self.busy() == 0 {
                return;
            }
            if !already_notified {
                notified.await;
            }
        }
    }

    /// Closes the queue when no job task is alive, in the same step as the
    /// check: a job is either accepted before, and keeps the queue open, or
    /// refused after. `false` leaves the queue as it was.
    #[must_use]
    pub fn close_if_idle(&self) -> bool {
        let mut table = lock(&self.inner.table);
        if table.executing > 0 {
            return false;
        }
        table.accepting = false;
        true
    }

    /// Jobs that ended with a result since the app started.
    #[must_use]
    pub fn translated(&self) -> u64 {
        lock(&self.inner.table).translated
    }

    /// Refuses new jobs while settings are saved or the app closes.
    pub fn set_accepting(&self, accepting: bool) {
        lock(&self.inner.table).accepting = accepting;
    }

    /// Cancels every unfinished job (app closing).
    pub fn cancel_all(&self) {
        let mut table = lock(&self.inner.table);
        for entry in table.jobs.values_mut().filter(|entry| !entry.status.finished()) {
            // Seal terminal progress before waking waiters on `entry.cancel`.
            mark(entry, Finish::Cancelled);
            entry.cancel.cancel();
        }
    }

    /// `_executing` counts this task until it ends, whatever way it ends.
    async fn execute(inner: Arc<Inner<P>>, id: JobId, accepted: Accepted<P::Config>, input: P::Input, stages: Stages, _executing: Executing<P>) {
        let finish = tokio::select! {
            biased;
            () = stages.cancel.cancelled() => Finish::Cancelled,
            permit = inner.running.acquire() => match permit {
                Err(_) => Finish::Cancelled,
                // Holds a running slot until the pipeline returns, even after Cancel
                // (see `Stages::run`); the job already shows as cancelled.
                Ok(_permit) => Self::work(&inner, id, accepted, input, &stages).await,
            },
        };
        let bytes = match &finish {
            Finish::Done { result, .. } => inner.pipeline.weight(result),
            _ => 0,
        };
        let mut table = lock(&inner.table);
        // A cancelled job never ends done, even when a cache hit or the
        // worker's answer came back as the app closed. Checked under the
        // lock, right before the status is written.
        let finish = if stages.cancel.is_cancelled() { Finish::Cancelled } else { finish };
        let mut done = false;
        if let Some(entry) = table.jobs.get_mut(&id) {
            mark(entry, finish);
            // A cancelled job dropped its late result and holds nothing.
            if entry.result.is_some() {
                entry.bytes = bytes;
            }
            done = entry.status == Status::Done;
        }
        if done {
            table.translated = table.translated.saturating_add(1);
        }
        table.prune(Instant::now());
    }

    async fn work(inner: &Inner<P>, id: JobId, accepted: Accepted<P::Config>, input: P::Input, stages: &Stages) -> Finish<P::Output> {
        let Accepted { config, generation } = accepted;
        if let Some(entry) = lock(&inner.table).jobs.get_mut(&id).filter(|entry| entry.status == Status::Queued) {
            entry.status = Status::Running;
            lock(&entry.progress).start_running(Instant::now(), Msg::text(&Text::ReadingTranslatingImage));
        }
        if stages.cancel.is_cancelled() {
            return Finish::Cancelled;
        }
        let key = inner.pipeline.cache_key(&config, &input);
        if let (Some(cache), Some(key)) = (&inner.cache, &key) {
            let cached = blocking(cache, key, DiskCache::get::<P::Output>).await.flatten();
            let hit = cached.filter(|result| inner.pipeline.usable(&input, result));
            lock(&stages.progress).set_cache_hit(hit.is_some());
            if let Some(result) = hit {
                return Finish::Done { result: Arc::new(result), cached: true };
            }
        }
        match inner.pipeline.run(config, input, stages).await {
            Err(_) if stages.cancel.is_cancelled() => Finish::Cancelled,
            Err(error) => Finish::Failed(error),
            Ok(result) => {
                let cacheable = inner.pipeline.cacheable(&result);
                let result = Arc::new(result);
                if cacheable
                    && let (Some(cache), Some(key)) = (&inner.cache, key)
                    && inner.generation.current() == generation
                    && !stages.cancel.is_cancelled()
                {
                    let stored = Arc::clone(&result);
                    blocking(cache, &key, move |cache, key| cache.put(key, &*stored)).await;
                }
                Finish::Done { result, cached: false }
            }
        }
    }
}

/// What a job got when it was accepted: the configuration and the runtime
/// generation, both taken under the queue's lock.
struct Accepted<C> {
    config: C,
    generation: u64,
}

/// One alive job task in [`Table::executing`], counted down on drop: when
/// the task ends, is cancelled, panics, or is dropped before it ran. A job
/// its task never marked (a panic, a runtime shutting down) is marked failed
/// here, so it cannot stay queued and hold a place in the queue forever.
struct Executing<P: Pipeline>(Arc<Inner<P>>, JobId);

impl<P: Pipeline> Drop for Executing<P> {
    fn drop(&mut self) {
        let mut table = lock(&self.0.table);
        if let Some(entry) = table.jobs.get_mut(&self.1).filter(|entry| !entry.status.finished()) {
            mark(entry, Finish::Failed(JobError::with_code("job", Msg::capture(|| say(&Text::TaskStoppedBeforeFinishedTranslateImage)))));
        }
        table.executing = table.executing.saturating_sub(1);
        let idle = table.executing == 0;
        drop(table);
        if idle {
            self.0.idle.notify_waiters();
        }
    }
}

/// Runs a cache operation on a blocking thread. Errors are logged, never returned.
async fn blocking<T, F>(cache: &Arc<DiskCache>, key: &Key, operation: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(&DiskCache, &Key) -> Result<T, crate::cache::CacheError> + Send + 'static,
{
    let (cache, key) = (Arc::clone(cache), key.clone());
    match tokio::task::spawn_blocking(move || operation(&cache, &key)).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(error)) => {
            tracing::warn!(%error, "cache operation failed; the job goes on without the cache");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "cache task did not finish");
            None
        }
    }
}

/// Moves an entry to a finished state. A finished entry is never changed again:
/// a result that arrives after Cancel is dropped.
fn mark<O>(entry: &mut Entry<O>, finish: Finish<O>) {
    if entry.status.finished() {
        return;
    }
    let mut progress = lock(&entry.progress);
    let (status, label) = match finish {
        Finish::Done { result, cached } => {
            entry.result = Some(result);
            entry.cached = cached;
            (Status::Done, Msg::text(&Text::Translated))
        }
        Finish::Failed(error) => {
            entry.error = Some(error.message);
            entry.code = Some(error.code);
            (Status::Error, Msg::text(&Text::SomethingWentWrong))
        }
        Finish::Cancelled => (Status::Cancelled, cancelled()),
    };
    entry.status = status;
    let now = Instant::now();
    progress.finish(status, label, now);
    entry.finished_at = Some(now);
}

fn snapshot<O>(id: JobId, entry: &Entry<O>) -> Snapshot<O> {
    let progress = lock(&entry.progress);
    Snapshot {
        id,
        status: entry.status,
        stage: progress.stage(),
        label: progress.label().clone(),
        timing: progress.timing(),
        cached: entry.cached,
        result: entry.result.clone(),
        error: entry.error.clone(),
        code: entry.code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Page {
        text: String,
    }

    /// Each job runs detect then translate; every stage waits for `release`.
    #[derive(Default)]
    struct Fake {
        release: Notify,
        /// The configuration in force; `closed` means none.
        version: AtomicUsize,
        closed: std::sync::atomic::AtomicBool,
        /// The configuration each job was keyed and run with.
        keyed_with: Mutex<Vec<usize>>,
        ran_with: Mutex<Vec<usize>>,
        runs: AtomicUsize,
        inside: AtomicUsize,
        most_inside_translate: AtomicUsize,
        fail: bool,
        fail_code: Option<&'static str>,
        refuse_cached: bool,
    }

    struct Input {
        key: Option<usize>,
        text: &'static str,
        translator: TranslatorView,
    }

    impl Input {
        const fn local(key: Option<usize>, text: &'static str) -> Self {
            Self { key, text, translator: TranslatorView::Local }
        }

        fn api() -> Self {
            Self { key: None, text: "x", translator: api_view() }
        }
    }

    impl JobInput for Input {
        fn translator(&self) -> &TranslatorView {
            &self.translator
        }
    }

    const API_VERSION: usize = usize::MAX;

    fn api_view() -> TranslatorView {
        TranslatorView::Api { host: "provider.example".to_owned() }
    }

    impl Pipeline for Fake {
        type Input = Input;
        type Output = Page;
        type Config = usize;

        fn config(&self) -> Option<usize> {
            (!self.closed.load(Ordering::SeqCst)).then(|| self.version.load(Ordering::SeqCst))
        }

        fn translator_view(&self, version: &usize) -> TranslatorView {
            if *version == API_VERSION { api_view() } else { TranslatorView::Local }
        }

        fn cache_key(&self, config: &usize, input: &Input) -> Option<Key> {
            self.keyed_with.lock().unwrap().push(*config);
            input.key.map(|n| Key::new(&(n, *config)).unwrap())
        }

        fn usable(&self, _: &Input, _: &Page) -> bool {
            !self.refuse_cached
        }

        fn weight(&self, page: &Page) -> usize {
            if page.text == "heavy" { MAX_FINISHED_BYTES / 2 + 1 } else { page.text.len() }
        }

        async fn run(&self, config: usize, input: Input, stages: &Stages) -> Result<Page, JobError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            self.ran_with.lock().unwrap().push(config);
            stages.run(StageId::Detect, Msg::capture(|| "Đang tìm vùng chữ…".to_owned()), async { Ok(()) }).await?;
            stages
                .run(StageId::Translate, Msg::capture(|| "Đang dịch…".to_owned()), async {
                    let now = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
                    self.most_inside_translate.fetch_max(now, Ordering::SeqCst);
                    self.release.notified().await;
                    self.inside.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await?;
            if let Some(code) = self.fail_code {
                Err(JobError::with_code(code, Msg::capture(|| "Model dịch lỗi.".to_owned())))
            } else if self.fail {
                Err(Msg::capture(|| "Model dịch lỗi.".to_owned()).into())
            } else {
                Ok(Page { text: input.text.to_owned() })
            }
        }
    }

    fn owner(session: &str) -> Owner {
        Owner { session: session.to_owned(), client: "c".repeat(64) }
    }

    fn client(id: &str) -> Owner {
        Owner { session: "a".to_owned(), client: id.to_owned() }
    }

    fn rate_jobs() -> (Jobs<Fake>, Arc<AtomicU64>) {
        let elapsed_ms = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&elapsed_ms);
        let now = Instant::now();
        let jobs = Jobs::with_clock(Fake { version: AtomicUsize::new(API_VERSION), ..Fake::default() }, move || {
            now + Duration::from_millis(clock.load(Ordering::Relaxed))
        });
        (jobs, elapsed_ms)
    }

    fn submit_and_cancel(jobs: &Jobs<Fake>, owner: &Owner, input: Input) -> Result<(), SubmitError> {
        let job = jobs.submit(owner.clone(), input)?;
        assert_eq!(jobs.cancel(owner, job.id).unwrap().status, Status::Cancelled);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn api_client_burst_refills_one_token_in_five_seconds() {
        let (jobs, elapsed) = rate_jobs();
        for _ in 0..12 {
            submit_and_cancel(&jobs, &client("one"), Input::api()).unwrap();
        }
        // The client id, irrespective of the Owner's session, owns the bucket.
        let same_client = Owner { session: "other".to_owned(), ..client("one") };
        assert_eq!(jobs.submit(same_client, Input::api()).unwrap_err(), SubmitError::RateLimited { retry_after_secs: 5 });
        elapsed.store(4_999, Ordering::Relaxed);
        assert_eq!(jobs.submit(client("one"), Input::api()).unwrap_err(), SubmitError::RateLimited { retry_after_secs: 1 });
        elapsed.store(5_000, Ordering::Relaxed);
        submit_and_cancel(&jobs, &client("one"), Input::api()).unwrap();
        assert_eq!(jobs.submit(client("one"), Input::api()).unwrap_err(), SubmitError::RateLimited { retry_after_secs: 5 });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn simultaneous_submissions_cannot_both_spend_the_last_token() {
        let (jobs, _) = rate_jobs();
        for _ in 0..11 {
            submit_and_cancel(&jobs, &client("one"), Input::api()).unwrap();
        }
        let start = Arc::new(tokio::sync::Barrier::new(2));
        let other = tokio::spawn({
            let jobs = jobs.clone();
            let start = Arc::clone(&start);
            async move {
                start.wait().await;
                jobs.submit(client("one"), Input::api())
            }
        });
        start.wait().await;
        let first = jobs.submit(client("one"), Input::api());
        let second = other.await.unwrap();
        assert_ne!(first.is_ok(), second.is_ok());
        let refused = first.err().or_else(|| second.err());
        assert_eq!(refused, Some(SubmitError::RateLimited { retry_after_secs: 5 }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn two_clients_share_the_installation_burst_and_refill() {
        let (jobs, elapsed) = rate_jobs();
        for id in ["one", "two"] {
            for _ in 0..12 {
                submit_and_cancel(&jobs, &client(id), Input::api()).unwrap();
            }
        }
        assert_eq!(jobs.submit(client("fresh"), Input::api()).unwrap_err(), SubmitError::RateLimited { retry_after_secs: 3 });
        elapsed.store(5_000, Ordering::Relaxed);
        submit_and_cancel(&jobs, &client("one"), Input::api()).unwrap();
        assert_eq!(jobs.submit(client("two"), Input::api()).unwrap_err(), SubmitError::RateLimited { retry_after_secs: 1 });
        elapsed.store(6_000, Ordering::Relaxed);
        submit_and_cancel(&jobs, &client("two"), Input::api()).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_jobs_are_accepted_even_with_empty_api_buckets() {
        let (jobs, _) = rate_jobs();
        for id in ["one", "two"] {
            for _ in 0..12 {
                submit_and_cancel(&jobs, &client(id), Input::api()).unwrap();
            }
        }
        jobs.inner.pipeline.version.store(0, Ordering::SeqCst);
        for _ in 0..25 {
            submit_and_cancel(&jobs, &client("one"), Input::local(None, "x")).unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_wrong_translator_or_full_queue_does_not_charge_tokens() {
        let (jobs, _) = rate_jobs();
        let first = client("one");
        let second = client("two");
        assert_eq!(jobs.submit(first.clone(), Input::local(None, "x")).unwrap_err(), SubmitError::TranslatorChanged);
        let pending: Vec<JobId> = (0..MAX_PENDING).map(|_| jobs.submit(first.clone(), Input::api()).unwrap().id).collect();
        assert_eq!(jobs.submit(second.clone(), Input::api()).unwrap_err(), SubmitError::Full);
        for id in pending {
            assert_eq!(jobs.cancel(&first, id).unwrap().status, Status::Cancelled);
        }
        for _ in 0..12 {
            submit_and_cancel(&jobs, &second, Input::api()).unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn api_client_buckets_are_bounded() {
        let (jobs, elapsed) = rate_jobs();
        for n in 0..65 {
            elapsed.store(n * 3_000, Ordering::Relaxed);
            submit_and_cancel(&jobs, &client(&n.to_string()), Input::api()).unwrap();
            let table = lock(&jobs.inner.table);
            assert!(table.api_limits.clients.len() <= 64);
        }
        let table = lock(&jobs.inner.table);
        assert_eq!(table.api_limits.clients.len(), 64);
        assert_eq!(table.api_limits.clients.front().map(|(id, _)| id.as_str()), Some("1"));
        assert_eq!(table.api_limits.clients.back().map(|(id, _)| id.as_str()), Some("64"));
    }

    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    async fn wait_status(jobs: &Jobs<Arc<Fake>>, id: JobId, status: Status) -> Snapshot<Page> {
        for _ in 0..200 {
            let snapshot = jobs.get(&owner("a"), id).unwrap();
            if snapshot.status == status {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job {id} never reached {status:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_job_runs_and_is_visible_only_to_its_owner() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let first = jobs.submit(owner("a"), Input::local(None, "xin chào")).unwrap();
        assert_eq!(first.status, Status::Queued);
        settle().await;
        assert!(jobs.get(&owner("b"), first.id).is_none(), "another session cannot see it");
        assert!(jobs.cancel(&owner("b"), first.id).is_none(), "nor cancel it");
        assert_eq!(jobs.translated(), 0);
        fake.release.notify_one();
        let done = wait_status(&jobs, first.id, Status::Done).await;
        assert_eq!(jobs.translated(), 1, "Bắt đầu sees the first translated page");
        assert_eq!(done.result.as_deref(), Some(&Page { text: "xin chào".to_owned() }));
        assert_eq!(done.timing.stages.iter().map(|s| s.id).collect::<Vec<_>>(), [StageId::Detect, StageId::Translate]);
        assert!(done.timing.complete);
        let json = serde_json::to_value(done.wire(crate::i18n::current())).unwrap();
        assert_eq!(json["stage"], "translating");
        assert_eq!(json["timing"]["stages"][1]["status"], "done");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn limits_pending_running_and_one_image_per_stage() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let ids: Vec<JobId> = (0..MAX_PENDING).map(|_| jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id).collect();
        assert_eq!(jobs.submit(owner("a"), Input::local(None, "x")).unwrap_err(), SubmitError::Full);
        settle().await;
        assert_eq!(fake.runs.load(Ordering::SeqCst), MAX_RUNNING, "only three run at once");
        let waiting = ids.iter().filter(|id| jobs.get(&owner("a"), **id).unwrap().label.get().starts_with("Đang chờ lượt: ")).count();
        assert_eq!(waiting, MAX_RUNNING - 1, "two wait for the translator held by the first");
        for _ in 0..MAX_PENDING {
            fake.release.notify_one();
            settle().await;
        }
        for id in &ids {
            wait_status(&jobs, *id, Status::Done).await;
        }
        assert_eq!(fake.most_inside_translate.load(Ordering::SeqCst), 1);
        assert_eq!(jobs.pending(), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_stops_queued_and_running_jobs_and_drops_late_results() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let running = jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id;
        settle().await;
        let cancelled = jobs.cancel(&owner("a"), running).unwrap();
        assert_eq!(cancelled.status, Status::Cancelled);
        fake.release.notify_one();
        settle().await;
        let after = jobs.get(&owner("a"), running).unwrap();
        assert_eq!((after.status, after.result), (Status::Cancelled, None));
        assert_eq!(after.timing.stages.last().map(|s| s.status), Some(Status::Cancelled));

        jobs.set_accepting(false);
        assert_eq!(jobs.submit(owner("a"), Input::local(None, "x")).unwrap_err(), SubmitError::Closed);
    }

    /// A job keeps the configuration of the moment it was accepted, for
    /// its cache key and its run, whatever is set while it waits.
    #[tokio::test(flavor = "current_thread")]
    async fn a_job_keeps_the_configuration_it_was_accepted_with() {
        let fake = Arc::new(Fake::default());
        fake.version.store(1, Ordering::SeqCst);
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let first = jobs.submit(owner("a"), Input::local(Some(7), "x")).unwrap().id;
        fake.version.store(2, Ordering::SeqCst);
        let second = jobs.submit(owner("a"), Input::local(Some(7), "y")).unwrap().id;
        fake.version.store(3, Ordering::SeqCst);
        for _ in 0..2 {
            settle().await;
            fake.release.notify_one();
        }
        wait_status(&jobs, first, Status::Done).await;
        wait_status(&jobs, second, Status::Done).await;
        assert_eq!(*fake.keyed_with.lock().unwrap(), [1, 2], "keyed with the configuration of their acceptance");
        assert_eq!(*fake.ran_with.lock().unwrap(), [1, 2], "and run with it, though 3 is in force now");
        // No configuration in force: nothing is accepted, nothing queued.
        fake.closed.store(true, Ordering::SeqCst);
        assert_eq!(jobs.submit(owner("a"), Input::local(None, "z")).unwrap_err(), SubmitError::NotReady);
        assert_eq!((jobs.pending(), jobs.busy()), (0, 0));
    }

    /// The queue closes only when no job task is alive, a cancelled job
    /// still inside a stage included, and the check and the close are one step.
    #[tokio::test(flavor = "current_thread")]
    async fn the_queue_closes_only_when_no_job_task_is_alive() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let id = jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id;
        settle().await;
        assert!(!jobs.close_if_idle(), "a running job keeps the queue open");
        jobs.cancel(&owner("a"), id).unwrap();
        assert_eq!((jobs.pending(), jobs.busy()), (0, 1), "cancelled, but still waiting for the worker");
        assert!(!jobs.close_if_idle(), "a cancelled job still inside a stage keeps it open too");
        assert!(jobs.submit(owner("a"), Input::local(None, "y")).is_ok(), "and the queue is still open");
        fake.release.notify_one();
        settle().await;
        fake.release.notify_one();
        settle().await;
        assert_eq!(jobs.busy(), 0);
        assert!(jobs.close_if_idle());
        assert_eq!(jobs.submit(owner("a"), Input::local(None, "z")).unwrap_err(), SubmitError::Closed);
        jobs.set_accepting(true);
        assert!(jobs.submit(owner("a"), Input::local(None, "z")).is_ok(), "reopened after the Save");
    }

    /// A job whose task never ran (the runtime shut down first) does not stay
    /// queued forever, and its place in the queue and the Save are freed.
    #[test]
    fn a_job_whose_task_never_ran_is_marked_failed() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let id = {
            let _inside = runtime.enter();
            jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id
        };
        assert_eq!(jobs.busy(), 1);
        drop(runtime);
        assert_eq!(jobs.busy(), 0, "the dropped task counted itself out");
        let snapshot = jobs.get(&owner("a"), id).unwrap();
        assert_eq!(snapshot.status, Status::Error);
        assert_eq!(jobs.pending(), 0);
        assert!(jobs.close_if_idle());
    }

    #[test]
    fn a_failed_job_error_is_shown_in_the_language_of_the_request() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let id = crate::i18n::render_in(Lang::Vi, || {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let id = {
                let _inside = runtime.enter();
                jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id
            };
            drop(runtime);
            id
        });
        let en = crate::i18n::render_in(Lang::En, || jobs.get(&owner("a"), id).unwrap());
        assert_eq!(en.status, Status::Error);
        assert_eq!(
            en.error.as_ref().map(|message| message.in_lang(Lang::En)),
            Some("The task stopped before it finished. Translate the image again.")
        );
        let vi = crate::i18n::render_in(Lang::Vi, || jobs.get(&owner("a"), id).unwrap());
        assert_eq!(vi.status, Status::Error);
        assert_eq!(
            vi.error.as_ref().map(|message| message.in_lang(Lang::Vi)),
            Some("Tác vụ dừng giữa chừng. Dịch lại ảnh.")
        );
    }

    /// A submit and a close racing from two threads: never both succeed
    /// (jobs here do not finish on their own, so an accepted job is alive).
    #[test]
    fn a_submit_and_a_close_never_both_succeed() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        for _ in 0..300 {
            let fake = Arc::new(Fake::default());
            let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
            let (for_submit, for_close) = (jobs.clone(), jobs.clone());
            let handle = runtime.handle().clone();
            let start = Arc::new(std::sync::Barrier::new(2));
            let start_too = Arc::clone(&start);
            let submitted = std::thread::spawn(move || {
                let _inside = handle.enter();
                start.wait();
                for_submit.submit(owner("a"), Input::local(None, "x")).is_ok()
            });
            let shut = std::thread::spawn(move || {
                start_too.wait();
                for_close.close_if_idle()
            });
            let (accepted, shut) = (submitted.join().unwrap(), shut.join().unwrap());
            assert!(!(accepted && shut), "a job was accepted into a queue a Save had closed");
            assert!(accepted || shut);
            jobs.cancel_all();
            for _ in 0..4 {
                fake.release.notify_waiters();
            }
        }
    }

    /// Cancel-and-resend must not stack work on a model that is still busy.
    #[tokio::test(flavor = "current_thread")]
    async fn a_cancelled_job_keeps_its_stage_until_the_worker_answers() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let first = jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id;
        settle().await;
        assert_eq!(fake.inside.load(Ordering::SeqCst), 1, "the first job is in the translator");
        assert_eq!(jobs.cancel(&owner("a"), first).unwrap().status, Status::Cancelled, "shown as cancelled at once");
        let second = jobs.submit(owner("a"), Input::local(None, "y")).unwrap().id;
        settle().await;
        assert!(jobs.get(&owner("a"), second).unwrap().label.get().starts_with("Đang chờ lượt: "), "the second waits");
        fake.release.notify_one();
        settle().await;
        fake.release.notify_one();
        wait_status(&jobs, second, Status::Done).await;
        assert_eq!(fake.most_inside_translate.load(Ordering::SeqCst), 1, "never two requests on the translator");
        assert_eq!(jobs.get(&owner("a"), first).unwrap().result, None, "the late result of the cancelled job is dropped");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn errors_are_reported_as_messages() {
        let fake = Arc::new(Fake { fail: true, ..Fake::default() });
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let id = jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id;
        fake.release.notify_one();
        let failed = wait_status(&jobs, id, Status::Error).await;
        assert_eq!(failed.error.as_ref().map(Msg::get), Some("Model dịch lỗi."));
        assert_eq!(failed.code, Some("job"));

        let coded = Arc::new(Fake { fail_code: Some("token-cap"), ..Fake::default() });
        let jobs = Jobs::new(Arc::clone(&coded), None, Generation::default(), CancellationToken::new());
        let id = jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id;
        coded.release.notify_one();
        let failed = wait_status(&jobs, id, Status::Error).await;
        assert_eq!(failed.error.as_ref().map(Msg::get), Some("Model dịch lỗi."));
        assert_eq!(failed.code, Some("token-cap"));
        let json = serde_json::to_value(failed.wire(crate::i18n::current())).unwrap();
        assert_eq!(json["code"], "token-cap");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cache_hits_skip_the_pipeline_unless_refused_or_stale() {
        let folder = tempfile::tempdir().unwrap();
        let cache = Arc::new(DiskCache::new(folder.path().to_path_buf()));
        let generation = Generation::default();
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), Some(Arc::clone(&cache)), generation.clone(), CancellationToken::new());

        let first = jobs.submit(owner("a"), Input::local(Some(1), "một")).unwrap().id;
        fake.release.notify_one();
        assert!(!wait_status(&jobs, first, Status::Done).await.cached);
        let second = jobs.submit(owner("a"), Input::local(Some(1), "khác")).unwrap().id;
        let hit = wait_status(&jobs, second, Status::Done).await;
        assert!(hit.cached && hit.timing.cache_hit == Some(true));
        assert_eq!(hit.result.as_deref().map(|p| p.text.as_str()), Some("một"));
        assert_eq!(fake.runs.load(Ordering::SeqCst), 1);

        // A runtime restart during the job: the result is returned but not cached.
        let third = jobs.submit(owner("a"), Input::local(Some(2), "ba")).unwrap().id;
        settle().await;
        generation.advance();
        fake.release.notify_one();
        wait_status(&jobs, third, Status::Done).await;
        assert!(cache.get::<Page>(&Key::new(&2).unwrap()).unwrap().is_none());

        let refusing = Arc::new(Fake { refuse_cached: true, ..Fake::default() });
        let strict = Jobs::new(Arc::clone(&refusing), Some(cache), Generation::default(), CancellationToken::new());
        let fourth = strict.submit(owner("a"), Input::local(Some(1), "bốn")).unwrap().id;
        settle().await;
        refusing.release.notify_one();
        for _ in 0..200 {
            if strict.get(&owner("a"), fourth).unwrap().status == Status::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let refused = strict.get(&owner("a"), fourth).unwrap();
        assert_eq!(refused.result.as_deref().map(|p| p.text.as_str()), Some("bốn"));
        assert_eq!(refused.timing.cache_hit, Some(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finished_jobs_are_capped() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let mut ids = Vec::new();
        for _ in 0..(MAX_FINISHED + 5) {
            let id = jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id;
            assert!(jobs.cancel(&owner("a"), id).is_some());
            ids.push(id);
        }
        // The next submit prunes the finished jobs.
        let last = jobs.submit(owner("a"), Input::local(None, "x")).unwrap();
        assert!(jobs.cancel(&owner("a"), last.id).is_some());
        let kept = ids.iter().filter(|id| jobs.get(&owner("a"), **id).is_some()).count();
        assert!(kept <= MAX_FINISHED, "{kept}");
        assert!(jobs.get(&owner("a"), ids[0]).is_none(), "the oldest went first");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finished_results_have_a_memory_budget() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let mut ids = Vec::new();
        for _ in 0..3 {
            let id = jobs.submit(owner("a"), Input::local(None, "heavy")).unwrap().id;
            fake.release.notify_one();
            wait_status(&jobs, id, Status::Done).await;
            ids.push(id);
        }
        // Each weighs just over half the budget: only the newest fits.
        assert!(jobs.get(&owner("a"), ids[0]).is_none() && jobs.get(&owner("a"), ids[1]).is_none());
        assert!(jobs.get(&owner("a"), ids[2]).is_some());
    }

    #[test]
    fn job_ids_parse_only_in_their_canonical_form() {
        let id = JobId(Uuid::new_v4());
        assert_eq!(id.to_string().parse::<JobId>().unwrap(), id);
        assert!(id.to_string().to_uppercase().parse::<JobId>().is_err());
        assert!(id.0.simple().to_string().parse::<JobId>().is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_after_stage_acquire_does_not_overwrite_cancelled_label_or_run_work() {
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), CancellationToken::new());
        let job_owner = owner("a");
        let job = jobs.submit(job_owner.clone(), Input::local(None, "x")).unwrap();
        let id = job.id;
        let jobs_in_hook = jobs.clone();
        let owner_in_hook = job_owner.clone();
        jobs.pause_after_stage_acquire(StageId::Translate, move || {
            let cancelled_snap = jobs_in_hook.cancel(&owner_in_hook, id).unwrap();
            assert_eq!(cancelled_snap.status, Status::Cancelled);
            assert_eq!(cancelled_snap.label, cancelled());
        });
        // Unblock Translate's `self.release.notified().await` if a worker enters `work` after cancel.
        fake.release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), jobs.wait_idle()).await.unwrap();

        let after = jobs.get(&job_owner, id).unwrap();
        assert_eq!(after.status, Status::Cancelled);
        assert_eq!(after.label, cancelled());
        assert_eq!(fake.most_inside_translate.load(Ordering::SeqCst), 0);
    }

    #[derive(Default)]
    struct BetweenStagesPipeline {
        before_translate: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Pipeline for BetweenStagesPipeline {
        type Input = Input;
        type Output = Page;
        type Config = usize;

        fn config(&self) -> Option<usize> {
            Some(0)
        }

        fn translator_view(&self, _: &usize) -> TranslatorView {
            TranslatorView::Local
        }

        fn cache_key(&self, _: &usize, _: &Input) -> Option<Key> {
            None
        }

        fn usable(&self, _: &Input, _: &Page) -> bool {
            true
        }

        fn weight(&self, page: &Page) -> usize {
            page.text.len()
        }

        async fn run(&self, _: usize, input: Input, stages: &Stages) -> Result<Page, JobError> {
            stages.run(StageId::Detect, Msg::capture(|| "Đang tìm vùng chữ…".to_owned()), async { Ok(()) }).await?;
            stages.run(StageId::Recognize, Msg::capture(|| "Đang đọc 1 vùng chữ…".to_owned()), async { Ok(()) }).await?;
            if let Some(hook) = lock(&self.before_translate).take() {
                hook();
            }
            stages.run(StageId::Translate, Msg::capture(|| "Đang dịch…".to_owned()), async { Ok(()) }).await?;
            Ok(Page { text: input.text.to_owned() })
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_before_begin_stage_does_not_overwrite_cancelled_label_or_append_stage() {
        let pipeline = Arc::new(BetweenStagesPipeline::default());
        let jobs = Jobs::new(Arc::clone(&pipeline), None, Generation::default(), CancellationToken::new());
        let job_owner = owner("a");
        let job = jobs.submit(job_owner.clone(), Input::local(None, "x")).unwrap();
        let id = job.id;
        let jobs_in_hook = jobs.clone();
        let owner_in_hook = job_owner.clone();
        *lock(&pipeline.before_translate) = Some(Box::new(move || {
            let cancelled_snap = jobs_in_hook.cancel(&owner_in_hook, id).unwrap();
            assert_eq!(cancelled_snap.status, Status::Cancelled);
            assert_eq!(cancelled_snap.label, cancelled());
        }));

        tokio::time::timeout(Duration::from_secs(5), jobs.wait_idle()).await.unwrap();

        let after = jobs.get(&job_owner, id).unwrap();
        assert_eq!(after.status, Status::Cancelled);
        assert_eq!(after.label, cancelled());
        assert!(
            !after.timing.stages.iter().any(|stage| stage.id == StageId::Translate),
            "cancelled job must not append a Translate stage record: {:?}",
            after.timing.stages
        );
    }

    fn with_clock_and_closing(
        pipeline: Fake,
        closing: CancellationToken,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Jobs<Fake> {
        let jobs = Jobs::new(pipeline, None, Generation::default(), closing);
        let mut limits = ApiLimits::new(clock());
        limits.clock = Some(Box::new(clock));
        lock(&jobs.inner.table).api_limits = limits;
        jobs
    }

    #[derive(Debug, PartialEq, Eq)]
    struct BucketSnapshot {
        tokens: u64,
        burst: u64,
        refill_secs: u64,
        updated: Instant,
    }

    impl BucketSnapshot {
        fn from_bucket(b: Bucket) -> Self {
            Self { tokens: b.tokens, burst: b.burst, refill_secs: b.refill_secs, updated: b.updated }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ApiLimitsSnapshot {
        installation: BucketSnapshot,
        clients: Vec<(String, BucketSnapshot)>,
    }

    fn snapshot_api_limits<P: Pipeline>(jobs: &Jobs<P>) -> ApiLimitsSnapshot {
        let table = lock(&jobs.inner.table);
        ApiLimitsSnapshot {
            installation: BucketSnapshot::from_bucket(table.api_limits.installation),
            clients: table
                .api_limits
                .clients
                .iter()
                .map(|(id, b)| (id.clone(), BucketSnapshot::from_bucket(*b)))
                .collect(),
        }
    }

    /// After `closing.cancel()`, even after `set_accepting(true)`, `submit`
    /// (local and API inputs) returns `Closed` and leaves `api_limits`, `pending()`,
    /// and `busy()` unchanged.
    #[tokio::test(flavor = "current_thread")]
    async fn closing_refuses_local_and_api_submits_even_after_reopen_without_charging_tokens() {
        // Local input
        let closing_local = CancellationToken::new();
        let fake_local = Arc::new(Fake::default());
        let jobs_local = Jobs::new(Arc::clone(&fake_local), None, Generation::default(), closing_local.clone());
        closing_local.cancel();
        jobs_local.set_accepting(true);
        assert_eq!(jobs_local.submit(owner("a"), Input::local(None, "x")).unwrap_err(), SubmitError::Closed);
        assert_eq!((jobs_local.pending(), jobs_local.busy()), (0, 0));

        // API input: spend 11 of 12 tokens so 1 token remains, then close.
        let closing_api = CancellationToken::new();
        let now = Instant::now();
        let jobs_api = with_clock_and_closing(
            Fake { version: AtomicUsize::new(API_VERSION), ..Fake::default() },
            closing_api.clone(),
            move || now,
        );
        for _ in 0..(CLIENT_BURST - 1) {
            submit_and_cancel(&jobs_api, &client("one"), Input::api()).unwrap();
        }
        let before = snapshot_api_limits(&jobs_api);
        let counts_before = (jobs_api.pending(), jobs_api.busy());
        closing_api.cancel();
        jobs_api.set_accepting(true);
        assert_eq!(jobs_api.submit(client("one"), Input::api()).unwrap_err(), SubmitError::Closed);
        let after = snapshot_api_limits(&jobs_api);
        assert_eq!(after, before);
        assert_eq!((jobs_api.pending(), jobs_api.busy()), counts_before);
    }

    /// `submit` returns `Closed` even when the queue is full or the
    /// pipeline has no config (closing is checked first).
    #[tokio::test(flavor = "current_thread")]
    async fn closing_is_checked_before_full_queue_or_missing_config() {
        let closing = CancellationToken::new();
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), closing.clone());
        for _ in 0..MAX_PENDING {
            jobs.submit(owner("a"), Input::local(None, "x")).unwrap();
        }
        closing.cancel();
        assert_eq!(jobs.submit(owner("a"), Input::local(None, "x")).unwrap_err(), SubmitError::Closed);
        for _ in 0..MAX_PENDING {
            fake.release.notify_one();
            settle().await;
        }
        tokio::time::timeout(Duration::from_secs(5), jobs.wait_idle()).await.unwrap();

        let closing_no_cfg = CancellationToken::new();
        let fake_no_cfg = Arc::new(Fake::default());
        fake_no_cfg.closed.store(true, Ordering::SeqCst);
        let jobs_no_cfg = Jobs::new(Arc::clone(&fake_no_cfg), None, Generation::default(), closing_no_cfg.clone());
        closing_no_cfg.cancel();
        assert_eq!(jobs_no_cfg.submit(owner("a"), Input::local(None, "x")).unwrap_err(), SubmitError::Closed);
    }

    /// Running and queued jobs end `Cancelled` with `result == None` on
    /// `closing.cancel()`, and a genuinely queued job never reaches `pipeline.run`.
    #[tokio::test(flavor = "current_thread")]
    async fn closing_cancels_running_and_queued_jobs_without_running_queued() {
        let closing = CancellationToken::new();
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), closing.clone());

        let mut running_ids = Vec::with_capacity(MAX_RUNNING);
        for _ in 0..MAX_RUNNING {
            running_ids.push(jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id);
        }
        settle().await;
        assert_eq!(fake.runs.load(Ordering::SeqCst), MAX_RUNNING);

        // With all MAX_RUNNING slots occupied, this job is genuinely queued.
        let queued_id = jobs.submit(owner("a"), Input::local(None, "queued")).unwrap().id;
        settle().await;
        assert_eq!(fake.runs.load(Ordering::SeqCst), MAX_RUNNING);

        closing.cancel();
        for _ in 0..MAX_RUNNING {
            fake.release.notify_one();
            settle().await;
        }
        tokio::time::timeout(Duration::from_secs(5), jobs.wait_idle()).await.unwrap();

        for id in running_ids.into_iter().chain(std::iter::once(queued_id)) {
            let snap = jobs.get(&owner("a"), id).unwrap();
            assert_eq!(snap.status, Status::Cancelled);
            assert_eq!(snap.result, None);
        }
        assert_eq!(fake.runs.load(Ordering::SeqCst), MAX_RUNNING);
    }

    struct OkAfterCancelPipeline {
        entered: Notify,
        release: Notify,
    }

    impl Pipeline for OkAfterCancelPipeline {
        type Input = Input;
        type Output = Page;
        type Config = usize;

        fn config(&self) -> Option<usize> {
            Some(0)
        }

        fn translator_view(&self, _: &usize) -> TranslatorView {
            TranslatorView::Local
        }

        fn cache_key(&self, _: &usize, _: &Input) -> Option<Key> {
            None
        }

        fn usable(&self, _: &Input, _: &Page) -> bool {
            true
        }

        fn weight(&self, page: &Page) -> usize {
            page.text.len()
        }

        async fn run(&self, _: usize, input: Input, _stages: &Stages) -> Result<Page, JobError> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(Page { text: input.text.to_owned() })
        }
    }

    /// A job whose result arrives after its token was cancelled by
    /// `closing` ends `Cancelled` with `result == None` (never `Done`).
    #[tokio::test(flavor = "current_thread")]
    async fn closing_forces_cancelled_even_when_pipeline_returns_ok_or_stage_releases() {
        let closing = CancellationToken::new();
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), closing.clone());
        let id = jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id;
        settle().await;
        assert_eq!(fake.inside.load(Ordering::SeqCst), 1);
        closing.cancel();
        fake.release.notify_one();
        let snap = wait_status(&jobs, id, Status::Cancelled).await;
        assert_eq!(snap.result, None);

        // Even if `pipeline.run` itself returns `Ok(...)` after `closing.cancel()`
        // without observing `stages.cancel()`, the job is still marked `Cancelled`.
        let closing_ok = CancellationToken::new();
        let late_ok = Arc::new(OkAfterCancelPipeline { entered: Notify::new(), release: Notify::new() });
        let jobs_ok = Jobs::new(Arc::clone(&late_ok), None, Generation::default(), closing_ok.clone());
        let ok_id = jobs_ok.submit(owner("a"), Input::local(None, "late")).unwrap().id;
        late_ok.entered.notified().await;
        closing_ok.cancel();
        late_ok.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), jobs_ok.wait_idle()).await.unwrap();
        let snap = jobs_ok.get(&owner("a"), ok_id).unwrap();
        assert_eq!(snap.status, Status::Cancelled);
        assert_eq!(snap.result, None);
    }

    /// Racing `submit` against `closing.cancel()` across 300 iterations.
    #[test]
    fn a_submit_and_closing_cancel_race_never_leaves_done_or_accepts_after() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        for _ in 0..300 {
            let closing = CancellationToken::new();
            let fake = Arc::new(Fake::default());
            let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), closing.clone());
            let for_submit = jobs.clone();
            let closing_b = closing.clone();
            let handle = runtime.handle().clone();
            let start = Arc::new(std::sync::Barrier::new(2));
            let start_b = Arc::clone(&start);

            let thread_a = std::thread::spawn(move || {
                let _inside = handle.enter();
                start.wait();
                for_submit.submit(owner("a"), Input::local(None, "x"))
            });
            let thread_b = std::thread::spawn(move || {
                start_b.wait();
                closing_b.cancel();
            });

            let submit_result = thread_a.join().unwrap();
            thread_b.join().unwrap();

            assert_eq!(jobs.submit(owner("a"), Input::local(None, "after")).unwrap_err(), SubmitError::Closed);
            if let Ok(snap) = submit_result {
                runtime.block_on(async {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while jobs.busy() > 0 {
                            fake.release.notify_waiters();
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    })
                    .await
                    .unwrap();
                });
                let after = jobs.get(&owner("a"), snap.id).unwrap();
                assert_eq!(after.status, Status::Cancelled);
                assert_eq!(after.result, None);
            }
        }
    }

    /// Regression without closing: `set_accepting(false)` -> Closed;
    /// `set_accepting(true)` -> accepted.
    #[tokio::test(flavor = "current_thread")]
    async fn without_closing_set_accepting_still_closes_and_reopens() {
        let closing = CancellationToken::new();
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), closing);
        jobs.set_accepting(false);
        assert_eq!(jobs.submit(owner("a"), Input::local(None, "x")).unwrap_err(), SubmitError::Closed);
        jobs.set_accepting(true);
        let id = jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id;
        fake.release.notify_one();
        assert_eq!(wait_status(&jobs, id, Status::Done).await.status, Status::Done);
    }

    /// `closing()` is false before and true after `cancel()`.
    #[test]
    fn closing_reports_whether_the_closing_token_is_cancelled() {
        let closing = CancellationToken::new();
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(fake, None, Generation::default(), closing.clone());
        assert!(!jobs.closing());
        closing.cancel();
        assert!(jobs.closing());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_finished_result_is_not_shown_once_the_app_closes() {
        let closing = CancellationToken::new();
        let fake = Arc::new(Fake::default());
        let jobs = Jobs::new(Arc::clone(&fake), None, Generation::default(), closing.clone());
        let id = jobs.submit(owner("a"), Input::local(None, "x")).unwrap().id;
        settle().await;
        fake.release.notify_one();
        wait_status(&jobs, id, Status::Done).await;

        let before = jobs.get(&owner("a"), id).unwrap();
        assert_eq!(before.status, Status::Done);
        assert_eq!(before.result.as_deref().map(|page| page.text.as_str()), Some("x"));

        closing.cancel();

        let after_get = jobs.get(&owner("a"), id).unwrap();
        assert_eq!(after_get.status, Status::Done);
        assert_eq!(after_get.result, None);

        let after_cancel = jobs.cancel(&owner("a"), id).unwrap();
        assert_eq!(after_cancel.status, Status::Done);
        assert_eq!(after_cancel.result, None);
    }
}
