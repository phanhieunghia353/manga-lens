//! One page through the workers: detect → OCR → translate → restore.
//!
//! Stage order and labels, request bodies (module contract v1), contract checks,
//! "no text found" and "no restoration" warnings, and restoration only with
//! the detector's mask. The result omits internal `pipeline` setup and the OCR
//! worker's raw `ocr` object. A worker's own error message is shown instead of
//! a bare "HTTP 400".

use crate::i18n::Msg;
use crate::text::{Text, arg, say};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use crate::api::PageRequest;
use crate::api_budget::{Budget, Day, Hold, estimate};
use crate::api_client::{ApiClient, ApiError, Endpoint};
use crate::api_config::{ApiConfig, ApiConfigError, JsonFormat};
use crate::api_key::{self, ApiKey, ApiUrl};
use crate::cache::Key;
use crate::contracts::{self, Detection, Reading, Restoration, TextLine};
use crate::identity::{self, Actual, Running};
use crate::jobs::{JobError, Pipeline, StageId, Stages, TranslatorView};
use crate::langid;
use crate::language::SourceLanguage;
use crate::settings::{Device, Settings, Translator};
use crate::translator::{self, SourceText, TranslateError};
use crate::workers::{HttpError, LlamaBackend, LostGpu, PostTarget, WorkerClient, WorkerId};

const CONTRACT_VERSION: &str = "1";
/// Default timeout for a module HTTP request.
const MODULE_TIMEOUT: Duration = Duration::from_secs(180);
const MODULE_LIMIT: usize = 2_000_000;
const DETECT_LIMIT: usize = 18_000_000;
const RESTORE_LIMIT: usize = 18_000_000;
/// What an image worker answers when a GPU chosen by hand stops working (`GPU_FAILED`
/// in `reader/ocr_device_selection.py`).
const GPU_FAILED: &str = "gpu-failed";
const MAX_WARNING: usize = 500;
#[must_use]
pub fn no_text() -> Msg {
    Msg::text(&Text::TextDetectionFoundNoTextYou)
}
/// Some regions were left as they are: OCR could not read them.
#[must_use]
pub fn skipped_regions(count: usize) -> Msg {
    Msg::capture(|| say(&Text::OcrCouldNotReadTextRegions { count: arg(&count) }))
}
#[must_use]
pub fn no_restoration() -> Msg {
    Msg::text(&Text::NoBackgroundRestorationOnlyOutlinedText)
}
#[must_use]
pub fn mask_too_large() -> Msg {
    Msg::text(&Text::NoBackgroundRestorationPageSText)
}

/// One translated region, as the extension draws it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Region {
    #[serde(flatten)]
    pub detection: Detection,
    pub original: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr_alternatives: Option<Vec<String>>,
    pub translated: String,
    /// Placed by the pipeline, not by hand in the editor.
    pub automatic: bool,
    pub paint_background: bool,
}

const fn default_cacheable() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageResult {
    pub regions: Vec<Region>,
    /// Kept in every language; the extension gets them in its own
    /// ([`crate::jobs::Snapshot::wire`]), the disk cache keeps them all.
    pub warnings: Vec<Msg>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restoration: Option<Restoration>,
    /// False when a stage ran on a different or unconfirmed device than the job's
    /// cache key recorded; never serialized to the browser or disk.
    #[serde(skip, default = "default_cacheable")]
    cacheable: bool,
}

/// The configuration the workers are running, set after each successful start.
#[derive(Clone, Debug)]
pub struct Active {
    pub settings: Settings,
    pub running: Running,
    /// [`identity::bundle_revision`] of this installation.
    pub bundle: String,
    /// Translation backend captured when a job is accepted.
    pub translator: ActiveTranslator,
    /// Shared with the app: pages mark here the workers that lost their GPU.
    pub lost_gpu: Arc<LostGpu>,
}

/// Selects the translator for a job's captured configuration.
#[derive(Clone, Debug)]
pub enum ActiveTranslator {
    /// The managed local llama worker.
    Local {
        /// The GGUF and options loaded by this worker.
        translator: Translator,
        /// The device actually used by the worker.
        device: Actual,
    },
    /// An OpenAI-compatible API with a shared daily token budget.
    Api(ApiActive),
}

/// Where an API request's key comes from.
#[derive(Clone)]
pub enum KeySource {
    /// Loaded from the address-bound key file on disk for each request.
    Saved,
    /// A key typed in the form and checked before Save, held only in memory.
    Typed(Arc<ApiKey>),
}

impl fmt::Debug for KeySource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Saved => formatter.write_str("Saved"),
            Self::Typed(_) => formatter.write_str("Typed(..)"),
        }
    }
}

/// Configuration and shared services for API translation.
#[derive(Clone)]
pub struct ApiActive {
    /// The non-secret API settings for this configuration.
    pub config: ApiConfig,
    /// The canonical address returned by [`ApiConfig::check`].
    pub url: ApiUrl,
    /// Where the request's key comes from.
    pub key: KeySource,
    /// Where the address-bound key and the shared budget are stored.
    pub runtime: PathBuf,
    /// The dedicated client for provider requests.
    pub client: Arc<ApiClient>,
    /// The shared budget ledger for this runtime.
    pub budget: Arc<Budget>,
}

impl fmt::Debug for ApiActive {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("ApiActive").finish_non_exhaustive()
    }
}

impl ApiActive {
    fn check(&self) -> Result<(), ApiConfigError> {
        if self.config.check()? != self.url {
            return Err(ApiConfigError::CanonicalUrl);
        }
        Ok(())
    }

    fn chat_settings(&self, format: JsonFormat) -> translator::Settings {
        translator::Settings {
            model: self.config.model.clone(),
            max_tokens: self.config.max_tokens,
            temperature: self.config.temperature,
            format: format.into(),
        }
    }

    pub(crate) async fn endpoint(&self) -> Result<Endpoint, TranslateError> {
        match (&self.url, &self.key) {
            (ApiUrl::Loopback(url), _) => Ok(Endpoint::Loopback { url: url.clone() }),
            (ApiUrl::Https(url), KeySource::Typed(key)) => Ok(Endpoint::Https { url: url.clone(), key: key.duplicate() }),
            (ApiUrl::Https(url), KeySource::Saved) => {
                let runtime = self.runtime.clone();
                let url = url.clone();
                tokio::task::spawn_blocking(move || match api_key::load(&runtime, &url) {
                    Ok(Some(key)) => Ok(Endpoint::Https { url, key }),
                    Ok(None) => Err(TranslateError::Backend(Msg::capture(|| say(&Text::NoKeySavedAddressEnterKey)))),
                    Err(error) => Err(TranslateError::Backend(Msg::capture(|| error.to_string()))),
                })
                .await
                .map_err(|_| TranslateError::Backend(Msg::capture(|| say(&Text::CouldNotReadApiKey))))?
            }
        }
    }
}

/// Hold before any network request is attempted. Marked unsent on the
/// underlying [`Hold`] so dropping it settles `0` even if the runtime is
/// shutting down and rejects the blocking cleanup task.
struct UnsentHold {
    hold: Option<Hold>,
    executor: Handle,
}

impl UnsentHold {
    fn new(mut hold: Hold, executor: Handle) -> Self {
        hold.mark_unsent();
        Self { hold: Some(hold), executor }
    }

    async fn settle_zero(mut self) {
        if let Some(hold) = self.hold.take() {
            let settlement = self.executor.spawn_blocking(move || {
                if let Err(error) = hold.settle(Some(0)) {
                    tracing::warn!(%error, "{}", say(&Text::CouldNotRecordApiRequestS));
                }
            });
            if let Err(error) = settlement.await {
                tracing::warn!(%error, "{}", say(&Text::TaskRecordingApiTokenUsageInterrupted));
            }
        }
    }

    fn into_in_flight(mut self) -> InFlightHold {
        let hold = self.hold.take().map(|mut hold| {
            hold.mark_sent();
            hold
        });
        InFlightHold {
            hold,
            executor: self.executor.clone(),
        }
    }
}

impl Drop for UnsentHold {
    fn drop(&mut self) {
        if let Some(hold) = self.hold.take() {
            // Nothing was sent yet: release the reservation at 0 off the async runtime.
            // `hold` is marked unsent, so if the executor is shutting down and rejects
            // this task, dropping the closure still settles 0 in `Hold::drop`.
            drop(self.executor.spawn_blocking(move || {
                if let Err(error) = hold.settle(Some(0)) {
                    tracing::warn!(%error, "{}", say(&Text::CouldNotRecordApiRequestS));
                }
            }));
        }
    }
}

/// Hold once `api.client.complete` is entered. Dropping it without explicit
/// settlement drops [`Hold`] on a blocking thread, charging the reserved
/// estimate (fail-closed).
struct InFlightHold {
    hold: Option<Hold>,
    executor: Handle,
}

impl InFlightHold {
    async fn settle(mut self, actual: Option<u64>) {
        if let Some(hold) = self.hold.take() {
            let settlement = self.executor.spawn_blocking(move || {
                if let Err(error) = hold.settle(actual) {
                    tracing::warn!(%error, "{}", say(&Text::CouldNotRecordApiRequestS));
                }
            });
            if let Err(error) = settlement.await {
                tracing::warn!(%error, "{}", say(&Text::TaskRecordingApiTokenUsageInterrupted));
            }
        }
    }
}

impl Drop for InFlightHold {
    fn drop(&mut self) {
        if let Some(hold) = self.hold.take() {
            // Let the ledger count the full estimate even after this future is gone.
            drop(self.executor.spawn_blocking(move || drop(hold)));
        }
    }
}

/// How cancellation behaves before and during a budgeted API request.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StopMode<'a> {
    /// No cancellation token.
    #[cfg(test)]
    None,
    /// Pre-send settles `0`; in-flight aborts immediately and settles the
    /// reserved estimate explicitly.
    AbortOn(&'a CancellationToken),
    /// Pre-send settles `0` on either token; in-flight lets the request finish
    /// on `finish` (sending no later pass) or aborts immediately on `abort`.
    FinishOrAbort { finish: &'a CancellationToken, abort: Option<&'a CancellationToken> },
}

impl<'a> StopMode<'a> {
    /// Whether any active cancellation token has been triggered.
    pub(crate) fn is_stopped(self) -> bool {
        match self {
            #[cfg(test)]
            Self::None => false,
            Self::AbortOn(abort) => abort.is_cancelled(),
            Self::FinishOrAbort { finish, abort } => {
                finish.is_cancelled() || abort.is_some_and(CancellationToken::is_cancelled)
            }
        }
    }

    /// The token that aborts an in-flight HTTP request, if any.
    const fn abort_token(self) -> Option<&'a CancellationToken> {
        match self {
            #[cfg(test)]
            Self::None => None,
            Self::AbortOn(abort) => Some(abort),
            Self::FinishOrAbort { abort, .. } => abort,
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InFlight {
    Finish,
    Abort,
}

/// Chat backend over the user's API with daily token budgeting.
///
/// Before `api.client.complete` is entered, the reservation is guarded by
/// [`UnsentHold`], so any pre-send cancel, endpoint error, or dropped future
/// settles `0` and sends nothing. The endpoint wait itself is not abandoned: a
/// saved-key load may delete the key file (another address, unreadable), so it
/// must not keep running detached while a Save writes a new key. Immediately
/// before sending, [`UnsentHold::into_in_flight`] transitions to
/// [`InFlightHold`]: an abort token in [`StopMode`] aborts the HTTP request,
/// wipes the decrypted endpoint, settles the full reserved estimate, and
/// returns [`TranslateError::Stopped`], while [`StopMode::FinishOrAbort`]
/// without `abort` cancelled lets the in-flight reply settle real usage and
/// skips any later pass.
struct BudgetedBackend<'a> {
    api: &'a ApiActive,
    stop: StopMode<'a>,
    #[cfg(test)]
    after_endpoint: Option<Box<dyn FnOnce() + Send>>,
}

impl<'a> BudgetedBackend<'a> {
    const fn with_stop(api: &'a ApiActive, stop: StopMode<'a>) -> Self {
        Self {
            api,
            stop,
            #[cfg(test)]
            after_endpoint: None,
        }
    }

    #[cfg(test)]
    const fn with_in_flight(api: &'a ApiActive, stop: Option<&'a CancellationToken>, in_flight: InFlight) -> Self {
        let mode = match (stop, in_flight) {
            (None, _) => StopMode::None,
            (Some(token), InFlight::Abort) => StopMode::AbortOn(token),
            (Some(token), InFlight::Finish) => StopMode::FinishOrAbort { finish: token, abort: None },
        };
        Self::with_stop(api, mode)
    }

    #[cfg(test)]
    const fn new(api: &'a ApiActive, stop: Option<&'a CancellationToken>) -> Self {
        Self::with_in_flight(api, stop, InFlight::Finish)
    }

    fn stopped(&self) -> bool {
        self.stop.is_stopped()
    }
}

impl translator::ChatBackend for BudgetedBackend<'_> {
    async fn complete(&mut self, body: Value) -> Result<Value, TranslateError> {
        let api = self.api;
        if self.stopped() {
            return Err(TranslateError::Stopped);
        }
        // reqwest's JSON request uses the same compact serde_json encoding.
        let bytes = serde_json::to_vec(&body)
            .map_err(|_| TranslateError::Backend(Msg::capture(|| say(&Text::CouldNotEncodeApiRequestAs))))?
            .len();
        let messages = body.get("messages").and_then(Value::as_array).map_or(0, Vec::len);
        let tokens = estimate(bytes, api.config.max_tokens, messages);
        let budget = Arc::clone(&api.budget);
        let cap = api.config.daily_cap;
        let executor = Handle::current();
        let hold = tokio::task::spawn_blocking(move || {
            let hold = budget.reserve(tokens, cap, Day::today())?;
            Ok::<_, crate::api_budget::BudgetError>(UnsentHold::new(hold, executor))
        })
        .await
        .map_err(|_| TranslateError::Backend(Msg::capture(|| say(&Text::CouldNotReserveTokensApiRequest))))?
        .map_err(TranslateError::Budget)?;

        // The reservation waited for the disk: look again before reading the key or sending.
        if self.stopped() {
            hold.settle_zero().await;
            return Err(TranslateError::Stopped);
        }
        let endpoint = match api.endpoint().await {
            Ok(endpoint) => endpoint,
            Err(error) => {
                hold.settle_zero().await;
                return Err(error);
            }
        };
        #[cfg(test)]
        if let Some(hook) = self.after_endpoint.take() {
            hook();
        }
        // Loading/decrypting a saved HTTPS key waited on disk/DPAPI: look again before sending.
        if self.stopped() {
            // Wipe the decrypted key before awaiting the ledger write.
            drop(endpoint);
            hold.settle_zero().await;
            return Err(TranslateError::Stopped);
        }
        // Transition right before entering the network call: any drop from here
        // onward must settle the estimate because the provider may receive it.
        let hold = hold.into_in_flight();
        let stop = self.stop;
        let stopped = move || stop.is_stopped();
        let outcome = match self.stop.abort_token() {
            Some(abort) => tokio::select! {
                biased;
                () = abort.cancelled() => None,
                result = api.client.complete(&endpoint, &body, &stopped) => Some(result),
            },
            None => Some(api.client.complete(&endpoint, &body, &stopped).await),
        };
        // Wipe the decrypted key before awaiting the ledger write.
        drop(endpoint);
        let Some(result) = outcome else {
            // The request may have reached the provider before abort: settle
            // explicitly with the full estimate (never undercount, never drop unsettled).
            hold.settle(None).await;
            return Err(TranslateError::Stopped);
        };
        // A reply that reports 0 tokens did cost something (the request was read):
        // treat it as missing, so the reserved estimate stays counted.
        // A request the provider rejected before work, or that never connected,
        // cost nothing; any other error keeps the reserved estimate.
        let actual = match &result {
            Ok(reply) => reply.pointer("/usage/total_tokens").and_then(Value::as_u64).filter(|&tokens| tokens > 0),
            Err(error) if error.rejected_before_work() => Some(0),
            Err(_) => None,
        };
        hold.settle(actual).await;
        result.map_err(|error| match error {
            ApiError::Refused => TranslateError::Refused,
            ApiError::FormatUnsupported => TranslateError::FormatUnsupported,
            ApiError::Stopped => TranslateError::Stopped,
            error => TranslateError::Backend(Msg::capture(|| error.to_string())),
        })
    }
}

/// Translates through the budgeted backend with explicit cancel handling via
/// [`StopMode`]: pre-send cancels (including while loading a saved HTTPS key)
/// settle at `0` and send nothing; once a request is in flight, `stop` chooses
/// whether cancel awaits and settles real usage or aborts and settles the
/// reserved estimate. No follow-up pass is sent after cancel.
pub(crate) async fn translate_api_until(
    api: &ApiActive,
    page: &translator::Page,
    format: JsonFormat,
    stop: StopMode<'_>,
) -> Result<Vec<String>, TranslateError> {
    translator::translate(page, &api.chat_settings(format), &mut BudgetedBackend::with_stop(api, stop)).await
}

#[cfg(test)]
async fn translate_api(api: &ApiActive, page: &translator::Page, format: JsonFormat) -> Result<Vec<String>, TranslateError> {
    translator::translate(page, &api.chat_settings(format), &mut BudgetedBackend::new(api, None)).await
}

#[derive(Clone, Copy, Debug)]
pub struct Ports {
    pub detector: u16,
    pub ocr: u16,
    pub restorer: u16,
    pub translator: u16,
}

impl Default for Ports {
    fn default() -> Self {
        Self { detector: WorkerId::Detector.port(), ocr: WorkerId::Ocr.port(), restorer: WorkerId::Restorer.port(), translator: WorkerId::Translator.port() }
    }
}

pub struct ImagePipeline {
    client: Arc<WorkerClient>,
    ports: Ports,
    active: RwLock<Option<Arc<Active>>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Request<'a, R: Serialize> {
    contract_version: &'static str,
    image: &'a str,
    width: u32,
    height: u32,
    source_language: SourceLanguage,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_mask: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    regions: Option<R>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RestoreRequest<'a> {
    contract_version: &'static str,
    image: &'a str,
    mask: &'a str,
    regions: Vec<RestoreRegion<'a>>,
    /// Regions OCR could not read: left as they are, so the restorer erases
    /// nothing of them, even next to a region it erases.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    keep_regions: Vec<RestoreRegion<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RestoreRegion<'a> {
    id: &'a str,
    #[serde(rename = "box")]
    bbox: [f64; 4],
    #[serde(skip_serializing_if = "Option::is_none")]
    text_lines: Option<&'a Vec<TextLine>>,
}

impl ImagePipeline {
    #[must_use]
    pub fn new(client: Arc<WorkerClient>, ports: Ports) -> Self {
        Self { client, ports, active: RwLock::new(None) }
    }

    /// Called after the runtime starts (`Some`) or stops (`None`). A job keeps
    /// the one taken when it was accepted ([`Pipeline::config`]), so it never
    /// sees two configurations, whatever is set while it waits. An invalid API
    /// configuration leaves the pipeline inactive.
    pub fn set_active(&self, active: Option<Active>) {
        let active = active.filter(|active| {
            if let ActiveTranslator::Api(api) = &active.translator
                && let Err(error) = api.check()
            {
                tracing::warn!(%error, "{}", say(&Text::CouldNotActivateApiTranslationConfiguration));
                return false;
            }
            true
        });
        // Plain replacement: a panic elsewhere cannot leave half a value here.
        *self.active.write().unwrap_or_else(PoisonError::into_inner) = active.map(Arc::new);
    }

    fn active(&self) -> Option<Arc<Active>> {
        self.active.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// A request to an image worker for this job. A job cancelled (or the app
    /// closing) before the page is sent, also while the worker's `/health`
    /// proof is awaited, sends nothing.
    async fn module(&self, worker: WorkerId, port: u16, path: &str, body: &impl Serialize, limit: usize, stop: &CancellationToken) -> Result<Value, Msg> {
        let target = PostTarget { worker, port, path, limit, timeout: MODULE_TIMEOUT };
        self.client.post(&target, body, stop).await.map_err(|error| match &error {
            HttpError::Status { status: 500, message: Some(code) } if code == GPU_FAILED => Msg::capture(|| say(&Text::GpuFailed { name: arg(&worker.name()) })),
            _ => Msg::capture(|| format!("{}: {error}", worker.name())),
        })
    }

    async fn translate_page(&self, active: &Active, page: &translator::Page, stages: &Stages) -> Result<Vec<String>, JobError> {
        let count = page.regions.len();
        let mut translate_code = "job";
        let translated = stages
            .run(StageId::Translate, Msg::capture(|| say(&Text::TranslatingPassages { count: arg(&count) })), async {
                let result = match &active.translator {
                    ActiveTranslator::Local { translator, .. } => {
                        let options = translator.options;
                        let chat = translator::Settings {
                            model: crate::workers::MODEL_ALIAS.to_owned(),
                            max_tokens: options.max_tokens,
                            temperature: Some(options.temperature),
                            format: translator::Format::Llama,
                        };
                        let mut backend = LlamaBackend { client: &self.client, port: self.ports.translator, stop: stages.cancel() };
                        translator::translate(page, &chat, &mut backend).await
                    }
                    // Abort an in-flight API call on job cancel (settling the estimate)
                    // so the Translate gate and Jobs::busy() free immediately for Save.
                    ActiveTranslator::Api(api) => translate_api_until(api, page, api.config.format, StopMode::AbortOn(stages.cancel())).await,
                };
                result.map_err(|error| match error {
                    TranslateError::Stopped => crate::jobs::cancelled(),
                    other => {
                        translate_code = other.code();
                        Msg::capture(|| other.to_string())
                    }
                })
            })
            .await;
        translated.map_err(|message| {
            let code = if stages.cancel().is_cancelled() { "job" } else { translate_code };
            JobError::with_code(code, message)
        })
    }
}

/// A module contract v1 request for `input`.
const fn request<R: Serialize>(input: &PageRequest, include_mask: Option<bool>, regions: Option<R>) -> Request<'_, R> {
    Request {
        contract_version: CONTRACT_VERSION,
        image: input.image.as_str(),
        width: input.width,
        height: input.height,
        source_language: input.source,
        include_mask,
        regions,
    }
}

/// The regions OCR read, with what it read, and those it could not read; in page order.
struct Split {
    detections: Vec<Detection>,
    readings: Vec<Reading>,
    skipped: Vec<Detection>,
}

fn split(detections: Vec<Detection>, readings: Vec<Option<Reading>>) -> Split {
    let mut split = Split { detections: Vec::with_capacity(detections.len()), readings: Vec::with_capacity(readings.len()), skipped: Vec::new() };
    for (detection, reading) in detections.into_iter().zip(readings) {
        match reading {
            Some(reading) => {
                split.detections.push(detection);
                split.readings.push(reading);
            }
            None => split.skipped.push(detection),
        }
    }
    split
}

/// The OCR worker's note when it fell back to another device, if it sent a
/// usable one. The worker's own words (not an app text): the same in every language.
fn fallback_warning(ocr: &Value) -> Option<Msg> {
    let reason = ocr.pointer("/ocr/fallbackReason")?.as_str()?;
    (!reason.trim().is_empty()).then(|| {
        let note: String = reason.chars().take(MAX_WARNING).collect();
        Msg::capture(|| note.clone())
    })
}

/// Checks a stage response's `execution.device` against the user's chosen device
/// and the device recorded in the job's cache key.
/// Returns `(matches_key, warning)`.
fn check_stage_device(
    worker: WorkerId,
    chosen: Device,
    expected: Actual,
    response: &Value,
    has_fallback_reason: bool,
    lost_gpu: &LostGpu,
) -> Result<(bool, Option<Msg>), JobError> {
    let actual = Actual::from_json(response.pointer("/execution/device"));
    if chosen == Device::Gpu {
        match actual {
            Actual::Gpu => {}
            Actual::Cpu => {
                return Err(JobError::from(Msg::capture(|| say(&Text::RanCpuInsteadChosenGpuChoose { name: arg(&worker.name()) }))));
            }
            Actual::Unknown => {
                return Err(JobError::from(Msg::capture(|| say(&Text::CouldNotConfirmRanGpuChoose { name: arg(&worker.name()) }))));
            }
        }
    }
    if chosen == Device::Auto && actual == Actual::Cpu && response.pointer("/execution/gpuLost") == Some(&Value::Bool(true)) {
        lost_gpu.mark(worker);
    }
    if actual == Actual::Unknown || actual != expected {
        let warning = (!has_fallback_reason).then(|| {
            Msg::capture(|| {
                if actual == Actual::Unknown {
                    say(&Text::CouldNotConfirmDeviceUsedPage { name: arg(&worker.name()) })
                } else {
                    say(&Text::ProcessedPageDifferentDeviceThanExpected { name: arg(&worker.name()) })
                }
            })
        });
        return Ok((false, warning));
    }
    Ok((true, None))
}

impl Pipeline for ImagePipeline {
    type Input = PageRequest;
    type Output = PageResult;
    type Config = Arc<Active>;

    fn config(&self) -> Option<Arc<Active>> {
        self.active()
    }

    fn translator_view(&self, active: &Arc<Active>) -> TranslatorView {
        match &active.translator {
            ActiveTranslator::Local { .. } => TranslatorView::Local,
            ActiveTranslator::Api(api) => TranslatorView::Api { host: api.url.host().to_owned() },
        }
    }

    fn cache_key(&self, active: &Arc<Active>, input: &PageRequest) -> Option<Key> {
        if input.bypass_cache || active.running.detector == Actual::Unknown || active.running.ocr == Actual::Unknown || active.running.restorer == Some(Actual::Unknown) {
            return None;
        }
        let page = identity::Page { image_sha256: &input.image_sha256, source: input.source, target: input.target };
        let key = match &active.translator {
            ActiveTranslator::Local { translator, device } => {
                if *device == Actual::Unknown || active.running.translator == Some(Actual::Unknown) {
                    return None;
                }
                identity::key(&active.bundle, &active.settings, active.running, &page, translator, *device)
            }
            ActiveTranslator::Api(api) => identity::key_with_api(&active.bundle, &active.settings, active.running, &page, &api.config),
        };
        match key {
            Ok(key) => Some(key),
            Err(error) => {
                tracing::warn!(%error, "cache key not built; the page is not cached");
                None
            }
        }
    }

    /// A cached page in another language than the one asked for is not used.
    fn usable(&self, input: &PageRequest, cached: &PageResult) -> bool {
        let pairs = cached.regions.iter().map(|region| (region.detection.id.as_str(), region.translated.as_str()));
        langid::wrong_language(pairs, input.target).is_none()
    }

    fn cacheable(&self, page: &PageResult) -> bool {
        page.cacheable
    }

    /// Restoration patches dominate; text and geometry are counted roughly.
    fn weight(&self, page: &PageResult) -> usize {
        let patches = page.restoration.as_ref().map_or(0, |r| r.patches.iter().fold(0_usize, |sum, p| sum.saturating_add(p.image.len())));
        let regions = page.regions.iter().fold(0_usize, |sum, r| sum.saturating_add(r.original.len()).saturating_add(r.translated.len()).saturating_add(512));
        patches.saturating_add(regions)
    }

    async fn run(&self, active: Arc<Active>, input: PageRequest, stages: &Stages) -> Result<PageResult, JobError> {
        let settings = &active.settings;
        let ports = self.ports;
        let detect = request(&input, settings.restoration.then_some(true), None::<()>);
        let detected = stages.run(StageId::Detect, Msg::text(&Text::FindingText), self.module(WorkerId::Detector, ports.detector, "/detect", &detect, DETECT_LIMIT, stages.cancel())).await?;
        let detections = contracts::detections(&detected).map_err(|error| Msg::capture(|| error.to_string()))?;
        let (mut cacheable, detect_warning) = check_stage_device(WorkerId::Detector, settings.detector.device, active.running.detector, &detected, false, &active.lost_gpu)?;
        if detections.is_empty() {
            // The extension shows the first warning only: "no text" comes first.
            let warnings = std::iter::once(no_text()).chain(detect_warning).collect();
            return Ok(PageResult { regions: Vec::new(), warnings, restoration: None, cacheable });
        }
        let mut warnings: Vec<Msg> = detect_warning.into_iter().collect();

        let count = detections.len();
        let recognize = request(&input, None, Some(&detections));
        let ocr = stages
            .run(StageId::Recognize, Msg::capture(|| say(&Text::ReadingTextRegions { count: arg(&count) })), self.module(WorkerId::Ocr, ports.ocr, "/recognize", &recognize, MODULE_LIMIT, stages.cancel()))
            .await?;
        let ocr_fallback = fallback_warning(&ocr);
        let (ocr_cacheable, ocr_warning) = check_stage_device(WorkerId::Ocr, settings.ocr.device, active.running.ocr, &ocr, ocr_fallback.is_some(), &active.lost_gpu)?;
        cacheable &= ocr_cacheable;
        let readings = contracts::recognized(&ocr, &detections).map_err(|error| Msg::capture(|| error.to_string()))?;
        warnings.extend(ocr_fallback);
        warnings.extend(ocr_warning);
        // A region OCR could not read goes no further: it is neither translated,
        // erased by the restorer, nor drawn. The contract keeps at least one.
        let Split { detections, readings, skipped } = split(detections, readings);
        if !skipped.is_empty() {
            warnings.push(skipped_regions(skipped.len()));
        }

        let page = translator::Page {
            source: input.source,
            target: input.target,
            regions: detections
                .iter()
                .zip(&readings)
                .map(|(detection, reading)| SourceText { id: detection.id.clone(), original: reading.original.clone(), ocr_alternatives: reading.ocr_alternatives.clone() })
                .collect(),
        };
        let translations = self.translate_page(&active, &page, stages).await?;

        let restoration = if settings.restoration {
            if let Some(mask) = detected.pointer("/segmentation/pngBase64").and_then(Value::as_str) {
                let body = RestoreRequest {
                    contract_version: CONTRACT_VERSION,
                    image: &input.image,
                    mask,
                    regions: detections.iter().map(|d| RestoreRegion { id: &d.id, bbox: d.bbox, text_lines: d.text_lines.as_ref() }).collect(),
                    keep_regions: skipped.iter().map(|d| RestoreRegion { id: &d.id, bbox: d.bbox, text_lines: d.text_lines.as_ref() }).collect(),
                };
                let restored = stages
                    .run(StageId::Restore, Msg::text(&Text::RemovingOriginalTextRestoringBackground), self.module(WorkerId::Restorer, ports.restorer, "/restore", &body, RESTORE_LIMIT, stages.cancel()))
                    .await?;
                let expected = active.running.restorer.unwrap_or(Actual::Unknown);
                let (same_device, warning) = check_stage_device(WorkerId::Restorer, settings.restorer_device, expected, &restored, false, &active.lost_gpu)?;
                cacheable &= same_device;
                warnings.extend(warning);
                Some(contracts::restoration(&restored).map_err(|error| Msg::capture(|| error.to_string()))?)
            } else if detected.pointer("/segmentation/maskTooLarge").and_then(Value::as_bool) == Some(true) {
                warnings.push(mask_too_large());
                None
            } else {
                return Err(JobError::from(Msg::capture(|| say(&Text::TextDetectionGaveNoTextMask))));
            }
        } else {
            warnings.push(no_restoration());
            None
        };

        let regions = detections
            .into_iter()
            .zip(readings)
            .zip(translations)
            .map(|((detection, reading), translated)| Region {
                detection,
                original: reading.original,
                ocr_alternatives: reading.ocr_alternatives,
                translated,
                automatic: true,
                paint_background: false,
            })
            .collect();
        Ok(PageResult { regions, warnings, restoration, cacheable })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::SocketAddr;
    use std::path::Path;
    use std::sync::Mutex;

    use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
    use axum::{Json, Router, routing::post};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::sync::{Notify, mpsc, oneshot};
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    use super::*;
    use crate::api_budget::{BudgetError, Usage};
    use crate::api_config::new_config_id;
    use crate::api_mode::{ProbeError, probe};
    use crate::jobs::{Jobs, Owner, StageId, Stages, Status};
    use crate::language::Language;
    use crate::translator::ChatBackend;
    use crate::workers::MODEL_ALIAS;

    const ENDPOINT: &str = "/v1/chat/completions";
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// Teardown can drop a pre-send reservation after the runtime stopped: the
    /// blocking task its `Drop` submits is then rejected and the raw `Hold` is
    /// dropped with it. Nothing was sent, so the ledger must still settle 0.
    #[test]
    fn unsent_hold_dropped_after_runtime_shutdown_settles_zero() {
        // One day for the whole test, so a run across midnight cannot hide a hold.
        let today = Day::today();
        let folder = tempfile::tempdir().unwrap();
        let budget = Budget::load(folder.path(), today);
        let hold = budget.reserve(321, None, today).unwrap();
        assert_eq!(budget.usage(today), Usage { used: 0, held: 321, estimated: false });

        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let executor = runtime.handle().clone();
        drop(runtime);
        drop(UnsentHold::new(hold, executor));

        let settled = Usage { used: 0, held: 0, estimated: false };
        assert_eq!(budget.usage(today), settled);
        assert_eq!(Budget::load(folder.path(), today).usage(today), settled);
    }

    struct FakeServer {
        address: SocketAddr,
        calls: mpsc::UnboundedReceiver<(Value, Usage)>,
        task: JoinHandle<()>,
    }

    impl FakeServer {
        async fn start(budget: Arc<Budget>, replies: impl IntoIterator<Item = (StatusCode, Value)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (record, calls) = mpsc::unbounded_channel();
            let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
            let app = Router::new().route(
                ENDPOINT,
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let replies = Arc::clone(&replies);
                    let record = record.clone();
                    let budget = Arc::clone(&budget);
                    async move {
                        assert!(!headers.contains_key(AUTHORIZATION));
                        record.send((body, budget.usage(Day::today()))).unwrap();
                        let (status, value) = replies.lock().unwrap().pop_front().unwrap();
                        (status, Json(value))
                    }
                }),
            );
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self { address, calls, task }
        }
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn active(runtime: &Path, budget: Arc<Budget>, url: String, daily_cap: Option<u64>) -> ApiActive {
        let config = ApiConfig {
            url,
            model: "test-model".into(),
            format: JsonFormat::JsonObject,
            max_tokens: 128,
            temperature: None,
            daily_cap,
            config_id: new_config_id(),
        };
        ApiActive { url: config.check().unwrap(), config, key: KeySource::Saved, runtime: runtime.to_owned(), client: Arc::new(ApiClient::new().unwrap()), budget }
    }

    fn body() -> Value {
        json!({"model": "test-model", "max_tokens": 128, "messages": [{"role": "user", "content": "Đọc chữ"}]})
    }

    fn estimated_tokens(body: &Value) -> u64 {
        estimate(serde_json::to_vec(body).unwrap().len(), 128, body["messages"].as_array().unwrap().len())
    }

    fn usage(used: u64, held: u64, estimated: bool) -> Usage {
        Usage { used, held, estimated }
    }

    /// The ledger file as written by the settlement itself: read it before
    /// [`assert_usage`], whose `Budget::load` folds leftover holds and rewrites it.
    fn assert_settled_on_disk(api: &ApiActive, estimate: u64) {
        let raw = std::fs::read(api.runtime.join(crate::api_budget::FILE)).unwrap();
        let ledger: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(ledger["day"], Day::today().to_string());
        assert_eq!(ledger["used"], estimate);
        assert_eq!(ledger["estimated"], true);
        assert_eq!(ledger["holds"].as_array().unwrap().len(), 0, "no pending hold on disk");
    }

    fn assert_usage(api: &ApiActive, expected: Usage) {
        let day = Day::today();
        assert_eq!(api.budget.usage(day), expected);
        assert_eq!(Budget::load(&api.runtime, day).usage(day), expected);
    }

    #[tokio::test]
    async fn api_request_reserves_then_settles_provider_usage() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let reply = json!({"usage": {"total_tokens": 23}});
        let mut server = FakeServer::start(Arc::clone(&budget), [(StatusCode::OK, reply.clone())]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        let request = body();

        let result = timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, None).complete(request.clone())).await.unwrap().unwrap();
        assert_eq!(result, reply);
        let (received, when_sent) = server.calls.try_recv().unwrap();
        assert_eq!(received, request);
        assert_eq!(when_sent, usage(0, estimated_tokens(&request), false));
        assert_usage(&api, usage(23, 0, false));
    }

    #[tokio::test]
    async fn a_reply_reporting_zero_tokens_keeps_the_estimate() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let reply = json!({"usage": {"total_tokens": 0}});
        let server = FakeServer::start(Arc::clone(&budget), [(StatusCode::OK, reply)]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        let request = body();
        timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, None).complete(request.clone())).await.unwrap().unwrap();
        assert_usage(&api, usage(estimated_tokens(&request), 0, true));
    }

    #[tokio::test]
    async fn api_cap_refuses_before_a_connection() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let api = active(runtime.path(), budget, format!("http://{address}{ENDPOINT}"), Some(1));

        let result = timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, None).complete(body())).await.unwrap();
        let error = result.unwrap_err();
        assert!(matches!(error, TranslateError::Budget(BudgetError::Cap { cap: 1 })));
        assert_eq!(error.code(), "token-cap");
        assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
        assert_usage(&api, usage(0, 0, false));
    }

    #[tokio::test]
    async fn rejected_requests_do_not_consume_daily_budget() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let server = FakeServer::start(
            Arc::clone(&budget),
            [
                (StatusCode::BAD_REQUEST, json!({"error": {"message": "bad model"}})),
                (StatusCode::TOO_MANY_REQUESTS, json!({"error": {"message": "slow down"}})),
                (StatusCode::INTERNAL_SERVER_ERROR, json!({"error": {"message": "boom"}})),
            ],
        )
        .await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        let request = body();
        let reserved = estimated_tokens(&request);

        assert!(timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, None).complete(request.clone())).await.unwrap().is_err());
        assert_usage(&api, usage(0, 0, false));

        assert!(timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, None).complete(request.clone())).await.unwrap().is_err());
        assert_usage(&api, usage(0, 0, false));

        assert!(timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, None).complete(request)).await.unwrap().is_err());
        assert_usage(&api, usage(reserved, 0, true));
    }

    #[tokio::test]
    async fn api_truncation_reports_truncated_code_and_api_message() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let reply = json!({"choices": [{"finish_reason": "length", "message": {"content": ""}}], "usage": {"total_tokens": 128}});
        let server = FakeServer::start(Arc::clone(&budget), [(StatusCode::OK, reply)]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);

        let error = timeout(TEST_TIMEOUT, translate_api(&api, &translator::sample_page(), api.config.format)).await.unwrap().unwrap_err();
        assert!(matches!(error, TranslateError::Truncated { local: false }));
        assert_eq!(error.code(), "truncated");
        assert!(error.to_string().contains("Model → API của bạn"), "{error}");
    }

    #[tokio::test]
    async fn api_error_charges_the_estimate_without_exposing_the_response() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let reply = json!({"error": {"message": "provider-only text"}, "usage": {"total_tokens": 1}});
        let mut server = FakeServer::start(Arc::clone(&budget), [(StatusCode::INTERNAL_SERVER_ERROR, reply)]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        let request = body();
        let reserved = estimated_tokens(&request);

        let result = timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, None).complete(request)).await.unwrap();
        let expected = ApiError::Server { status: 500 }.to_string();
        assert!(matches!(result, Err(TranslateError::Backend(message)) if message.get() == expected));
        let (_, when_sent) = server.calls.try_recv().unwrap();
        assert_eq!(when_sent, usage(0, reserved, false));
        assert_usage(&api, usage(reserved, 0, true));
    }

    #[tokio::test]
    async fn api_refusal_reaches_the_translator_as_a_refusal() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let reply = json!({"error": {"code": "content_policy_violation"}});
        let server = FakeServer::start(Arc::clone(&budget), [(StatusCode::BAD_REQUEST, reply)]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);

        let result = timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, None).complete(body())).await.unwrap();
        assert!(matches!(result, Err(TranslateError::Refused)));
    }

    fn unsupported_format() -> (StatusCode, Value) {
        (StatusCode::BAD_REQUEST, json!({"error": {"param": "response_format"}}))
    }

    #[tokio::test]
    async fn translator_returns_unsupported_format_after_one_request() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let mut server = FakeServer::start(Arc::clone(&budget), [unsupported_format()]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);

        let page = translator::sample_page();
        let error = timeout(TEST_TIMEOUT, translate_api(&api, &page, api.config.format)).await.unwrap().unwrap_err();
        assert!(matches!(error, TranslateError::FormatUnsupported));
        assert_eq!(error.to_string(), ApiError::FormatUnsupported.to_string());
        let (request, when_sent) = server.calls.try_recv().unwrap();
        let reserved = estimated_tokens(&request);
        assert_eq!(when_sent, usage(0, reserved, false));
        assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_usage(&api, usage(0, 0, false));
    }

    #[tokio::test]
    async fn probe_falls_back_from_schema_to_json_object() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let content = json!({"translations": [
            {"id": "sample_1", "translated": "Xin chào. Hôm nay trời đẹp quá nhỉ?"},
            {"id": "sample_2", "translated": "Cảm ơn bạn. Hẹn gặp lại vào ngày mai!"}
        ]}).to_string();
        let reply = json!({"choices": [{"message": {"content": content}}], "usage": {"total_tokens": 23}});
        let mut server = FakeServer::start(Arc::clone(&budget), [unsupported_format(), (StatusCode::OK, reply)]).await;
        let mut api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        api.config.format = JsonFormat::JsonSchema;

        let format = timeout(TEST_TIMEOUT, probe(&api, &CancellationToken::new())).await.unwrap().unwrap();
        assert_eq!(format, JsonFormat::JsonObject);
        let (schema, first) = server.calls.try_recv().unwrap();
        let (object, second) = server.calls.try_recv().unwrap();
        assert_eq!(schema["response_format"]["type"], "json_schema");
        assert_eq!(object["response_format"], json!({"type": "json_object"}));
        assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        let reserved = estimated_tokens(&schema);
        assert_eq!(first, usage(0, reserved, false));
        assert_eq!(second, usage(0, estimated_tokens(&object), false));
        assert_usage(&api, usage(23, 0, false));
    }

    #[tokio::test]
    async fn probe_reports_when_all_three_formats_are_rejected() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let mut server = FakeServer::start(Arc::clone(&budget), (0..3).map(|_| unsupported_format())).await;
        let mut api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        api.config.format = JsonFormat::JsonSchema;

        let error = timeout(TEST_TIMEOUT, probe(&api, &CancellationToken::new())).await.unwrap().unwrap_err();
        assert!(matches!(error, ProbeError::NoFormat));
        let (schema, _) = server.calls.try_recv().unwrap();
        let (object, _) = server.calls.try_recv().unwrap();
        let (text, _) = server.calls.try_recv().unwrap();
        assert_eq!(schema["response_format"]["type"], "json_schema");
        assert_eq!(object["response_format"]["type"], "json_object");
        assert!(text.get("response_format").is_none());
        assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn probe_stops_after_unauthorized() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let reply = (StatusCode::UNAUTHORIZED, json!({"error": {"message": "json_schema"}}));
        let mut server = FakeServer::start(Arc::clone(&budget), [reply]).await;
        let mut api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        api.config.format = JsonFormat::JsonSchema;

        let error = timeout(TEST_TIMEOUT, probe(&api, &CancellationToken::new())).await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), ApiError::Unauthorized { status: 401 }.to_string());
        assert!(server.calls.try_recv().is_ok());
        assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn probe_checks_the_cap_before_connecting() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let api = active(runtime.path(), budget, format!("http://{address}{ENDPOINT}"), Some(1));

        let error = timeout(TEST_TIMEOUT, probe(&api, &CancellationToken::new())).await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), BudgetError::Cap { cap: 1 }.to_string());
        assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
        assert_usage(&api, usage(0, 0, false));
    }

    #[tokio::test]
    async fn probe_cancelled_before_start_does_not_reserve_or_connect() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let api = active(runtime.path(), budget, format!("http://{address}{ENDPOINT}"), None);
        let cancel = CancellationToken::new();
        cancel.cancel();

        assert!(matches!(timeout(TEST_TIMEOUT, probe(&api, &cancel)).await.unwrap(), Err(ProbeError::Cancelled)));
        assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
        assert_usage(&api, usage(0, 0, false));
    }

    #[tokio::test]
    async fn translator_repair_reserves_and_settles_a_second_request() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let completion = |translations: Value, tokens: u64| {
            let content = json!({"translations": translations}).to_string();
            (StatusCode::OK, json!({"choices": [{"message": {"content": content}}], "usage": {"total_tokens": tokens}}))
        };
        let mut server = FakeServer::start(Arc::clone(&budget), [
            completion(json!({"r1": "Please wait here until I come back."}), 11),
            completion(json!({"r2": "I will be back before dinner."}), 17),
        ]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        let page = translator::Page {
            source: SourceLanguage::Auto,
            target: Language::En,
            regions: vec![
                SourceText { id: "r1".into(), original: "Hãy đợi ở đây đến khi tôi quay lại.".into(), ocr_alternatives: None },
                SourceText { id: "r2".into(), original: "Tôi sẽ về trước bữa tối.".into(), ocr_alternatives: None },
            ],
        };

        let translated = timeout(TEST_TIMEOUT, translate_api(&api, &page, api.config.format)).await.unwrap().unwrap();
        assert_eq!(translated, ["Please wait here until I come back.", "I will be back before dinner."]);
        let (first, at_first) = server.calls.try_recv().unwrap();
        let (repair, at_repair) = server.calls.try_recv().unwrap();
        assert_eq!(at_first, usage(0, estimated_tokens(&first), false));
        assert_eq!(at_repair, usage(11, estimated_tokens(&repair), false));
        assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_usage(&api, usage(28, 0, false));
    }

    #[tokio::test]
    async fn https_without_a_saved_key_releases_the_hold_at_zero() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let budget = Budget::load(runtime.path(), Day::today());
        let api = active(runtime.path(), budget, format!("https://{address}{ENDPOINT}"), None);

        let result = timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, None).complete(body())).await.unwrap();
        let expected = say(&Text::NoKeySavedAddressEnterKey);
        assert!(matches!(result, Err(TranslateError::Backend(message)) if message.get() == expected));
        assert!(api.runtime.join(crate::api_budget::FILE).is_file());
        assert_usage(&api, usage(0, 0, false));
    }

    #[test]
    fn dropping_an_in_flight_request_charges_its_hold() {
        let runtime = tempfile::tempdir().unwrap();
        let executor = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let request = body();
        let tokens = estimated_tokens(&request);
        let api = executor.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let budget = Budget::load(runtime.path(), Day::today());
            let api = active(runtime.path(), budget, format!("http://{address}{ENDPOINT}"), None);
            {
                let mut backend = BudgetedBackend::new(&api, None);
                let mut completion = std::pin::pin!(backend.complete(request));
                tokio::select! {
                    result = &mut completion => panic!("completion before the server answered: {result:?}"),
                    accepted = timeout(TEST_TIMEOUT, listener.accept()) => {
                        let _connection = accepted.unwrap().unwrap();
                        assert_eq!(api.budget.usage(Day::today()), usage(0, tokens, false));
                    }
                }
            }
            api
        });
        // Runtime shutdown waits for cancellation's blocking ledger write.
        drop(executor);
        assert_usage(&api, usage(tokens, 0, true));
    }

    struct WorkerStub {
        port: u16,
        calls: mpsc::UnboundedReceiver<Value>,
        task: JoinHandle<()>,
    }

    impl WorkerStub {
        async fn start_python(
            secret: String,
            path: &'static str,
            replies: impl IntoIterator<Item = (StatusCode, Value)>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (record, calls) = mpsc::unbounded_channel();
            let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
            let health_secret = secret.clone();
            let post_secret = secret;
            let app = Router::new()
                .route(
                    "/health",
                    axum::routing::get(move |headers: HeaderMap| {
                        let health_secret = health_secret.clone();
                        async move {
                            let nonce = headers
                                .get(crate::workers::proof::NONCE_HEADER)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or_default();
                            let proof = crate::workers::proof::sign(&health_secret, nonce);
                            let mut out_headers = HeaderMap::new();
                            out_headers.insert(crate::workers::proof::PROOF_HEADER, proof.parse().unwrap());
                            (StatusCode::OK, out_headers, Json(json!({})))
                        }
                    }),
                )
                .route(
                    path,
                    post(move |headers: HeaderMap, Json(body): Json<Value>| {
                        let replies = Arc::clone(&replies);
                        let record = record.clone();
                        let post_secret = post_secret.clone();
                        async move {
                            assert_eq!(
                                headers.get(crate::workers::SECRET_HEADER).and_then(|v| v.to_str().ok()),
                                Some(post_secret.as_str())
                            );
                            record.send(body).unwrap();
                            let (status, value) = replies.lock().unwrap().pop_front().unwrap();
                            (status, Json(value))
                        }
                    }),
                );
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self { port, calls, task }
        }

        async fn start_translator(
            llama_key: String,
            replies: impl IntoIterator<Item = (StatusCode, Value)>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (record, calls) = mpsc::unbounded_channel();
            let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
            let expected_auth = format!("Bearer {llama_key}");
            let app = Router::new().route(
                ENDPOINT,
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let replies = Arc::clone(&replies);
                    let record = record.clone();
                    let expected_auth = expected_auth.clone();
                    async move {
                        assert_eq!(
                            headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()),
                            Some(expected_auth.as_str())
                        );
                        record.send(body).unwrap();
                        let (status, value) = replies.lock().unwrap().pop_front().unwrap();
                        (status, Json(value))
                    }
                }),
            );
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self { port, calls, task }
        }
    }

    impl Drop for WorkerStub {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn local_active(restoration: bool) -> Active {
        Active {
            settings: Settings {
                schema_version: crate::settings::SCHEMA_VERSION,
                translator: None,
                detector: crate::settings::Stage {
                    model: crate::settings::Detector::PpOcrV6Small,
                    device: Device::Cpu,
                },
                ocr: crate::settings::Stage {
                    model: crate::settings::Ocr::MangaOcr,
                    device: Device::Cpu,
                },
                restoration,
                restorer_device: Device::Auto,
            },
            running: Running { detector: Actual::Cpu, ocr: Actual::Cpu, restorer: restoration.then_some(Actual::Cpu), translator: Some(Actual::Cpu) },
            bundle: "test-bundle".to_owned(),
            lost_gpu: Arc::default(),
            translator: ActiveTranslator::Local {
                translator: Translator {
                    gguf: crate::gguf::Gguf {
                        path: PathBuf::from(r"C:\test\model.gguf"),
                        sha256: "0".repeat(64),
                        stamp: crate::gguf::Stamp { bytes: 64, modified_ns: None, created_ns: None },
                        context_length: 4096,
                    },
                    options: crate::settings::TranslatorOptions::default(),
                },
                device: Actual::Cpu,
            },
        }
    }

    fn sample_page_request() -> PageRequest {
        let png_bytes = crate::api::tests::png(100, 100);
        PageRequest {
            image: crate::api::tests::data_url("png", &png_bytes),
            format: crate::api::Format::Png,
            width: 100,
            height: 100,
            image_sha256: "a".repeat(64),
            source: SourceLanguage::Known(Language::Ja),
            target: Language::Vi,
            bypass_cache: true,
            translator: TranslatorView::Local,
        }
    }

    fn detector_two_regions_reply() -> Value {
        let mask_url = crate::api::tests::data_url("png", &crate::api::tests::png(1, 1));
        json!({
            "regions": [
                {
                    "id": "r1",
                    "box": [0, 0, 400, 400],
                    "textLines": [{"id": "l1", "polygon": [[10, 10], [200, 10], [200, 200], [10, 200]]}]
                },
                {
                    "id": "r2",
                    "box": [500, 0, 400, 400],
                    "textLines": [{"id": "l2", "polygon": [[510, 10], [700, 10], [700, 200], [510, 200]]}]
                }
            ],
            "segmentation": {"pngBase64": mask_url}
        })
    }

    async fn run_pipeline_to_finish(
        restoration: bool,
        ocr_reply: (StatusCode, Value),
        translator_replies: Vec<(StatusCode, Value)>,
        restorer_replies: Vec<(StatusCode, Value)>,
    ) -> (crate::jobs::Snapshot<PageResult>, WorkerStub, WorkerStub, WorkerStub, WorkerStub) {
        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();
        let llama_key = client.llama_key().expose().to_owned();

        let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, detector_two_regions_reply())]).await;
        let ocr = WorkerStub::start_python(secret.clone(), "/recognize", [ocr_reply]).await;
        let restorer = WorkerStub::start_python(secret, "/restore", restorer_replies).await;
        let translator = WorkerStub::start_translator(llama_key, translator_replies).await;

        let pid = std::process::id();
        for port in [detector.port, ocr.port, restorer.port, translator.port] {
            client.register(port, pid);
        }

        let ports = Ports {
            detector: detector.port,
            ocr: ocr.port,
            restorer: restorer.port,
            translator: translator.port,
        };
        let pipeline = Arc::new(ImagePipeline::new(client, ports));
        pipeline.set_active(Some(local_active(restoration)));
        let jobs = Jobs::new(pipeline, None, crate::jobs::Generation::default(), CancellationToken::new());
        let owner = Owner { session: "test-session".to_owned(), client: "test-client".to_owned() };
        let initial = jobs.submit(owner.clone(), sample_page_request()).unwrap();

        let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
        loop {
            let snapshot = jobs.get(&owner, initial.id).unwrap();
            if matches!(
                snapshot.status,
                Status::Done | Status::Error | Status::Cancelled
            ) {
                return (snapshot, detector, ocr, restorer, translator);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pipeline job {} did not finish within {:?}; last status: {:?}",
                initial.id,
                TEST_TIMEOUT,
                snapshot.status
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn pipeline_skips_unreadable_ocr_region_across_translate_and_restore() {
        let ocr_reply = (
            StatusCode::OK,
            json!({
                "regions": [{"id": "r2", "original": "こんにちは"}],
                "skippedRegions": ["r1"],
                "ocr": {"fallbackReason": "GPU unavailable"}
            }),
        );
        let translation_content = json!({"translations": {"r2": "Xin chào"}}).to_string();
        let tx_reply = (StatusCode::OK, json!({"choices": [{"message": {"content": translation_content}}]}));
        let patch_url = crate::api::tests::data_url("png", &crate::api::tests::png(1, 1));
        let restore_reply = (
            StatusCode::OK,
            json!({"method": "lama", "patches": [{"box": [500, 0, 400, 400], "image": patch_url}]}),
        );

        // Case 1: restoration = true
        let (snapshot, _detector, _ocr, mut restorer, mut translator) =
            run_pipeline_to_finish(true, ocr_reply.clone(), vec![tx_reply.clone()], vec![restore_reply]).await;
        assert_eq!(snapshot.status, Status::Done, "error: {:?}", snapshot.error);
        let result = snapshot.result.as_ref().unwrap();
        assert_eq!(result.regions.len(), 1);
        assert_eq!(result.regions[0].detection.id, "r2");
        assert_eq!(result.regions[0].original, "こんにちは");
        assert_eq!(result.regions[0].translated, "Xin chào");

        let tx_body = translator.calls.try_recv().unwrap();
        let user_json: Value = serde_json::from_str(tx_body["messages"][1]["content"].as_str().unwrap()).unwrap();
        let sent_ids: Vec<&str> = user_json["regions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        assert_eq!(sent_ids, vec!["r2"]);
        let schema_props = &tx_body["response_format"]["schema"]["properties"]["translations"]["properties"];
        assert!(schema_props.get("r1").is_none());
        assert!(schema_props.get("r2").is_some());

        let restore_body = restorer.calls.try_recv().unwrap();
        let restore_regions = restore_body["regions"].as_array().unwrap();
        assert_eq!(restore_regions.len(), 1);
        assert_eq!(restore_regions[0]["id"], "r2");
        // The skipped region is named so that the restorer erases nothing of it.
        let keep = restore_body["keepRegions"].as_array().unwrap();
        assert_eq!(keep.len(), 1);
        assert_eq!(keep[0]["id"], "r1");
        assert!(keep[0]["textLines"].as_array().is_some_and(|lines| !lines.is_empty()));
        assert!(result.restoration.is_some());
        assert!(result.warnings.iter().any(|w| w.get() == "GPU unavailable"));
        assert!(result.warnings.iter().any(|w| w.get() != "GPU unavailable" && !w.get().trim().is_empty()));

        // Case 2: restoration = false
        let (snapshot_no_restore, _detector2, _ocr2, mut restorer2, mut translator2) =
            run_pipeline_to_finish(false, ocr_reply, vec![tx_reply], Vec::new()).await;
        assert_eq!(snapshot_no_restore.status, Status::Done, "error: {:?}", snapshot_no_restore.error);
        let result_no_restore = snapshot_no_restore.result.as_ref().unwrap();
        assert_eq!(result_no_restore.regions.len(), 1);
        assert_eq!(result_no_restore.regions[0].detection.id, "r2");
        assert!(restorer2.calls.try_recv().is_err());
        assert!(translator2.calls.try_recv().is_ok());
        assert!(result_no_restore.restoration.is_none());
        assert!(result_no_restore.warnings.iter().any(|w| w.get() == "GPU unavailable"));
        assert!(result_no_restore.warnings.contains(&no_restoration()));
        assert!(
            result_no_restore
                .warnings
                .iter()
                .any(|w| w.get() != "GPU unavailable" && w != &no_restoration() && !w.get().trim().is_empty())
        );
    }

    #[tokio::test]
    async fn pipeline_errors_without_calling_translator_or_restorer_when_all_regions_skipped() {
        let cases = [
            (
                "ocr 400 error",
                (StatusCode::BAD_REQUEST, json!({"error": "OCR không đọc được vùng nào."})),
            ),
            (
                "ocr 200 empty regions with all skipped",
                (StatusCode::OK, json!({"regions": [], "skippedRegions": ["r1", "r2"]})),
            ),
        ];

        for (label, ocr_reply) in cases {
            let (snapshot, _detector, _ocr, mut restorer, mut translator) =
                run_pipeline_to_finish(true, ocr_reply, Vec::new(), Vec::new()).await;
            assert_eq!(snapshot.status, Status::Error, "{label}");
            assert!(translator.calls.try_recv().is_err(), "{label}: translator must not be called");
            assert!(restorer.calls.try_recv().is_err(), "{label}: restorer must not be called");
        }
    }

    type GatedReply = (StatusCode, Value, Option<oneshot::Receiver<()>>);

    impl FakeServer {
        async fn start_gated(budget: Arc<Budget>, replies: impl IntoIterator<Item = GatedReply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (record, calls) = mpsc::unbounded_channel();
            let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
            let app = Router::new().route(
                ENDPOINT,
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let replies = Arc::clone(&replies);
                    let record = record.clone();
                    let budget = Arc::clone(&budget);
                    async move {
                        assert!(!headers.contains_key(AUTHORIZATION));
                        record.send((body, budget.usage(Day::today()))).unwrap();
                        let (status, value, gate) = replies.lock().unwrap().pop_front().unwrap();
                        if let Some(gate) = gate {
                            gate.await.unwrap();
                        }
                        (status, Json(value))
                    }
                }),
            );
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self { address, calls, task }
        }
    }

    impl WorkerStub {
        async fn start_translator_gated(
            llama_key: String,
            replies: impl IntoIterator<Item = GatedReply>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (record, calls) = mpsc::unbounded_channel();
            let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
            let expected_auth = format!("Bearer {llama_key}");
            let app = Router::new().route(
                ENDPOINT,
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let replies = Arc::clone(&replies);
                    let record = record.clone();
                    let expected_auth = expected_auth.clone();
                    async move {
                        assert_eq!(
                            headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()),
                            Some(expected_auth.as_str())
                        );
                        record.send(body).unwrap();
                        let (status, value, gate) = replies.lock().unwrap().pop_front().unwrap();
                        if let Some(gate) = gate {
                            gate.await.unwrap();
                        }
                        (status, Json(value))
                    }
                }),
            );
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self { port, calls, task }
        }
    }

    struct ObservedPipeline {
        inner: Arc<ImagePipeline>,
        done: Arc<Notify>,
    }

    impl Pipeline for ObservedPipeline {
        type Input = PageRequest;
        type Output = PageResult;
        type Config = Arc<Active>;

        fn config(&self) -> Option<Arc<Active>> {
            self.inner.config()
        }

        fn translator_view(&self, active: &Arc<Active>) -> TranslatorView {
            self.inner.translator_view(active)
        }

        fn cache_key(&self, active: &Arc<Active>, input: &PageRequest) -> Option<Key> {
            self.inner.cache_key(active, input)
        }

        fn usable(&self, input: &PageRequest, cached: &PageResult) -> bool {
            self.inner.usable(input, cached)
        }

        fn weight(&self, page: &PageResult) -> usize {
            self.inner.weight(page)
        }

        async fn run(&self, active: Arc<Active>, input: PageRequest, stages: &Stages) -> Result<PageResult, JobError> {
            let result = self.inner.run(active, input, stages).await;
            self.done.notify_one();
            result
        }
    }

    async fn wait_idle<P: Pipeline>(jobs: &Jobs<P>, done: &Notify) {
        timeout(TEST_TIMEOUT, done.notified()).await.unwrap();
        timeout(TEST_TIMEOUT, async {
            while jobs.busy() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    fn api_active_for_pipeline(api: ApiActive, restoration: bool) -> Active {
        Active {
            settings: Settings {
                schema_version: crate::settings::SCHEMA_VERSION,
                translator: None,
                detector: crate::settings::Stage {
                    model: crate::settings::Detector::PpOcrV6Small,
                    device: Device::Cpu,
                },
                ocr: crate::settings::Stage {
                    model: crate::settings::Ocr::MangaOcr,
                    device: Device::Cpu,
                },
                restoration,
                restorer_device: Device::Auto,
            },
            running: Running { detector: Actual::Cpu, ocr: Actual::Cpu, restorer: restoration.then_some(Actual::Cpu), translator: None },
            bundle: "test-bundle".to_owned(),
            translator: ActiveTranslator::Api(api),
            lost_gpu: Arc::default(),
        }
    }

    fn api_page_request() -> PageRequest {
        PageRequest {
            translator: TranslatorView::Api { host: "127.0.0.1".to_owned() },
            ..sample_page_request()
        }
    }

    fn ocr_two_regions_reply() -> (StatusCode, Value) {
        (
            StatusCode::OK,
            json!({
                "regions": [
                    {"id": "r1", "original": "こんにちは"},
                    {"id": "r2", "original": "ありがとう"}
                ],
                "skippedRegions": []
            }),
        )
    }

    fn restore_two_regions_reply() -> (StatusCode, Value) {
        let patch_url = crate::api::tests::data_url("png", &crate::api::tests::png(1, 1));
        (
            StatusCode::OK,
            json!({
                "method": "lama",
                "patches": [
                    {"box": [0, 0, 400, 400], "image": patch_url},
                    {"box": [500, 0, 400, 400], "image": patch_url}
                ]
            }),
        )
    }

    fn chat_reply(content: &Value, tokens: Option<u64>) -> Value {
        let content = content.to_string();
        match tokens {
            Some(total_tokens) => json!({
                "choices": [{"message": {"content": content}}],
                "usage": {"total_tokens": total_tokens}
            }),
            None => json!({
                "choices": [{"message": {"content": content}}]
            }),
        }
    }

    fn incomplete_reply(tokens: Option<u64>) -> Value {
        chat_reply(&json!({"translations": {"r1": "Xin chào"}}), tokens)
    }

    fn repair_r2_reply(tokens: Option<u64>) -> Value {
        chat_reply(&json!({"translations": {"r2": "Cảm ơn bạn"}}), tokens)
    }

    fn wrong_language_reply(tokens: Option<u64>) -> Value {
        chat_reply(&json!({"translations": {
                "r1": "Good morning everyone, the weather outside is really wonderful today and I would like to take a long walk along the river before we have lunch together.",
                "r2": "Thank you very much for your help this afternoon, it was a great pleasure to work with you, and I hope that we will see each other again tomorrow morning."
            }}),
            tokens,
        )
    }

    fn complete_vi_reply(tokens: Option<u64>) -> Value {
        chat_reply(&json!({"translations": {
                "r1": "Xin chào. Hôm nay trời đẹp quá nhỉ?",
                "r2": "Cảm ơn bạn. Hẹn gặp lại vào ngày mai!"
            }}),
            tokens,
        )
    }

    fn test_owner() -> Owner {
        Owner { session: "test-session".to_owned(), client: "test-client".to_owned() }
    }

    // Cancelling in flight stops LlamaBackend before pass 2 (repair / wrong-language) is sent.
    #[tokio::test]
    async fn local_cancel_in_flight_skips_repair_and_wrong_language_passes() {
        let cases = [
            ("repair", incomplete_reply(None)),
            ("wrong-language", wrong_language_reply(None)),
        ];

        for (label, first_reply) in cases {
            let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
            let secret = client.secret().expose().to_owned();
            let llama_key = client.llama_key().expose().to_owned();
            let (gate1_tx, gate1_rx) = oneshot::channel();

            let detector = WorkerStub::start_python(
                secret.clone(),
                "/detect",
                [(StatusCode::OK, detector_two_regions_reply()), (StatusCode::OK, detector_two_regions_reply())],
            )
            .await;
            let ocr = WorkerStub::start_python(
                secret.clone(),
                "/recognize",
                [ocr_two_regions_reply(), ocr_two_regions_reply()],
            )
            .await;
            let mut restorer = WorkerStub::start_python(secret, "/restore", [restore_two_regions_reply()]).await;
            let mut translator = WorkerStub::start_translator_gated(
                llama_key,
                [
                    (StatusCode::OK, first_reply, Some(gate1_rx)),
                    // The next reply goes to whoever asks next: the second job when the cancelled
                    // first job sends no follow-up pass, or that pass if it is (wrongly) sent,
                    // which the call-count check below catches.
                    (StatusCode::OK, complete_vi_reply(None), None),
                ],
            )
            .await;

            let pid = std::process::id();
            for port in [detector.port, ocr.port, restorer.port, translator.port] {
                client.register(port, pid);
            }

            let ports = Ports { detector: detector.port, ocr: ocr.port, restorer: restorer.port, translator: translator.port };
            let inner = Arc::new(ImagePipeline::new(client, ports));
            inner.set_active(Some(local_active(true)));
            let done = Arc::new(Notify::new());
            let jobs = Jobs::new(ObservedPipeline { inner, done: Arc::clone(&done) }, None, crate::jobs::Generation::default(), CancellationToken::new());
            let owner = test_owner();

            let first_job = jobs.submit(owner.clone(), sample_page_request()).unwrap();
            let _first = timeout(TEST_TIMEOUT, translator.calls.recv()).await.unwrap().unwrap();
            assert_eq!(jobs.busy(), 1, "{label}");
            assert_eq!(jobs.pending(), 1, "{label}");

            let cancelled = jobs.cancel(&owner, first_job.id).unwrap();
            assert_eq!(cancelled.status, Status::Cancelled, "{label}");
            assert_eq!(cancelled.label, crate::jobs::cancelled(), "{label}");
            assert!(cancelled.error.is_none(), "{label}");
            assert!(cancelled.code.is_none(), "{label}");
            assert!(cancelled.result.is_none(), "{label}");
            assert_eq!(jobs.pending(), 0, "{label}");
            assert_eq!(jobs.busy(), 1, "{label}");
            assert!(!jobs.close_if_idle(), "{label}");
            assert!(timeout(Duration::from_millis(200), wait_idle(&jobs, &done)).await.is_err(), "{label}");
            assert_eq!(jobs.busy(), 1, "{label}");

            gate1_tx.send(()).unwrap();
            wait_idle(&jobs, &done).await;

            assert!(matches!(translator.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)), "{label}");
            assert!(matches!(restorer.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)), "{label}");
            let after = jobs.get(&owner, first_job.id).unwrap();
            assert_eq!(after.status, Status::Cancelled, "{label}");
            assert_eq!(after.label, crate::jobs::cancelled(), "{label}");
            assert!(after.result.is_none(), "{label}");
            assert!(after.error.is_none(), "{label}");
            assert!(after.code.is_none(), "{label}");
            assert_eq!(after.timing.stages.last().map(|s| (s.id, s.status)), Some((StageId::Translate, Status::Cancelled)), "{label}");
            assert_eq!(jobs.translated(), 0, "{label}");
            assert_eq!(jobs.busy(), 0, "{label}");
            assert!(jobs.close_if_idle(), "{label}");

            jobs.set_accepting(true);
            let second_job = jobs.submit(owner.clone(), sample_page_request()).unwrap();
            wait_idle(&jobs, &done).await;
            assert_eq!(jobs.get(&owner, second_job.id).unwrap().status, Status::Done, "{label}");
            assert_eq!(jobs.translated(), 1, "{label}");
            assert_eq!(jobs.busy(), 0, "{label}");
        }
    }

    // LlamaBackend::complete checks `stop` before connecting, returning Stopped.
    #[tokio::test]
    async fn local_cancel_before_first_request_sends_nothing() {
        let client = WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        client.register(port, std::process::id());

        let page = translator::sample_page();
        let chat = translator::Settings {
            model: MODEL_ALIAS.to_owned(),
            max_tokens: 128,
            temperature: Some(0.1),
            format: translator::Format::Llama,
        };

        let stop_a = CancellationToken::new();
        stop_a.cancel();
        let mut backend_a = LlamaBackend { client: &client, port, stop: &stop_a };
        let err_a = timeout(TEST_TIMEOUT, translator::translate(&page, &chat, &mut backend_a)).await.unwrap().unwrap_err();
        assert!(matches!(err_a, TranslateError::Stopped));
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);

        let stop_b = CancellationToken::new();
        let mut backend_b = LlamaBackend { client: &client, port, stop: &stop_b };
        let fut = backend_b.complete(body());
        stop_b.cancel();
        let err_b = timeout(TEST_TIMEOUT, fut).await.unwrap().unwrap_err();
        assert!(matches!(err_b, TranslateError::Stopped));
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    // Cancelling during API reservation settles the hold before dropping translate_api.
    #[tokio::test]
    async fn api_cancel_while_reservation_is_pending_settles_zero_and_sends_nothing() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        budget.pause_next_reserve(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });

        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();
        let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, detector_two_regions_reply())]).await;
        let ocr = WorkerStub::start_python(secret.clone(), "/recognize", [ocr_two_regions_reply()]).await;
        let mut restorer = WorkerStub::start_python(secret, "/restore", Vec::new()).await;
        let mut server = FakeServer::start(Arc::clone(&budget), [(StatusCode::OK, complete_vi_reply(Some(25)))]).await;

        let pid = std::process::id();
        for port in [detector.port, ocr.port, restorer.port] {
            client.register(port, pid);
        }

        let api = active(runtime.path(), Arc::clone(&budget), format!("http://{}{ENDPOINT}", server.address), None);
        let ports = Ports { detector: detector.port, ocr: ocr.port, restorer: restorer.port, translator: 0 };
        let inner = Arc::new(ImagePipeline::new(client, ports));
        inner.set_active(Some(api_active_for_pipeline(api.clone(), true)));
        let done = Arc::new(Notify::new());
        let jobs = Jobs::new(ObservedPipeline { inner, done: Arc::clone(&done) }, None, crate::jobs::Generation::default(), CancellationToken::new());
        let owner = test_owner();

        let job = jobs.submit(owner.clone(), api_page_request()).unwrap();
        timeout(TEST_TIMEOUT, entered_rx).await.unwrap().unwrap();
        let mid = api.budget.usage(Day::today());
        assert_eq!(mid.used, 0);
        assert!(mid.held > 0);
        assert!(!mid.estimated);
        assert_eq!(jobs.busy(), 1);
        assert_eq!(jobs.pending(), 1);

        let snap = jobs.cancel(&owner, job.id).unwrap();
        assert_eq!(snap.status, Status::Cancelled);
        assert_eq!(snap.label, crate::jobs::cancelled());
        assert!(snap.error.is_none());
        assert!(snap.code.is_none());
        assert_eq!(jobs.pending(), 0);
        assert_eq!(jobs.busy(), 1);
        assert!(!jobs.close_if_idle());

        release_tx.send(()).unwrap();
        wait_idle(&jobs, &done).await;

        assert_usage(&api, usage(0, 0, false));
        assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert!(matches!(restorer.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        let after = jobs.get(&owner, job.id).unwrap();
        assert_eq!(after.status, Status::Cancelled);
        assert!(after.result.is_none());
        assert!(after.error.is_none());
        assert!(after.code.is_none());
        assert_eq!(jobs.translated(), 0);
        assert_eq!(jobs.busy(), 0);
        assert!(jobs.close_if_idle());

        let https_runtime = tempfile::tempdir().unwrap();
        let https_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let https_addr = https_listener.local_addr().unwrap();
        drop(https_listener);
        let https_budget = Budget::load(https_runtime.path(), Day::today());
        let (https_entered_tx, https_entered_rx) = oneshot::channel();
        let (https_release_tx, https_release_rx) = std::sync::mpsc::channel();
        https_budget.pause_next_reserve(move || {
            https_entered_tx.send(()).unwrap();
            https_release_rx.recv().unwrap();
        });
        let https_api = active(https_runtime.path(), https_budget, format!("https://{https_addr}{ENDPOINT}"), None);
        let stop = CancellationToken::new();
        let mut https_backend = BudgetedBackend::new(&https_api, Some(&stop));
        let (https_result, ()) = timeout(TEST_TIMEOUT, async {
            tokio::join!(
                https_backend.complete(body()),
                async {
                    https_entered_rx.await.unwrap();
                    stop.cancel();
                    https_release_tx.send(()).unwrap();
                }
            )
        })
        .await
        .unwrap();
        assert!(matches!(https_result, Err(TranslateError::Stopped)));
        assert_usage(&https_api, usage(0, 0, false));
    }

    // BudgetedBackend::complete checks `stop` after api.endpoint().await.
    #[tokio::test]
    async fn api_cancel_after_endpoint_before_send_settles_zero_and_sends_nothing() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let api = active(runtime.path(), budget, format!("http://{address}{ENDPOINT}"), None);
        let stop = CancellationToken::new();
        let mut backend = BudgetedBackend::new(&api, Some(&stop));
        backend.after_endpoint = Some(Box::new({
            let stop = stop.clone();
            move || stop.cancel()
        }));

        let err = timeout(TEST_TIMEOUT, backend.complete(body())).await.unwrap().unwrap_err();
        assert!(matches!(err, TranslateError::Stopped));
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        assert_usage(&api, usage(0, 0, false));
    }

    // Cancelling an in-flight API job aborts the HTTP request immediately, settles the full estimate, and frees the job.
    #[tokio::test]
    async fn api_cancel_in_flight_aborts_request_charges_estimate_and_frees_job() {
        let cases = [
            ("repair-with-usage", incomplete_reply(Some(37)), Some(repair_r2_reply(Some(19)))),
            ("wrong-lang-no-usage", wrong_language_reply(None), Some(complete_vi_reply(Some(19)))),
            ("complete-with-usage", complete_vi_reply(Some(29)), None),
        ];

        for (label, first_reply, second_reply) in cases {
            let runtime = tempfile::tempdir().unwrap();
            let budget = Budget::load(runtime.path(), Day::today());
            let (gate1_tx, gate1_rx) = oneshot::channel();
            let mut server_replies: Vec<GatedReply> = vec![(StatusCode::OK, first_reply, Some(gate1_rx))];
            if let Some(second) = second_reply {
                server_replies.push((StatusCode::OK, second, None));
            }
            let mut server = FakeServer::start_gated(Arc::clone(&budget), server_replies).await;

            let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
            let secret = client.secret().expose().to_owned();
            let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, detector_two_regions_reply())]).await;
            let ocr = WorkerStub::start_python(secret.clone(), "/recognize", [ocr_two_regions_reply()]).await;
            let mut restorer = WorkerStub::start_python(secret, "/restore", Vec::new()).await;

            let pid = std::process::id();
            for port in [detector.port, ocr.port, restorer.port] {
                client.register(port, pid);
            }

            let api = active(runtime.path(), Arc::clone(&budget), format!("http://{}{ENDPOINT}", server.address), None);
            let ports = Ports { detector: detector.port, ocr: ocr.port, restorer: restorer.port, translator: 0 };
            let inner = Arc::new(ImagePipeline::new(client, ports));
            inner.set_active(Some(api_active_for_pipeline(api.clone(), true)));
            let done = Arc::new(Notify::new());
            let jobs = Jobs::new(ObservedPipeline { inner, done: Arc::clone(&done) }, None, crate::jobs::Generation::default(), CancellationToken::new());
            let owner = test_owner();

            let job = jobs.submit(owner.clone(), api_page_request()).unwrap();
            let (first_body, when_sent) = timeout(TEST_TIMEOUT, server.calls.recv()).await.unwrap().unwrap();
            let reserved = estimated_tokens(&first_body);
            assert_eq!(when_sent, usage(0, reserved, false), "{label}");
            assert_eq!(jobs.busy(), 1, "{label}");
            assert_eq!(jobs.pending(), 1, "{label}");

            let snap = jobs.cancel(&owner, job.id).unwrap();
            assert_eq!(snap.status, Status::Cancelled, "{label}");
            assert_eq!(snap.label, crate::jobs::cancelled(), "{label}");
            assert!(snap.error.is_none(), "{label}");
            assert!(snap.code.is_none(), "{label}");
            assert!(snap.result.is_none(), "{label}");
            assert_eq!(jobs.pending(), 0, "{label}");

            wait_idle(&jobs, &done).await;

            let after = jobs.get(&owner, job.id).unwrap();
            assert_eq!(after.status, Status::Cancelled, "{label}");
            assert_eq!(after.label, crate::jobs::cancelled(), "{label}");
            assert!(after.result.is_none(), "{label}");
            assert!(after.error.is_none(), "{label}");
            assert!(after.code.is_none(), "{label}");
            assert_eq!(jobs.busy(), 0, "{label}");
            assert!(jobs.close_if_idle(), "{label}");
            assert_usage(&api, usage(reserved, 0, true));
            assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)), "{label}");
            assert!(matches!(restorer.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)), "{label}");
            assert_eq!(jobs.translated(), 0, "{label}");

            // The aborted request's handler may already be gone, so the send may fail.
            let _released: Result<(), ()> = gate1_tx.send(());
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_usage(&api, usage(reserved, 0, true));
            assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)), "{label}");
        }
    }

    #[tokio::test]
    async fn api_check_policy_finish_settles_real_usage_on_cancel_in_flight() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let (gate_tx, gate_rx) = oneshot::channel();
        let reply = json!({"usage": {"total_tokens": 37}});
        let mut server = FakeServer::start_gated(Arc::clone(&budget), [(StatusCode::OK, reply.clone(), Some(gate_rx))]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        let stop = CancellationToken::new();
        let mut backend = BudgetedBackend::with_in_flight(&api, Some(&stop), InFlight::Finish);
        let request = body();
        let reserved = estimated_tokens(&request);

        let (result, ()) = timeout(TEST_TIMEOUT, async {
            tokio::join!(
                backend.complete(request),
                async {
                    let (_body, when_sent) = server.calls.recv().await.unwrap();
                    assert_eq!(when_sent, usage(0, reserved, false));
                    stop.cancel();
                    gate_tx.send(()).unwrap();
                }
            )
        })
        .await
        .unwrap();

        assert_eq!(result.unwrap(), reply);
        assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_usage(&api, usage(37, 0, false));
    }

    #[tokio::test]
    async fn api_abort_policy_cancel_in_flight_returns_stopped_without_waiting() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let (gate_tx, gate_rx) = oneshot::channel();
        let reply = json!({"usage": {"total_tokens": 37}});
        let mut server = FakeServer::start_gated(Arc::clone(&budget), [(StatusCode::OK, reply, Some(gate_rx))]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        let stop = CancellationToken::new();
        let mut backend = BudgetedBackend::with_in_flight(&api, Some(&stop), InFlight::Abort);
        let request = body();
        let reserved = estimated_tokens(&request);

        let (result, ()) = timeout(TEST_TIMEOUT, async {
            tokio::join!(
                timeout(TEST_TIMEOUT, backend.complete(request)),
                async {
                    let (_body, when_sent) = server.calls.recv().await.unwrap();
                    assert_eq!(when_sent, usage(0, reserved, false));
                    stop.cancel();
                }
            )
        })
        .await
        .unwrap();

        assert!(matches!(result.unwrap(), Err(TranslateError::Stopped)));
        assert_settled_on_disk(&api, reserved);
        assert_usage(&api, usage(reserved, 0, true));

        // The aborted request's handler may already be gone, so the send may fail.
        let _released: Result<(), ()> = gate_tx.send(());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_usage(&api, usage(reserved, 0, true));
    }

    #[tokio::test]
    async fn api_abort_settles_ledger_before_returning() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let (entered_tx, mut entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        budget.pause_next_finish(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        let (gate_tx, gate_rx) = oneshot::channel();
        let reply = json!({"usage": {"total_tokens": 37}});
        let mut server = FakeServer::start_gated(Arc::clone(&budget), [(StatusCode::OK, reply, Some(gate_rx))]).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        let stop = CancellationToken::new();
        let mut backend = BudgetedBackend::with_in_flight(&api, Some(&stop), InFlight::Abort);
        let request = body();
        let reserved = estimated_tokens(&request);

        let mut fut = std::pin::pin!(backend.complete(request));
        tokio::select! {
            result = &mut fut => panic!("complete returned before provider received call: {result:?}"),
            call = timeout(TEST_TIMEOUT, server.calls.recv()) => {
                let (_body, when_sent) = call.unwrap().unwrap();
                assert_eq!(when_sent, usage(0, reserved, false));
            }
        }

        stop.cancel();
        tokio::select! {
            result = &mut fut => panic!("complete returned before ledger settlement was released: {result:?}"),
            entered = timeout(TEST_TIMEOUT, &mut entered_rx) => {
                entered.unwrap().unwrap();
            }
        }

        assert!(timeout(Duration::from_millis(100), &mut fut).await.is_err());

        release_tx.send(()).unwrap();
        let result = timeout(TEST_TIMEOUT, fut).await.unwrap();
        assert!(matches!(result, Err(TranslateError::Stopped)));
        assert_settled_on_disk(&api, reserved);
        assert_usage(&api, usage(reserved, 0, true));

        // The aborted request's handler may already be gone, so the send may fail.
        let _released: Result<(), ()> = gate_tx.send(());
    }

    // Guards the pre-reserve stop check against returning BudgetError::Cap or creating api-usage.json.
    #[tokio::test]
    async fn api_cancel_before_first_request_does_not_reserve_or_check_cap() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let api = active(runtime.path(), budget, format!("http://{address}{ENDPOINT}"), Some(1));
        let stop = CancellationToken::new();
        stop.cancel();

        let err = timeout(TEST_TIMEOUT, BudgetedBackend::new(&api, Some(&stop)).complete(body())).await.unwrap().unwrap_err();
        assert!(matches!(err, TranslateError::Stopped));
        assert!(!api.runtime.join(crate::api_budget::FILE).exists());
        assert_usage(&api, usage(0, 0, false));
    }

    // Non-cancelled control: verifies repair, restoration, ledger, and error codes stay unchanged.
    #[tokio::test]
    #[expect(clippy::too_many_lines, reason = "one control test walks the local and API paths with the same shared fakes")]
    async fn non_cancelled_local_and_api_jobs_preserve_repair_and_error_codes() {
        // 1. Local happy path with repair
        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();
        let llama_key = client.llama_key().expose().to_owned();
        let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, detector_two_regions_reply())]).await;
        let ocr = WorkerStub::start_python(secret.clone(), "/recognize", [ocr_two_regions_reply()]).await;
        let mut restorer = WorkerStub::start_python(secret, "/restore", [restore_two_regions_reply()]).await;
        let mut translator = WorkerStub::start_translator(
            llama_key,
            [(StatusCode::OK, incomplete_reply(None)), (StatusCode::OK, repair_r2_reply(None))],
        )
        .await;
        let pid = std::process::id();
        for port in [detector.port, ocr.port, restorer.port, translator.port] {
            client.register(port, pid);
        }
        let ports = Ports { detector: detector.port, ocr: ocr.port, restorer: restorer.port, translator: translator.port };
        let inner = Arc::new(ImagePipeline::new(client, ports));
        inner.set_active(Some(local_active(true)));
        let done = Arc::new(Notify::new());
        let jobs = Jobs::new(ObservedPipeline { inner, done: Arc::clone(&done) }, None, crate::jobs::Generation::default(), CancellationToken::new());
        let owner = test_owner();
        let job = jobs.submit(owner.clone(), sample_page_request()).unwrap();
        wait_idle(&jobs, &done).await;
        let snapshot = jobs.get(&owner, job.id).unwrap();
        assert_eq!(snapshot.status, Status::Done, "error: {:?}", snapshot.error);
        assert!(snapshot.error.is_none());
        assert!(snapshot.code.is_none());
        let result = snapshot.result.as_ref().unwrap();
        assert_eq!(result.regions.len(), 2);
        assert_eq!(result.regions[0].detection.id, "r1");
        assert_eq!(result.regions[0].translated, "Xin chào");
        assert_eq!(result.regions[1].detection.id, "r2");
        assert_eq!(result.regions[1].translated, "Cảm ơn bạn");
        assert!(result.restoration.is_some());
        assert!(translator.calls.try_recv().is_ok());
        assert!(translator.calls.try_recv().is_ok());
        assert!(matches!(translator.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert!(restorer.calls.try_recv().is_ok());
        assert!(matches!(restorer.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_eq!(jobs.translated(), 1);
        assert_eq!(jobs.busy(), 0);

        // 2. API happy path with repair
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let mut server = FakeServer::start(
            Arc::clone(&budget),
            [(StatusCode::OK, incomplete_reply(Some(11))), (StatusCode::OK, repair_r2_reply(Some(17)))],
        )
        .await;
        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();
        let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, detector_two_regions_reply())]).await;
        let ocr = WorkerStub::start_python(secret.clone(), "/recognize", [ocr_two_regions_reply()]).await;
        let mut restorer = WorkerStub::start_python(secret, "/restore", [restore_two_regions_reply()]).await;
        for port in [detector.port, ocr.port, restorer.port] {
            client.register(port, pid);
        }
        let api = active(runtime.path(), Arc::clone(&budget), format!("http://{}{ENDPOINT}", server.address), None);
        let ports = Ports { detector: detector.port, ocr: ocr.port, restorer: restorer.port, translator: 0 };
        let inner = Arc::new(ImagePipeline::new(client, ports));
        inner.set_active(Some(api_active_for_pipeline(api.clone(), true)));
        let done = Arc::new(Notify::new());
        let jobs = Jobs::new(ObservedPipeline { inner, done: Arc::clone(&done) }, None, crate::jobs::Generation::default(), CancellationToken::new());
        let job = jobs.submit(owner.clone(), api_page_request()).unwrap();
        wait_idle(&jobs, &done).await;
        let snapshot = jobs.get(&owner, job.id).unwrap();
        assert_eq!(snapshot.status, Status::Done, "error: {:?}", snapshot.error);
        assert!(snapshot.error.is_none());
        assert!(snapshot.code.is_none());
        let result = snapshot.result.as_ref().unwrap();
        assert_eq!(result.regions.len(), 2);
        assert_eq!(result.regions[0].detection.id, "r1");
        assert_eq!(result.regions[0].translated, "Xin chào");
        assert_eq!(result.regions[1].detection.id, "r2");
        assert_eq!(result.regions[1].translated, "Cảm ơn bạn");
        assert!(result.restoration.is_some());
        assert!(server.calls.try_recv().is_ok());
        assert!(server.calls.try_recv().is_ok());
        assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert!(restorer.calls.try_recv().is_ok());
        assert!(matches!(restorer.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_usage(&api, usage(28, 0, false));
        assert_eq!(jobs.translated(), 1);
        assert_eq!(jobs.busy(), 0);

        // 3a. Local finish_reason: "length" -> code "truncated"
        let truncated_reply = (StatusCode::OK, json!({"choices": [{"finish_reason": "length", "message": {"content": ""}}]}));
        let (snapshot, _detector, _ocr, _restorer, _translator) =
            run_pipeline_to_finish(false, ocr_two_regions_reply(), vec![truncated_reply], Vec::new()).await;
        assert_eq!(snapshot.status, Status::Error);
        assert_eq!(snapshot.code, Some("truncated"));
        assert!(snapshot.error.as_ref().map(Msg::get).is_some_and(|e| e.contains("Model → Nâng cao")), "error: {:?}", snapshot.error);

        // 3b. API daily_cap: Some(1) -> code "token-cap"
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let mut server = FakeServer::start(Arc::clone(&budget), Vec::new()).await;
        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();
        let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, detector_two_regions_reply())]).await;
        let ocr = WorkerStub::start_python(secret, "/recognize", [ocr_two_regions_reply()]).await;
        for port in [detector.port, ocr.port] {
            client.register(port, pid);
        }
        let api = active(runtime.path(), Arc::clone(&budget), format!("http://{}{ENDPOINT}", server.address), Some(1));
        let ports = Ports { detector: detector.port, ocr: ocr.port, restorer: 0, translator: 0 };
        let inner = Arc::new(ImagePipeline::new(client, ports));
        inner.set_active(Some(api_active_for_pipeline(api.clone(), false)));
        let done = Arc::new(Notify::new());
        let jobs = Jobs::new(ObservedPipeline { inner, done: Arc::clone(&done) }, None, crate::jobs::Generation::default(), CancellationToken::new());
        let job = jobs.submit(owner.clone(), api_page_request()).unwrap();
        wait_idle(&jobs, &done).await;
        let snapshot = jobs.get(&owner, job.id).unwrap();
        assert_eq!(snapshot.status, Status::Error);
        assert_eq!(snapshot.code, Some("token-cap"));
        assert!(matches!(server.calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_usage(&api, usage(0, 0, false));
    }

    #[test]
    fn dropping_unsent_complete_future_before_send_settles_zero() {
        let runtime = tempfile::tempdir().unwrap();
        let executor = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let (reserve_entered_tx, reserve_entered_rx) = oneshot::channel();
        let (reserve_release_tx, reserve_release_rx) = std::sync::mpsc::channel();
        budget.pause_next_reserve(move || {
            reserve_entered_tx.send(()).unwrap();
            reserve_release_rx.recv().unwrap();
        });
        let (finish_entered_tx, finish_entered_rx) = oneshot::channel();
        budget.pause_next_finish(move || {
            let _sent: Result<(), ()> = finish_entered_tx.send(());
        });

        let api = executor.block_on(async {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let api = active(runtime.path(), budget, format!("http://{address}{ENDPOINT}"), None);
            {
                let mut backend = BudgetedBackend::new(&api, None);
                let mut completion = std::pin::pin!(backend.complete(body()));
                tokio::select! {
                    result = &mut completion => panic!("completion returned before reserve was released: {result:?}"),
                    entered = timeout(TEST_TIMEOUT, reserve_entered_rx) => {
                        entered.unwrap().unwrap();
                    }
                }
            }
            reserve_release_tx.send(()).unwrap();
            timeout(TEST_TIMEOUT, finish_entered_rx).await.unwrap().unwrap();
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            api
        });
        drop(executor);
        assert_usage(&api, usage(0, 0, false));
    }

    // Dropping an in-flight request still charges the reserved estimate.
    #[test]
    fn dropping_in_flight_complete_future_still_charges_estimate() {
        let runtime = tempfile::tempdir().unwrap();
        let executor = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let request = body();
        let tokens = estimated_tokens(&request);
        let api = executor.block_on(async {
            let budget = Budget::load(runtime.path(), Day::today());
            let (gate_tx, gate_rx) = oneshot::channel();
            let mut server = FakeServer::start_gated(
                Arc::clone(&budget),
                [(StatusCode::OK, json!({"usage": {"total_tokens": 23}}), Some(gate_rx))],
            )
            .await;
            let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
            {
                let mut backend = BudgetedBackend::new(&api, None);
                let mut completion = std::pin::pin!(backend.complete(request));
                tokio::select! {
                    result = &mut completion => panic!("completion returned before gated server answered: {result:?}"),
                    call = timeout(TEST_TIMEOUT, server.calls.recv()) => {
                        let (_body, when_sent) = call.unwrap().unwrap();
                        assert_eq!(when_sent, usage(0, tokens, false));
                    }
                }
            }
            let _released: Result<(), ()> = gate_tx.send(());
            api
        });
        drop(executor);
        assert_usage(&api, usage(tokens, 0, true));
    }

    #[tokio::test]
    async fn quit_cancel_while_endpoint_loads_drains_via_wait_idle_and_settles_zero() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        budget.pause_next_reserve(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        // Holds the settlement's ledger write, to prove the drain waits for it too.
        let (settling_tx, settling_rx) = oneshot::channel();
        let (settle_tx, settle_rx) = std::sync::mpsc::channel();
        budget.pause_next_finish(move || {
            settling_tx.send(()).unwrap();
            settle_rx.recv().unwrap();
        });

        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();
        let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, detector_two_regions_reply())]).await;
        let ocr = WorkerStub::start_python(secret.clone(), "/recognize", [ocr_two_regions_reply()]).await;
        let restorer = WorkerStub::start_python(secret, "/restore", Vec::new()).await;
        let server = FakeServer::start(Arc::clone(&budget), [(StatusCode::OK, complete_vi_reply(Some(25)))]).await;

        let pid = std::process::id();
        for port in [detector.port, ocr.port, restorer.port] {
            client.register(port, pid);
        }

        let api = active(runtime.path(), Arc::clone(&budget), format!("http://{}{ENDPOINT}", server.address), None);
        let ports = Ports { detector: detector.port, ocr: ocr.port, restorer: restorer.port, translator: 0 };
        let inner = Arc::new(ImagePipeline::new(client, ports));
        inner.set_active(Some(api_active_for_pipeline(api.clone(), true)));
        let jobs = Jobs::new(inner, None, crate::jobs::Generation::default(), CancellationToken::new());
        let owner = test_owner();

        let _job = jobs.submit(owner, api_page_request()).unwrap();
        timeout(TEST_TIMEOUT, entered_rx).await.unwrap().unwrap();
        let mid = api.budget.usage(Day::today());
        assert_eq!(mid.used, 0);
        assert!(mid.held > 0);
        assert!(!mid.estimated);

        jobs.set_accepting(false);
        jobs.cancel_all();
        // The drain must wait for the cancelled job: the reservation is still paused.
        let mut idle = std::pin::pin!(jobs.wait_idle());
        assert!(timeout(Duration::from_millis(100), &mut idle).await.is_err(), "wait_idle returned while the job was still running");
        release_tx.send(()).unwrap();
        timeout(TEST_TIMEOUT, settling_rx).await.unwrap().unwrap();
        assert!(timeout(Duration::from_millis(100), &mut idle).await.is_err(), "wait_idle returned before the ledger write finished");
        settle_tx.send(()).unwrap();
        timeout(TEST_TIMEOUT, idle).await.unwrap();

        assert_eq!(jobs.busy(), 0);
        let raw = std::fs::read(api.runtime.join(crate::api_budget::FILE)).unwrap();
        let ledger: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(ledger["used"], 0);
        assert_eq!(ledger["estimated"], false);
        assert_eq!(ledger["holds"].as_array().unwrap().len(), 0, "no pending hold on disk");
        assert_usage(&api, usage(0, 0, false));
    }

    // One page through the real queue with a disk cache, with the workers
    // answering with the given devices.

    struct DeviceRun {
        snapshot: crate::jobs::Snapshot<PageResult>,
        /// The job's cache key holds an entry after the first job.
        cached_entry: bool,
        /// The second, identical job came from the cache (when asked for).
        second_cached: Option<bool>,
        translator_calls: usize,
    }

    fn device_active(ocr: (Device, Actual), detector: (Device, Actual)) -> Active {
        let mut active = local_active(false);
        active.settings.ocr.device = ocr.0;
        active.running.ocr = ocr.1;
        active.settings.detector.device = detector.0;
        active.running.detector = detector.1;
        active
    }

    fn device_detector_reply(device: &str, regions: bool) -> Value {
        let mut reply = if regions { detector_two_regions_reply() } else { json!({"regions": []}) };
        reply["execution"] = json!({"device": device});
        reply
    }

    fn device_ocr_reply(device: &str, reason: Option<&str>) -> Value {
        json!({
            "regions": [{"id": "r1", "original": "こんにちは"}, {"id": "r2", "original": "さようなら"}],
            "skippedRegions": [],
            "execution": {"device": device},
            "ocr": {"execution": {"device": device}, "fallbackReason": reason}
        })
    }

    fn restorer_active(choice: Device, running: Actual) -> Active {
        let mut active = local_active(true);
        active.settings.restorer_device = choice;
        active.running.restorer = Some(running);
        active
    }

    fn device_restore_reply(device: Option<&str>) -> (StatusCode, Value) {
        let (status, mut reply) = restore_two_regions_reply();
        if let Some(device) = device {
            reply["execution"] = json!({"device": device});
        }
        (status, reply)
    }

    fn device_translation() -> (StatusCode, Value) {
        let content = json!({"translations": {"r1": "Xin chào bạn", "r2": "Tạm biệt bạn nhé"}}).to_string();
        (StatusCode::OK, json!({"choices": [{"message": {"content": content}}]}))
    }

    async fn wait_for_job(jobs: &Jobs<Arc<ImagePipeline>>, owner: &Owner, id: crate::jobs::JobId) -> crate::jobs::Snapshot<PageResult> {
        let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
        loop {
            let snapshot = jobs.get(owner, id).unwrap();
            if matches!(snapshot.status, Status::Done | Status::Error | Status::Cancelled) {
                return snapshot;
            }
            assert!(tokio::time::Instant::now() < deadline, "job did not finish: {:?}", snapshot.status);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn run_with_devices_restorer(
        active: Active,
        detector_reply: Value,
        ocr_reply: Value,
        restorer_replies: Vec<(StatusCode, Value)>,
        again: bool,
    ) -> DeviceRun {
        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();
        let llama_key = client.llama_key().expose().to_owned();
        let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, detector_reply)]).await;
        let ocr = WorkerStub::start_python(secret.clone(), "/recognize", [(StatusCode::OK, ocr_reply)]).await;
        let restorer = WorkerStub::start_python(secret, "/restore", restorer_replies).await;
        let mut translator = WorkerStub::start_translator(llama_key, [device_translation(), device_translation(), device_translation()]).await;
        let pid = std::process::id();
        for port in [detector.port, ocr.port, restorer.port, translator.port] {
            client.register(port, pid);
        }
        let ports = Ports { detector: detector.port, ocr: ocr.port, restorer: restorer.port, translator: translator.port };
        let pipeline = Arc::new(ImagePipeline::new(client, ports));
        pipeline.set_active(Some(active.clone()));
        let request = PageRequest { bypass_cache: false, ..sample_page_request() };
        let key = Pipeline::cache_key(&*pipeline, &Arc::new(active), &request);
        let folder = tempfile::tempdir().unwrap();
        let cache = Arc::new(crate::cache::DiskCache::new(folder.path().to_path_buf()));
        let jobs = Jobs::new(Arc::clone(&pipeline), Some(Arc::clone(&cache)), crate::jobs::Generation::default(), CancellationToken::new());
        let owner = Owner { session: "test-session".to_owned(), client: "test-client".to_owned() };
        let first = jobs.submit(owner.clone(), request.clone()).unwrap();
        let snapshot = wait_for_job(&jobs, &owner, first.id).await;
        let cached_entry = key.as_ref().is_some_and(|key| cache.get::<PageResult>(key).unwrap().is_some());
        let second_cached = if again {
            let second = jobs.submit(owner.clone(), request).unwrap();
            Some(wait_for_job(&jobs, &owner, second.id).await.cached)
        } else {
            None
        };
        let mut translator_calls = 0;
        while translator.calls.try_recv().is_ok() {
            translator_calls += 1;
        }
        DeviceRun { snapshot, cached_entry, second_cached, translator_calls }
    }

    async fn run_with_devices(active: Active, detector_reply: Value, ocr_reply: Value, again: bool) -> DeviceRun {
        run_with_devices_restorer(active, detector_reply, ocr_reply, Vec::new(), again).await
    }

    const FALLBACK_REASON: &str = "Vùng chữ dài vượt giới hạn GPU; đọc lại toàn bộ yêu cầu bằng CPU để giữ đủ chữ.";

    // A page whose OCR request was read on the CPU while the job's key says GPU is returned
    // with the worker's warning, and is not written under the GPU key.
    #[tokio::test]
    async fn a_page_read_on_the_cpu_under_a_gpu_key_is_not_cached() {
        let run = run_with_devices(device_active((Device::Auto, Actual::Gpu), (Device::Cpu, Actual::Cpu)), device_detector_reply("cpu", true), device_ocr_reply("cpu", Some(FALLBACK_REASON)), false).await;
        assert_eq!(run.snapshot.status, Status::Done, "{:?}", run.snapshot.error);
        let result = run.snapshot.result.as_ref().unwrap();
        assert!(result.warnings.iter().any(|warning| warning.get().contains("CPU")), "{:?}", result.warnings);
        assert!(!run.cached_entry, "a CPU reading must not be stored under the GPU key");
    }

    // The same page read on the device of the key is cached and the next job hits it.
    #[tokio::test]
    async fn a_page_read_on_the_device_of_its_key_is_cached() {
        let run = run_with_devices(device_active((Device::Auto, Actual::Gpu), (Device::Cpu, Actual::Cpu)), device_detector_reply("cpu", true), device_ocr_reply("dml", None), true).await;
        assert_eq!(run.snapshot.status, Status::Done, "{:?}", run.snapshot.error);
        assert!(run.cached_entry);
        assert_eq!(run.second_cached, Some(true));
    }

    // A mismatch that the worker gives no reason for still warns (the app's own text).
    #[tokio::test]
    async fn a_device_mismatch_without_a_reason_still_warns_and_is_not_cached() {
        let consistent = run_with_devices(device_active((Device::Auto, Actual::Gpu), (Device::Cpu, Actual::Cpu)), device_detector_reply("cpu", true), device_ocr_reply("cuda", None), false).await;
        let quiet = run_with_devices(device_active((Device::Auto, Actual::Gpu), (Device::Cpu, Actual::Cpu)), device_detector_reply("cpu", true), device_ocr_reply("cpu", None), false).await;
        assert_eq!(quiet.snapshot.status, Status::Done, "{:?}", quiet.snapshot.error);
        let (before, after) = (consistent.snapshot.result.as_ref().unwrap().warnings.len(), quiet.snapshot.result.as_ref().unwrap().warnings.len());
        assert!(after > before, "the mismatch adds a warning: {before} -> {after}");
        assert!(!quiet.cached_entry);
    }

    // OCR chosen GPU by hand whose request ran on the CPU fails the job before any
    // translation is sent.
    #[tokio::test]
    async fn a_gpu_chosen_by_hand_read_on_the_cpu_fails_before_translation() {
        let run = run_with_devices(device_active((Device::Gpu, Actual::Gpu), (Device::Cpu, Actual::Cpu)), device_detector_reply("cpu", true), device_ocr_reply("cpu", Some(FALLBACK_REASON)), false).await;
        assert_eq!(run.snapshot.status, Status::Error);
        assert_eq!(run.translator_calls, 0, "nothing is sent to the translator");
        assert!(!run.cached_entry);
    }

    // With /detect: a page with no text detected on the CPU under a GPU key is not cached;
    // on the device of the key it is.
    #[tokio::test]
    async fn a_page_without_text_follows_the_detector_device() {
        for (device, cached) in [("cpu", false), ("dml", true)] {
            let run = run_with_devices(device_active((Device::Cpu, Actual::Cpu), (Device::Auto, Actual::Gpu)), device_detector_reply(device, false), device_ocr_reply("cpu", None), false).await;
            assert_eq!(run.snapshot.status, Status::Done, "{device}: {:?}", run.snapshot.error);
            assert_eq!(run.cached_entry, cached, "{device}");
        }
    }

    // With the API: OCR chosen GPU by hand read on the CPU sends nothing to the API.
    #[tokio::test]
    async fn a_gpu_chosen_by_hand_read_on_the_cpu_sends_nothing_to_the_api() {
        let runtime = tempfile::tempdir().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        let mut server = FakeServer::start(Arc::clone(&budget), []).await;
        let api = active(runtime.path(), budget, format!("http://{}{ENDPOINT}", server.address), None);
        let mut active_api = api_active_for_pipeline(api, false);
        active_api.settings.ocr.device = Device::Gpu;
        active_api.running.ocr = Actual::Gpu;
        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();
        let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, device_detector_reply("cpu", true))]).await;
        let ocr = WorkerStub::start_python(secret.clone(), "/recognize", [(StatusCode::OK, device_ocr_reply("cpu", Some(FALLBACK_REASON)))]).await;
        let restorer = WorkerStub::start_python(secret, "/restore", []).await;
        let pid = std::process::id();
        for port in [detector.port, ocr.port, restorer.port] {
            client.register(port, pid);
        }
        let ports = Ports { detector: detector.port, ocr: ocr.port, restorer: restorer.port, translator: 1 };
        let pipeline = Arc::new(ImagePipeline::new(client, ports));
        pipeline.set_active(Some(active_api));
        let jobs = Jobs::new(Arc::clone(&pipeline), None, crate::jobs::Generation::default(), CancellationToken::new());
        let owner = Owner { session: "test-session".to_owned(), client: "test-client".to_owned() };
        let job = jobs.submit(owner.clone(), api_page_request()).unwrap();
        let snapshot = wait_for_job(&jobs, &owner, job.id).await;
        assert_eq!(snapshot.status, Status::Error);
        assert!(server.calls.try_recv().is_err(), "the API received a request");
    }

    // On a page with no text where the detector ran on the CPU under a GPU key, no_text()
    // stays the first warning, the device mismatch warning follows, and the page is not cached.
    #[tokio::test]
    async fn no_text_stays_first_warning_when_detector_falls_back_to_cpu() {
        let run = run_with_devices(
            device_active((Device::Cpu, Actual::Cpu), (Device::Auto, Actual::Gpu)),
            device_detector_reply("cpu", false),
            device_ocr_reply("cpu", None),
            false,
        )
        .await;
        assert_eq!(run.snapshot.status, Status::Done, "{:?}", run.snapshot.error);
        let result = run.snapshot.result.as_ref().unwrap();
        assert!(result.warnings.len() >= 2, "expected device warning after no_text(): {:?}", result.warnings);
        assert_eq!(result.warnings[0], no_text(), "{:?}", result.warnings);
        assert!(!run.cached_entry, "a CPU detection must not be stored under the GPU key");
    }

    // Background restoration on the device of its key is cached and the next job hits it.
    #[tokio::test]
    async fn restorer_on_key_device_is_cached_and_hits_cache() {
        let run = run_with_devices_restorer(
            restorer_active(Device::Auto, Actual::Gpu),
            device_detector_reply("cpu", true),
            device_ocr_reply("cpu", None),
            vec![device_restore_reply(Some("directml"))],
            true,
        )
        .await;
        assert_eq!(run.snapshot.status, Status::Done, "{:?}", run.snapshot.error);
        assert!(run.cached_entry);
        assert_eq!(run.second_cached, Some(true));
    }

    // Background restoration on the CPU under a GPU key keeps its patches, adds a warning,
    // and is not stored under the GPU key.
    #[tokio::test]
    async fn restorer_cpu_under_gpu_key_keeps_patches_warns_and_is_not_cached() {
        let gpu_run = run_with_devices_restorer(
            restorer_active(Device::Auto, Actual::Gpu),
            device_detector_reply("cpu", true),
            device_ocr_reply("cpu", None),
            vec![device_restore_reply(Some("directml"))],
            false,
        )
        .await;
        let cpu_run = run_with_devices_restorer(
            restorer_active(Device::Auto, Actual::Gpu),
            device_detector_reply("cpu", true),
            device_ocr_reply("cpu", None),
            vec![device_restore_reply(Some("cpu"))],
            false,
        )
        .await;
        assert_eq!(gpu_run.snapshot.status, Status::Done, "{:?}", gpu_run.snapshot.error);
        assert_eq!(cpu_run.snapshot.status, Status::Done, "{:?}", cpu_run.snapshot.error);
        let gpu_result = gpu_run.snapshot.result.as_ref().unwrap();
        let cpu_result = cpu_run.snapshot.result.as_ref().unwrap();
        assert_eq!(cpu_result.restoration.as_ref().map(|r| r.patches.len()), Some(2));
        assert_eq!(
            cpu_result.warnings.len(),
            gpu_result.warnings.len() + 1,
            "{:?} vs {:?}",
            cpu_result.warnings,
            gpu_result.warnings
        );
        assert!(!cpu_run.cached_entry, "a CPU restoration must not be stored under the GPU key");
    }

    // Background restoration chosen GPU by hand whose request ran on the CPU fails the job.
    #[tokio::test]
    async fn restorer_gpu_chosen_by_hand_running_on_cpu_fails_and_is_not_cached() {
        let run = run_with_devices_restorer(
            restorer_active(Device::Gpu, Actual::Gpu),
            device_detector_reply("cpu", true),
            device_ocr_reply("cpu", None),
            vec![device_restore_reply(Some("cpu"))],
            false,
        )
        .await;
        assert_eq!(run.snapshot.status, Status::Error);
        assert!(!run.cached_entry);
    }

    // A /restore reply without execution under Auto finishes with a warning and is not cached.
    #[tokio::test]
    async fn restorer_reply_without_execution_under_auto_warns_and_is_not_cached() {
        let run = run_with_devices_restorer(
            restorer_active(Device::Auto, Actual::Gpu),
            device_detector_reply("cpu", true),
            device_ocr_reply("cpu", None),
            vec![device_restore_reply(None)],
            false,
        )
        .await;
        assert_eq!(run.snapshot.status, Status::Done, "{:?}", run.snapshot.error);
        let result = run.snapshot.result.as_ref().unwrap();
        assert!(!result.warnings.is_empty(), "{:?}", result.warnings);
        assert!(!run.cached_entry);
    }

    // HTTP 500 from the restorer maps gpu-failed to Text::GpuFailed and formats other errors.
    #[tokio::test]
    async fn restorer_http_500_maps_gpu_failed_and_formats_other_errors() {
        let gpu_lost = run_with_devices_restorer(
            restorer_active(Device::Auto, Actual::Gpu),
            device_detector_reply("cpu", true),
            device_ocr_reply("cpu", None),
            vec![(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "gpu-failed"}))],
            false,
        )
        .await;
        assert_eq!(gpu_lost.snapshot.status, Status::Error);
        let gpu_err = gpu_lost.snapshot.error.as_ref().unwrap();
        let expected_gpu = Msg::capture(|| say(&Text::GpuFailed { name: arg(&WorkerId::Restorer.name()) }));
        assert_eq!(gpu_err, &expected_gpu);
        for lang in [crate::i18n::Lang::Vi, crate::i18n::Lang::En] {
            let shown = gpu_err.in_lang(lang);
            let stage = crate::i18n::render_in(lang, || WorkerId::Restorer.name());
            assert!(shown.contains(&stage), "{lang:?}: {shown}");
            assert!(shown.contains("GPU"), "{lang:?}: {shown}");
        }
        assert!(!gpu_lost.cached_entry);

        let other = run_with_devices_restorer(
            restorer_active(Device::Auto, Actual::Gpu),
            device_detector_reply("cpu", true),
            device_ocr_reply("cpu", None),
            vec![(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "out of memory"}))],
            false,
        )
        .await;
        assert_eq!(other.snapshot.status, Status::Error);
        let expected = Msg::capture(|| format!("{}: HTTP 500: out of memory", WorkerId::Restorer.name()));
        assert_eq!(other.snapshot.error.as_ref(), Some(&expected));
        assert!(!other.cached_entry);
    }

    /// Cancelling a job while the detector's `/health` check is pending
    /// prevents `/detect` from ever being sent with `POST` once `/health` answers.
    #[tokio::test]
    async fn cancelling_while_detector_health_is_pending_never_posts_detect() {
        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let detector_port = listener.local_addr().unwrap().port();
        let (detect_tx, mut detect_rx) = mpsc::unbounded_channel::<Value>();
        let health_entered = Arc::new(Notify::new());
        let (health_gate_tx, health_gate_rx) = oneshot::channel::<()>();
        let health_gate = Arc::new(Mutex::new(Some(health_gate_rx)));
        let health_entered_route = Arc::clone(&health_entered);
        let health_secret = secret.clone();
        let post_secret = secret.clone();
        let app = Router::new()
            .route(
                "/health",
                axum::routing::get(move |headers: HeaderMap| {
                    let health_secret = health_secret.clone();
                    let health_entered = Arc::clone(&health_entered_route);
                    let health_gate = Arc::clone(&health_gate);
                    async move {
                        health_entered.notify_one();
                        let gate = health_gate.lock().unwrap().take();
                        if let Some(gate) = gate {
                            gate.await.unwrap();
                        }
                        let nonce = headers
                            .get(crate::workers::proof::NONCE_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        let proof = crate::workers::proof::sign(&health_secret, nonce);
                        let mut out_headers = HeaderMap::new();
                        out_headers.insert(crate::workers::proof::PROOF_HEADER, proof.parse().unwrap());
                        (StatusCode::OK, out_headers, Json(json!({})))
                    }
                }),
            )
            .route(
                "/detect",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let detect_tx = detect_tx.clone();
                    let post_secret = post_secret.clone();
                    async move {
                        assert_eq!(
                            headers.get(crate::workers::SECRET_HEADER).and_then(|v| v.to_str().ok()),
                            Some(post_secret.as_str())
                        );
                        detect_tx.send(body).unwrap();
                        (StatusCode::OK, Json(detector_two_regions_reply()))
                    }
                }),
            );
        let detector_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let ocr = WorkerStub::start_python(secret.clone(), "/recognize", []).await;
        let restorer = WorkerStub::start_python(secret, "/restore", []).await;
        let pid = std::process::id();
        for port in [detector_port, ocr.port, restorer.port] {
            client.register(port, pid);
        }

        let ports = Ports { detector: detector_port, ocr: ocr.port, restorer: restorer.port, translator: 1 };
        let pipeline = Arc::new(ImagePipeline::new(client, ports));
        pipeline.set_active(Some(local_active(false)));
        let jobs = Jobs::new(pipeline, None, crate::jobs::Generation::default(), CancellationToken::new());
        let owner = test_owner();
        let job = jobs.submit(owner.clone(), sample_page_request()).unwrap();

        timeout(TEST_TIMEOUT, health_entered.notified()).await.unwrap();
        assert_eq!(jobs.cancel(&owner, job.id).unwrap().status, Status::Cancelled);
        health_gate_tx.send(()).unwrap();
        timeout(TEST_TIMEOUT, jobs.wait_idle()).await.unwrap();

        assert_eq!(jobs.get(&owner, job.id).unwrap().status, Status::Cancelled);
        assert!(detect_rx.try_recv().is_err(), "/detect must never be received after cancel during /health");
        detector_task.abort();
    }

    async fn run_pipeline_with_detect(
        detector_reply: Value,
        restorer_replies: Vec<(StatusCode, Value)>,
    ) -> (crate::jobs::Snapshot<PageResult>, WorkerStub) {
        let client = Arc::new(WorkerClient::new(crate::workers::Secret::new(), crate::workers::Secret::new()).unwrap());
        let secret = client.secret().expose().to_owned();
        let llama_key = client.llama_key().expose().to_owned();
        let translation_content = json!({"translations": {"r1": "Xin chào", "r2": "Cảm ơn"}}).to_string();
        let tx_reply = (StatusCode::OK, json!({"choices": [{"message": {"content": translation_content}}]}));

        let detector = WorkerStub::start_python(secret.clone(), "/detect", [(StatusCode::OK, detector_reply)]).await;
        let ocr = WorkerStub::start_python(secret.clone(), "/recognize", [ocr_two_regions_reply()]).await;
        let restorer = WorkerStub::start_python(secret, "/restore", restorer_replies).await;
        let translator = WorkerStub::start_translator(llama_key, [tx_reply]).await;

        let pid = std::process::id();
        for port in [detector.port, ocr.port, restorer.port, translator.port] {
            client.register(port, pid);
        }

        let ports = Ports {
            detector: detector.port,
            ocr: ocr.port,
            restorer: restorer.port,
            translator: translator.port,
        };
        let pipeline = Arc::new(ImagePipeline::new(client, ports));
        pipeline.set_active(Some(local_active(true)));
        let jobs = Jobs::new(pipeline, None, crate::jobs::Generation::default(), CancellationToken::new());
        let owner = test_owner();
        let initial = jobs.submit(owner.clone(), sample_page_request()).unwrap();

        let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
        loop {
            let snapshot = jobs.get(&owner, initial.id).unwrap();
            if matches!(snapshot.status, Status::Done | Status::Error | Status::Cancelled) {
                return (snapshot, restorer);
            }
            assert!(tokio::time::Instant::now() < deadline, "pipeline job {} did not finish", initial.id);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn detect_mask_too_large_finishes_without_restore_and_warns() {
        let mut reply = detector_two_regions_reply();
        reply["segmentation"] = json!({"available": true, "maskTooLarge": true});
        let (snapshot, mut restorer) = run_pipeline_with_detect(reply, Vec::new()).await;
        assert_eq!(snapshot.status, Status::Done, "error: {:?}", snapshot.error);
        assert!(restorer.calls.try_recv().is_err(), "/restore must not be called");
        let result = snapshot.result.as_ref().unwrap();
        assert!(result.restoration.is_none());
        assert!(result.warnings.contains(&mask_too_large()));
    }

    #[tokio::test]
    async fn detect_missing_mask_without_mask_too_large_fails() {
        let mut reply = detector_two_regions_reply();
        reply["segmentation"] = json!({"available": true});
        let (snapshot, mut restorer) = run_pipeline_with_detect(reply, Vec::new()).await;
        assert_eq!(snapshot.status, Status::Error);
        assert!(restorer.calls.try_recv().is_err(), "/restore must not be called");
        assert_eq!(
            snapshot.error.as_ref().map(Msg::get),
            Some(say(&Text::TextDetectionGaveNoTextMask).as_str())
        );
    }

    #[tokio::test]
    async fn detect_three_megabyte_reply_is_accepted_and_calls_restore() {
        let mut reply = detector_two_regions_reply();
        reply["padding"] = json!("x".repeat(3_000_000));
        let (snapshot, mut restorer) = run_pipeline_with_detect(reply, vec![restore_two_regions_reply()]).await;
        assert_eq!(snapshot.status, Status::Done, "error: {:?}", snapshot.error);
        assert!(restorer.calls.try_recv().is_ok(), "/restore must be called");
        let result = snapshot.result.as_ref().unwrap();
        assert!(result.restoration.is_some());
    }

    #[tokio::test]
    async fn detect_reply_over_limit_fails_without_calling_restore() {
        let mut reply = detector_two_regions_reply();
        reply["padding"] = json!("x".repeat(DETECT_LIMIT + 1));
        let (snapshot, mut restorer) = run_pipeline_with_detect(reply, Vec::new()).await;
        assert_eq!(snapshot.status, Status::Error);
        assert!(restorer.calls.try_recv().is_err(), "/restore must not be called");
        assert_eq!(
            snapshot.error.as_ref().map(Msg::get),
            Some(format!("{}: {}", WorkerId::Detector.name(), HttpError::TooLarge(DETECT_LIMIT)).as_str())
        );
    }
}
