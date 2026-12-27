//! The one Save for every model and runtime choice.
//!
//! [`prepare`] checks what can be checked without stopping anything (form values,
//! the GGUF header and hash). [`apply`] then stops the runtime, records the
//! previous bytes of every managed file in a journal, writes settings and
//! projections, starts the runtime, tests only the stages that changed, and
//! commits by removing the journal. A failure or cancel at any step restores
//! **every** managed file and starts the previous configuration again. A journal
//! left by a crash is rolled back by [`startup`] before anything else runs.

use crate::i18n::Msg;
use crate::text::{Text, arg, say};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::api_config::{self, ApiConfig, ApiConfigError, ApiDraft, ApiState, KeyIntent, Mode, Provider};
use crate::api_key::{self, ApiKey, ApiUrl, KeyError, KeyStatus};
use crate::fsx;
use crate::gguf::{self, GgufError};
use crate::paths::Layout;
use crate::projection::{self, ManagedFile, ProjectionError};
use crate::settings::{self, Change, Changes, Draft, Field, Issue, Settings, SettingsError, Translator};

/// The saved settings and API state that a Save starts and the app runs.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    /// Model choices and the optional local translator.
    pub settings: Settings,
    /// Saved API connection and consent, if present.
    pub api: Option<ApiState>,
}

impl Target {
    /// Whether the saved API choice has matching consent.
    #[must_use]
    pub fn api_mode(&self) -> bool {
        self.api.as_ref().is_some_and(ApiState::consented)
    }

    /// The local translator to start, if selected and configured.
    #[must_use]
    pub fn local(&self) -> Option<&Translator> {
        if self.api_mode() { None } else { self.settings.translator.as_ref() }
    }
}

/// Builds the window draft from the saved models and API connection.
#[must_use]
pub fn draft_of(settings: Option<&Settings>, api: Option<&ApiState>) -> Draft {
    let mut draft = settings.map_or_else(Draft::default, Settings::draft);
    if let Some(api) = api {
        let connection = &api.connection;
        draft.api = ApiDraft {
            provider: Provider::of(&connection.url),
            url: connection.url.clone(),
            model: connection.model.clone(),
            max_tokens: connection.max_tokens,
            daily_cap: connection.daily_cap,
            key: KeyIntent::Keep,
        };
        if api.consented() {
            draft.mode = Mode::Api;
        }
    }
    draft
}

/// What the runtime supervisor must provide to a Save. Messages are shown to
/// the user as they are.
pub trait Runtime {
    /// Stops every worker; with nothing running this is a no-op.
    fn stop(&mut self) -> impl Future<Output = Result<(), RuntimeError>> + Send;
    /// Starts the workers `target` needs and waits until each reports ready.
    fn start(&mut self, target: &Target, cancel: &CancellationToken) -> impl Future<Output = Result<(), RuntimeError>> + Send;
    /// A small real run of one changed stage on the started runtime.
    fn verify(&mut self, stage: Verify, target: &Target, cancel: &CancellationToken) -> impl Future<Output = Result<(), RuntimeError>> + Send;
    /// Checks that every worker this runtime started is still alive and any started
    /// local GGUF is still unchanged. A Save calls it before committing.
    fn check_alive(&mut self) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Ok(()))
    }
    /// True when the last `start` call failed because the target's local GGUF was stale or changed.
    fn was_stale_gguf(&self) -> bool {
        false
    }
}

/// A runtime step that failed, with its message in every language ([`Msg`]).
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{}", .0.get())]
pub struct RuntimeError(pub Msg);

/// Stages that get a test run when they change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verify {
    Detector,
    Ocr,
    Translator,
}

/// The steps shown in the Save list, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Stop,
    Write,
    Start,
    Verify(Verify),
    Commit,
}

impl Step {
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Stop => say(&Text::StopEngine),
            Self::Write => say(&Text::WriteConfiguration),
            Self::Start => say(&Text::LoadModels),
            Self::Verify(Verify::Detector) => say(&Text::TryTextDetection),
            Self::Verify(Verify::Ocr) => say(&Text::TryOcr),
            Self::Verify(Verify::Translator) => say(&Text::TryTranslation),
            Self::Commit => say(&Text::Finish),
        }
    }
}

/// A row of the Save list: a planned step, or the undo that follows a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Step(Step),
    /// Undo the written files, and start the previous configuration again when
    /// there was one (`true`).
    Restore(bool),
}

impl Row {
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Step(step) => step.label(),
            Self::Restore(true) => say(&Text::RestorePreviousConfigurationReload),
            Self::Restore(false) => say(&Text::UndoChanges),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepState {
    Active,
    Done,
    Failed(Msg),
}

/// A checked draft, ready for [`apply`].
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    previous: Option<Target>,
    next: Target,
    changes: Changes,
    key: KeyWrite,
    workers_ready: bool,
    skip_start: bool,
    previous_stale: bool,
}

#[derive(Clone, PartialEq, Eq)]
enum KeyWrite {
    Keep,
    Store(Vec<u8>),
    Remove,
}

impl fmt::Debug for KeyWrite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Keep => formatter.write_str("Keep"),
            Self::Store(sealed) => formatter.debug_struct("Store").field("sealed_bytes", &sealed.len()).finish(),
            Self::Remove => formatter.write_str("Remove"),
        }
    }
}

impl Plan {
    /// The configuration to write and start.
    #[must_use]
    pub fn next(&self) -> &Target {
        &self.next
    }

    #[must_use]
    pub fn changes(&self) -> Changes {
        self.changes
    }

    /// Whether this Save starts and verifies a local translator.
    #[must_use]
    pub fn verifies_local(&self) -> bool {
        !self.next.api_mode() && self.steps().contains(&Step::Start)
    }

    /// Whether this Save can skip stopping and restarting the workers: both
    /// configurations are in API mode, no image-worker setting changed, API
    /// mode runs no local translator worker, and the saved API configuration's
    /// image workers are already running.
    /// Whether this Save changes `settings.json` (and so the worker projections)
    /// or starts workers that read them. A key-only removal and a light API
    /// Save change only `api.json` / the key file, so they must not fail on an
    /// unreadable bundled lock file.
    fn writes_projections(&self) -> bool {
        if self.skip_start {
            return false;
        }
        self.previous.as_ref().is_none_or(|previous| previous.settings != self.next.settings) || self.steps().contains(&Step::Start)
    }

    fn light(&self) -> bool {
        const API_ONLY: [Change; 5] = [Change::ApiUrl, Change::ApiModel, Change::ApiKey, Change::ApiCap, Change::ApiMaxTokens];
        self.workers_ready
            && self.previous.as_ref().is_some_and(Target::api_mode)
            && self.next.api_mode()
            && !Change::ALL.into_iter().any(|change| self.changes.contains(change) && !API_ONLY.contains(&change))
    }

    /// The steps [`apply`] will run, for the Save list.
    #[must_use]
    pub fn steps(&self) -> Vec<Step> {
        // Removing an HTTPS key on its own must not depend on workers stopping
        // or starting: only disk files change inside the Save transaction, and
        // the engine reconciles workers afterwards with the job queue closed.
        if self.skip_start {
            return vec![Step::Write, Step::Commit];
        }
        // Turning the API off with no GGUF saved leaves nothing to start or test.
        if !self.next.api_mode() && self.next.local().is_none() {
            return vec![Step::Stop, Step::Write, Step::Commit];
        }
        if self.light() {
            let mut steps = vec![Step::Write];
            if self.changes.translator() {
                steps.push(Step::Verify(Verify::Translator));
            }
            steps.push(Step::Commit);
            return steps;
        }
        let mut steps = vec![Step::Stop, Step::Write, Step::Start];
        let changes = self.changes;
        for (changed, stage) in [(changes.detector(), Verify::Detector), (changes.ocr(), Verify::Ocr), (changes.translator(), Verify::Translator)] {
            if changed {
                steps.push(Step::Verify(stage));
            }
        }
        steps.push(Step::Commit);
        steps
    }
}

/// The outcome of checking a draft, before any changes on disk.
#[derive(Debug)]
#[expect(clippy::large_enum_variant, reason = "Only Ready owns a transaction snapshot, and preparation crosses one task boundary")]
pub enum Prepared {
    /// No saved choice changed.
    Nothing,
    /// The exact address still needs the user's approval.
    NeedsConsent(ConsentAsk),
    /// A checked transaction ready to apply.
    Ready(Plan),
}

/// The address to show in the app's consent dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentAsk {
    /// Canonical URL this Save needs consent for.
    pub url: String,
    /// Canonical host displayed in the dialog.
    pub host: String,
    /// Whether the address is on this machine.
    pub loopback: bool,
}

/// The saved state, edited choices and one-time inputs for preparing a Save.
pub struct Request<'a> {
    /// The current saved configuration, if any.
    pub saved: Option<&'a Target>,
    /// The edited choices.
    pub draft: &'a Draft,
    /// The typed key, present when replacing the saved key.
    pub key: Option<ApiKey>,
    /// Canonical URL approved for this Save.
    pub consent: Option<&'a str>,
    /// What the key file holds for the saved address (`api_key::status`):
    /// a file that could not be read is never taken as "no key".
    pub key_status: KeyStatus,
    /// Why API mode cannot connect right now (the HTTPS client did not start),
    /// if so, in every language (a field error of a failed Save is drawn again
    /// when the interface language changes). Removing a saved key still works:
    /// it needs no connection.
    pub api_unavailable: Option<&'a Msg>,
    /// Whether the image workers of the saved API configuration are running
    /// and no local translator worker runs; only then can a Save skip
    /// restarting them.
    pub workers_ready: bool,
    /// Whether the saved local GGUF was already known to be stale before this Save.
    pub previous_stale: bool,
}

/// A draft could not be prepared.
#[derive(Debug, Error)]
pub enum PrepareError {
    /// Form values to fix; shown under their fields.
    #[error("{}", .0.first().map_or("", |issue| issue.message.get()))]
    Draft(Vec<Issue>),
    /// The local model could not be checked.
    #[error(transparent)]
    Gguf(#[from] GgufError),
    /// The API connection could not be validated.
    #[error(transparent)]
    Api(#[from] ApiConfigError),
    /// The typed key could not be sealed.
    #[error(transparent)]
    Key(#[from] KeyError),
    /// API preparation was cancelled.
    #[error("{}", say(&Text::Cancelled))]
    Cancelled,
}

fn issue(field: Field, message: Msg) -> PrepareError {
    PrepareError::Draft(vec![Issue { field, message }])
}

fn key_required() -> PrepareError {
    issue(Field::ApiKey, Msg::text(&Text::EnterApiKeyAddress))
}

/// Normalizes and checks a draft before touching files or workers.
/// Run this off the UI thread: Local can hash a multi-GB GGUF and API can seal a key.
///
/// # Errors
/// The choices, model or key could not be validated or prepared.
pub fn prepare(request: Request<'_>, cancel: &CancellationToken) -> Result<Prepared, PrepareError> {
    let saved_settings = request.saved.map(|saved| &saved.settings);
    let saved_api = request.saved.and_then(|saved| saved.api.as_ref());
    let saved_draft = draft_of(saved_settings, saved_api);
    let mut draft = request.draft.clone();
    // Edits left in the hidden tab are never dropped in silence: Save is
    // refused until they are saved from their tab or discarded.
    // A key removal must be saved on its own, so it is refused the same way.
    // Only against a saved configuration: before the first Save there is no
    // saved value to lose, and the first-run guide offers "pick a GGUF" next to
    // "use your API" with no Discard, so a hidden pick must not trap it.
    if request.saved.is_some()
        && let Some(message) = dormant_edits(&saved_draft, &draft)
    {
        let removing_key = draft.api.key == KeyIntent::Forget;
        return Err(issue(Field::Mode, if removing_key { forget_alone_message() } else { message }));
    }
    match draft.mode {
        Mode::Local => {
            if draft.api.key == KeyIntent::Replace {
                return Err(issue(Field::ApiKey, Msg::text(&Text::SwitchApiModeReplaceApiKey)));
            }
            draft.api = ApiDraft { key: draft.api.key, ..saved_draft.api.clone() };
        }
        Mode::Api => {
            draft.gguf.clone_from(&saved_draft.gguf);
            draft.translator = saved_draft.translator;
        }
    }
    // Forgetting a key that is not there changes nothing (no restart, no test request).
    // A key file that could not be read is not "not there": say so, keep the intent.
    if draft.api.key == KeyIntent::Forget {
        match &request.key_status {
            KeyStatus::Absent => draft.api.key = KeyIntent::Keep,
            KeyStatus::Unreadable(reason) => return Err(issue(Field::ApiKey, reason.clone())),
            KeyStatus::Present | KeyStatus::Unusable => {}
        }
    }
    if draft.api.key != KeyIntent::Replace && request.key.is_some() {
        return Err(issue(Field::ApiKey, Msg::text(&Text::ChooseReplaceKeyEnterNewApi)));
    }
    let changes = Changes::between(request.saved.map(|_| &saved_draft), &draft);
    match draft.mode {
        Mode::Local => prepare_local(&request, &draft, changes, cancel),
        Mode::Api => prepare_api(request, &draft, changes, cancel),
    }
}

fn prepare_local(request: &Request<'_>, draft: &Draft, mut changes: Changes, cancel: &CancellationToken) -> Result<Prepared, PrepareError> {
    // Removing a saved HTTPS key (whether Local or API was saved) must run on
    // its own without starting workers so a missing/failing GGUF or rollback of
    // other edits can never bring the key back on disk.
    if draft.api.key == KeyIntent::Forget
        && request.key_status.on_disk()
        && let Some(saved) = request.saved
        && let Some(api) = saved.api.clone()
        && matches!(ApiUrl::parse(&api.connection.url), Ok(ApiUrl::Https(_)))
    {
        let allowed = if saved.api_mode() {
            Changes::default().with(Change::ApiKey).with(Change::Mode)
        } else {
            Changes::default().with(Change::ApiKey)
        };
        if changes != allowed {
            return Err(forget_alone_issue());
        }
        return Ok(forget_https_plan(saved, api, changes, request.workers_ready, request.previous_stale));
    }
    let issues = draft.issues();
    if !issues.is_empty() {
        return Err(PrepareError::Draft(issues));
    }
    let path = draft.gguf.as_deref().ok_or_else(|| issue(Field::Gguf, Msg::text(&Text::ChooseGgufFileTranslationModel)))?;
    let reusable = if request.previous_stale {
        None
    } else {
        request.saved.and_then(|saved| saved.settings.translator.as_ref())
            .map(|translator| &translator.gguf)
            .filter(|gguf| gguf.path == path && gguf.unchanged().unwrap_or(false))
    };
    let gguf = if let Some(gguf) = reusable {
        gguf.clone()
    } else {
        changes = changes.with(Change::Gguf);
        gguf::fingerprint(path, cancel)?.0
    };
    if draft.translator.context_size > gguf.context_length {
        return Err(issue(Field::ContextSize, Msg::capture(|| say(&Text::ModelSupportsAtMostTokensContext { limit: arg(&gguf.context_length) }))));
    }
    if changes.count() == 0 {
        return Ok(Prepared::Nothing);
    }
    let translator = Some(Translator { gguf, options: draft.translator });
    let api = request.saved.and_then(|saved| saved.api.clone()).map(|mut api| {
        api.enabled = false;
        api.consented_config_id = None;
        api
    });
    let key = if draft.api.key == KeyIntent::Forget && request.key_status.on_disk() { KeyWrite::Remove } else { KeyWrite::Keep };
    let meta = PlanMeta { saved: request.saved, workers_ready: request.workers_ready, previous_stale: request.previous_stale };
    Ok(ready(meta, draft, changes, translator, api, key))
}

fn prepare_api(request: Request<'_>, draft: &Draft, changes: Changes, cancel: &CancellationToken) -> Result<Prepared, PrepareError> {
    if cancel.is_cancelled() {
        return Err(PrepareError::Cancelled);
    }
    let Request { saved, key, consent, key_status, api_unavailable, workers_ready, previous_stale, .. } = request;
    let url = ApiUrl::parse(&draft.api.url);
    let mut issues = draft.api.issues_for_url(url.as_ref());
    issues.extend(draft.device_issues());
    if !issues.is_empty() {
        return Err(PrepareError::Draft(issues));
    }
    let url = url.map_err(ApiConfigError::Url)?;
    let canonical = url.as_str();
    let previous = saved.and_then(|saved| saved.api.as_ref());
    let same_url = previous.map(|api| &api.connection).filter(|connection| connection.url == canonical);
    // "Xóa key" for an https address: the key goes and API mode turns off.
    // Nothing is sent, so no consent is asked, and no worker is started so a
    // missing or failing standby GGUF cannot roll the key back on disk.
    if draft.api.key == KeyIntent::Forget && matches!(url, ApiUrl::Https(_)) {
        let Some(saved) = saved else { return Err(key_required()) };
        let Some(api) = saved.api.clone() else { return Err(key_required()) };
        let allowed = if saved.api_mode() {
            Changes::default().with(Change::ApiKey)
        } else {
            Changes::default().with(Change::ApiKey).with(Change::Mode)
        };
        if changes != allowed {
            return Err(forget_alone_issue());
        }
        return Ok(forget_https_plan(saved, api, changes, workers_ready, previous_stale));
    }
    // Everything below sends requests: refuse it before sealing a key or asking consent.
    if let Some(reason) = api_unavailable.filter(|reason| !reason.is_empty()) {
        return Err(issue(Field::Mode, reason.clone()));
    }
    let key = match &url {
        ApiUrl::Https(address) => match draft.api.key {
            KeyIntent::Replace => {
                let key = key.ok_or_else(key_required)?;
                let sealed = api_key::seal(address, &key);
                drop(key);
                KeyWrite::Store(sealed?)
            }
            KeyIntent::Keep if same_url.is_some() && key_status == KeyStatus::Present => KeyWrite::Keep,
            KeyIntent::Keep if same_url.is_some() && let KeyStatus::Unreadable(reason) = &key_status => {
                return Err(issue(Field::ApiKey, reason.clone()));
            }
            KeyIntent::Keep | KeyIntent::Forget => return Err(key_required()),
        },
        // A local address takes no key: one left on disk is removed.
        ApiUrl::Loopback(_) => match &key_status {
            KeyStatus::Present | KeyStatus::Unusable => KeyWrite::Remove,
            KeyStatus::Unreadable(reason) => return Err(issue(Field::ApiKey, reason.clone())),
            KeyStatus::Absent => KeyWrite::Keep,
        },
    };
    if cancel.is_cancelled() {
        return Err(PrepareError::Cancelled);
    }
    if changes.count() == 0 {
        return Ok(Prepared::Nothing);
    }
    let kept = same_url.filter(|_| draft.api.key != KeyIntent::Replace);
    let config_id = kept.map_or_else(api_config::new_config_id, |connection| connection.config_id.clone());
    let provider = if draft.api.provider == Provider::Custom { Provider::of(canonical) } else { draft.api.provider };
    let format = same_url.filter(|connection| connection.model == draft.api.model)
        .map_or(provider.format(), |connection| connection.format);
    let api = ApiState {
        schema_version: api_config::STATE_VERSION,
        enabled: true,
        consented_config_id: Some(config_id.clone()),
        connection: ApiConfig {
            url: canonical.to_owned(),
            model: draft.api.model.clone(),
            format,
            max_tokens: draft.api.max_tokens,
            temperature: kept.and_then(|connection| connection.temperature),
            daily_cap: draft.api.daily_cap,
            config_id,
        },
    };
    api.check()?;
    let already_consented = previous.is_some_and(|previous| previous.consented() && previous.connection.config_id == api.connection.config_id);
    if !already_consented && consent != Some(canonical) {
        return Ok(Prepared::NeedsConsent(ConsentAsk {
            url: canonical.to_owned(),
            host: url.host().to_owned(),
            loopback: matches!(url, ApiUrl::Loopback(_)),
        }));
    }
    let translator = saved.and_then(|saved| saved.settings.translator.clone());
    Ok(ready(PlanMeta { saved, workers_ready, previous_stale }, draft, changes, translator, Some(api), key))
}

/// Edits in the tab the draft does not save (API fields in Local mode, local
/// model fields in API mode), as the message Save shows, or `None`. The window
/// uses the same rule so its Save bar and [`prepare`] agree.
#[must_use]
pub fn dormant_edits(saved: &Draft, draft: &Draft) -> Option<Msg> {
    // The same comparison as the Save bar's count (canonical address, not the
    // typed spelling); the provider is only a preset for the address.
    const API_TAB: [Change; 4] = [Change::ApiUrl, Change::ApiModel, Change::ApiCap, Change::ApiMaxTokens];
    const LOCAL_TAB: [Change; 5] = [Change::Gguf, Change::TranslatorDevice, Change::ContextSize, Change::MaxTokens, Change::Temperature];
    let changes = Changes::between(Some(saved), draft);
    let hidden = |tab: &[Change]| tab.iter().any(|change| changes.contains(*change));
    match draft.mode {
        Mode::Local => {
            // A new key typed in the API tab is an edit there too.
            let edited = hidden(&API_TAB) || draft.api.key == KeyIntent::Replace;
            edited.then(|| Msg::text(&Text::YourApiTabHasUnsavedChanges))
        }
        Mode::Api => hidden(&LOCAL_TAB).then(|| Msg::text(&Text::LocalModelTabHasUnsavedChanges)),
    }
}

fn forget_alone_issue() -> PrepareError {
    issue(Field::ApiKey, forget_alone_message())
}

/// Why a key removal mixed with other edits is refused.
#[must_use]
pub fn forget_alone_message() -> Msg {
    Msg::text(&Text::RemovingKeySavedOwnPutOther)
}

#[derive(Clone, Copy)]
struct PlanMeta<'a> {
    saved: Option<&'a Target>,
    workers_ready: bool,
    previous_stale: bool,
}

fn forget_https_plan(saved: &Target, mut api: ApiState, changes: Changes, workers_ready: bool, previous_stale: bool) -> Prepared {
    api.enabled = false;
    api.consented_config_id = None;
    Prepared::Ready(Plan {
        previous: Some(saved.clone()),
        next: Target { settings: saved.settings.clone(), api: Some(api) },
        changes,
        key: KeyWrite::Remove,
        workers_ready,
        skip_start: true,
        previous_stale,
    })
}

fn ready(meta: PlanMeta<'_>, draft: &Draft, changes: Changes, translator: Option<Translator>, api: Option<ApiState>, key: KeyWrite) -> Prepared {
    let settings = Settings {
        schema_version: settings::SCHEMA_VERSION,
        translator,
        detector: draft.detector,
        ocr: draft.ocr,
        restoration: draft.restoration,
        restorer_device: draft.restorer_device,
    };
    Prepared::Ready(Plan {
        previous: meta.saved.cloned(),
        next: Target { settings, api },
        changes,
        key,
        workers_ready: meta.workers_ready,
        skip_start: false,
        previous_stale: meta.previous_stale,
    })
}

/// How a failed Save left things.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovery {
    /// The failure came before anything was stopped or written.
    Untouched,
    /// Previous files restored and the previous configuration running again
    /// (after a Save that never stopped the workers, they simply kept running).
    Restarted,
    /// Previous files restored; there was no saved configuration to start.
    NothingSaved,
    /// Previous files restored, but the previous local GGUF was stale so it was not reloaded.
    PreviousStale,
    /// Previous files restored, but the previous configuration did not start.
    RestartFailed(Msg),
    /// Restoring failed; the journal stays and the next start retries it.
    RestoreFailed(Msg),
}

#[derive(Debug, Error)]
#[error("{}: {} {}", step.label(), .message.get(), recovery_text(.recovery))]
pub struct SaveError {
    pub step: Step,
    pub message: Msg,
    pub recovery: Recovery,
}

impl SaveError {
    /// The line under the step list: the failed step already shows its message,
    /// so this says only what was kept.
    #[must_use]
    pub fn summary(&self) -> Msg {
        Msg::capture(|| say(&Text::NotSaved { kept: recovery_text(&self.recovery) }))
    }
}

fn recovery_text(recovery: &Recovery) -> String {
    match recovery {
        Recovery::Untouched => say(&Text::ConfigurationUseDidNotChange),
        Recovery::Restarted => say(&Text::PreviousConfigurationRestoredRunsAsBefore),
        Recovery::NothingSaved => say(&Text::NothingWrittenYourDraftKeptEditing),
        Recovery::PreviousStale => say(&Text::PreviousConfigurationRestoredButCouldNot),
        Recovery::RestartFailed(reason) => say(&Text::PreviousConfigurationRestoredButCouldNot2 { reason: reason.get().to_owned() }),
        Recovery::RestoreFailed(reason) => say(&Text::ConfigurationFileCouldNotRestoredClose { reason: reason.get().to_owned() }),
    }
}

/// Runs a prepared Save. `progress` receives each step of [`Plan::steps`] and,
/// after a failure, the [`Row::Restore`] that undoes it.
/// The caller closes the idle job queue and owns this layout's Save until it finishes.
///
/// # Errors
/// [`SaveError`] naming the failed step and how the previous state was recovered.
pub async fn apply<R, P>(layout: &Layout, plan: &Plan, runtime: &mut R, cancel: &CancellationToken, mut progress: P) -> Result<(), SaveError>
where
    R: Runtime + Send,
    P: FnMut(Row, StepState) + Send,
{
    // Bundled locks are read before anything stops, so a broken install fails
    // cleanly; a Save that changes no settings and starts nothing needs none.
    let rendered = if plan.writes_projections() || projections_oversized(layout).await {
        let render_layout = layout.clone();
        let settings = plan.next.settings.clone();
        blocking(move || projection::render(&render_layout, &settings)).await
            .map_err(|message| SaveError { step: Step::Write, message, recovery: Recovery::Untouched })?
    } else {
        Vec::new()
    };
    match run(layout, plan, rendered, runtime, cancel, &mut progress).await {
        Ok(()) => Ok(()),
        Err((step, message)) => {
            progress(Row::Step(step), StepState::Failed(message.clone()));
            let restore = Row::Restore(plan.previous.is_some() && plan.steps().contains(&Step::Stop));
            progress(restore, StepState::Active);
            let recovery = rollback(layout, plan, runtime).await;
            progress(restore, match &recovery {
                Recovery::PreviousStale => StepState::Failed(stale_gguf_step_reason()),
                Recovery::RestartFailed(reason) | Recovery::RestoreFailed(reason) => StepState::Failed(reason.clone()),
                Recovery::Untouched | Recovery::Restarted | Recovery::NothingSaved => StepState::Done,
            });
            Err(SaveError { step, message, recovery })
        }
    }
}

fn stale_gguf_step_reason() -> Msg {
    Msg::text(&Text::TranslationModelFileChangedGoneSince)
}

type Failure = (Step, Msg);

async fn blocking<T, E>(task: impl FnOnce() -> Result<T, E> + Send + 'static) -> Result<T, Msg>
where
    T: Send + 'static,
    E: fmt::Display + Send + 'static,
{
    tokio::task::spawn_blocking(task).await
        .map_err(|error| Msg::text(&Text::ConfigurationFileOperationInterrupted { error: arg(&error) }))?
        .map_err(|error| Msg::capture(|| error.to_string()))
}

async fn run<R, P>(
    layout: &Layout,
    plan: &Plan,
    mut rendered: Vec<(ManagedFile, Vec<u8>)>,
    runtime: &mut R,
    cancel: &CancellationToken,
    progress: &mut P,
) -> Result<(), Failure>
where
    R: Runtime + Send,
    P: FnMut(Row, StepState) + Send,
{
    let steps = plan.steps();
    let started_workers = steps.contains(&Step::Start);
    for step in steps {
        if cancel.is_cancelled() {
            return Err((step, Msg::text(&Text::Cancelled)));
        }
        progress(Row::Step(step), StepState::Active);
        let result = match step {
            Step::Stop => runtime.stop().await.map_err(|error| error.0),
            Step::Write => {
                let layout = layout.clone();
                let plan = plan.clone();
                let rendered = std::mem::take(&mut rendered);
                blocking(move || write(&layout, &plan, &rendered)).await
            }
            Step::Start => runtime.start(&plan.next, cancel).await.map_err(|error| error.0),
            Step::Verify(stage) => runtime.verify(stage, &plan.next, cancel).await.map_err(|error| error.0),
            Step::Commit => commit_step(layout, plan, started_workers, runtime, cancel).await,
        };
        result.map_err(|message| (step, message))?;
        progress(Row::Step(step), StepState::Done);
    }
    Ok(())
}

/// Runs pre-commit disk staging before the final worker liveness check and
/// cancel gate so neither a dead worker nor a late Cancel can commit.
async fn commit_step<R: Runtime + Send>(
    layout: &Layout,
    plan: &Plan,
    started_workers: bool,
    runtime: &mut R,
    cancel: &CancellationToken,
) -> Result<(), Msg> {
    let prep_layout = layout.clone();
    let options = journal::CommitOptions {
        keep_broken_settings: plan.previous.is_none(),
        key_kept: matches!(plan.key, KeyWrite::Keep),
    };
    blocking(move || journal::prepare_commit(&prep_layout, options)).await?;
    if started_workers {
        runtime.check_alive().await.map_err(|error| error.0)?;
    }
    if cancel.is_cancelled() {
        return Err(Msg::text(&Text::Cancelled));
    }
    let finish_layout = layout.clone();
    let finish_cancel = cancel.clone();
    blocking(move || {
        if finish_cancel.is_cancelled() {
            return Err(Msg::text(&Text::Cancelled));
        }
        journal::finish_commit(&finish_layout).map_err(|error| Msg::capture(|| error.to_string()))
    })
    .await
}

fn write(layout: &Layout, plan: &Plan, rendered: &[(ManagedFile, Vec<u8>)]) -> Result<(), JournalError> {
    let asides = journal::begin(layout)?;
    // A projection moved aside (too large for the journal, possibly put back by
    // an earlier Save's journal just now) is deleted at commit unless this Save
    // writes it again: stop here and roll back rather than lose it.
    if let Some(file) = asides.iter().find(|file| !matches!(file, ManagedFile::ApiState | ManagedFile::ApiKey) && !rendered.iter().any(|(written, _)| written == *file)) {
        return Err(JournalError::NotRewritten { path: projection::shown(layout, &file.path(layout)) });
    }
    projection::write(layout, rendered).map_err(JournalError::Projection)?;
    let path = ManagedFile::ApiState.path(layout);
    let result = match &plan.next.api {
        Some(api) => fsx::write_atomic(&path, &api_config::encode(api)?),
        None => fsx::remove_if_exists(&path),
    };
    result.map_err(|source| JournalError::Io { path: projection::shown(layout, &path), source })?;
    match &plan.key {
        KeyWrite::Keep => Ok(()),
        KeyWrite::Store(sealed) => api_key::write_sealed(&layout.runtime(), sealed).map_err(JournalError::Key),
        KeyWrite::Remove => api_key::forget(&layout.runtime()).map_err(JournalError::Key),
    }
}

/// A projection file too large for the journal to keep inline is moved aside
/// by the Save and must then be written again, or the Save would delete it.
async fn projections_oversized(layout: &Layout) -> bool {
    let paths: Vec<PathBuf> = [ManagedFile::Settings, ManagedFile::DetectorSelection, ManagedFile::OcrSelection, ManagedFile::ModelAssets]
        .into_iter()
        .map(|file| file.path(layout))
        .collect();
    tokio::task::spawn_blocking(move || paths.iter().any(|path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.len() > journal::LIMIT)))
        .await
        .unwrap_or(true)
}

async fn rollback<R: Runtime + Send>(layout: &Layout, plan: &Plan, runtime: &mut R) -> Recovery {
    let stopped_workers = plan.steps().contains(&Step::Stop);
    // Workers may still hold the new files open; stop them before restoring. A
    // failure here is reported by the restart below if it matters.
    let stopped = if stopped_workers { runtime.stop().await } else { Ok(()) };
    let restore_layout = layout.clone();
    if let Err(message) = blocking(move || journal::restore(&restore_layout)).await {
        return Recovery::RestoreFailed(message);
    }
    let Some(previous) = &plan.previous else { return Recovery::NothingSaved };
    if !stopped_workers {
        return Recovery::Restarted;
    }
    if let Err(error) = stopped {
        return Recovery::RestartFailed(error.0);
    }
    if let Some(local) = previous.local() {
        if plan.previous_stale {
            return Recovery::PreviousStale;
        }
        let gguf = local.gguf.clone();
        let freshness = tokio::task::spawn_blocking(move || gguf.freshness()).await;
        match freshness {
            Ok(gguf::Freshness::Unchanged) => {}
            Ok(gguf::Freshness::Changed) => return Recovery::PreviousStale,
            // An unreadable file (access denied, a share briefly away) is not a
            // change: report the failed restart without latching it as stale.
            Ok(gguf::Freshness::Unavailable(error)) => return Recovery::RestartFailed(Msg::capture(|| error.to_string())),
            Err(error) => return Recovery::RestartFailed(Msg::capture(|| error.to_string())),
        }
    }
    // Restarting the configuration that was running is never cancelled.
    match runtime.start(previous, &CancellationToken::new()).await {
        Ok(()) => Recovery::Restarted,
        Err(_) if runtime.was_stale_gguf() => Recovery::PreviousStale,
        Err(error) => Recovery::RestartFailed(error.0),
    }
}

#[derive(Debug, Error)]
pub enum JournalError {
    #[error("{}", say(&Text::CouldNotWriteRead { path: arg(&.path), source: arg(&.source) }))]
    Io { path: String, source: std::io::Error },
    #[error("{}", say(&Text::JournalUnfinishedSaveBrokenFileKept { e0: arg(&.0) }))]
    Corrupt(String),
    #[error("{}", say(&Text::FolderNotConfigurationFileRenameMove { path: arg(&.path) }))]
    NotAFile { path: String },
    #[error("{}", say(&Text::NotValidTemporaryFolderMayLink { path: arg(&.path) }))]
    NotADir { path: String },
    #[error("{}", say(&Text::TemporaryFileHeldOpenByAnother { path: arg(&.path) }))]
    AsideOccupied { path: String },
    #[error("{}", say(&Text::TooLargeSaveDoesNotRewrite { path: arg(&.path) }))]
    NotRewritten { path: String },
    #[error(transparent)]
    Projection(ProjectionError),
    /// The API state could not be encoded.
    #[error(transparent)]
    Api(#[from] ApiConfigError),
    /// The sealed key could not be written or removed.
    #[error(transparent)]
    Key(KeyError),
}

/// What the app finds when it opens.
#[derive(Debug, PartialEq)]
pub struct Startup {
    pub settings: Option<Settings>,
    /// Validated API state, if present.
    pub api: Option<ApiState>,
    /// Why the saved API state could not be read.
    pub api_problem: Option<Msg>,
    /// A Save was interrupted (crash, power loss) and has been rolled back.
    pub recovered: bool,
    /// The saved GGUF is missing or no longer matches its hash stamp: the
    /// translator must not start until a Save checks it again.
    pub gguf_changed: bool,
}

#[derive(Debug, Error)]
pub enum StartupError {
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Projection(#[from] ProjectionError),
}

/// Rolls back an interrupted Save, loads the settings and rewrites the
/// projections for the current app folder.
///
/// # Errors
/// An unreadable journal or settings file, or a projection that cannot be written.
pub fn startup(layout: &Layout) -> Result<Startup, StartupError> {
    let recovered = journal::restore(layout)?;
    if let Err(error) = journal::finish_orphans(layout) {
        tracing::warn!(%error, "orphan save-aside cleanup did not finish on startup");
    }
    let settings = settings::load(layout)?;
    if let Some(saved) = &settings {
        projection::write(layout, &projection::render(layout, saved)?)?;
    }
    // Only a real change latches the GGUF as stale; a file that cannot be read
    // right now (access denied, a share briefly away) is checked again when
    // the app starts it, which can be retried.
    let gguf_changed = settings.as_ref().and_then(|saved| saved.translator.as_ref())
        .is_some_and(|translator| matches!(translator.gguf.freshness(), gguf::Freshness::Changed));
    let (api, api_problem) = match api_config::load(&layout.runtime()) {
        Ok(api) => (api, None),
        Err(error) => (None, Some(Msg::capture(|| error.to_string()))),
    };
    Ok(Startup { settings, api, api_problem, recovered, gguf_changed })
}

mod journal {
    use std::path::PathBuf;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;

    use super::{Deserialize, JournalError, Layout, ManagedFile, Path, Serialize, fsx, projection};

    pub(super) const LIMIT: u64 = 1024 * 1024;
    /// Version 2 records the six files of [`ManagedFile::ALL`] inline; version 1
    /// records only the first four. Version 3 adds `aside: true` entries for
    /// files larger than [`LIMIT`] that are renamed into `.runtime/save-aside`.
    const VERSION_V2: u32 = 2;
    const VERSION_ASIDE: u32 = 3;
    const LEGACY: [ManagedFile; 4] = [ManagedFile::Settings, ManagedFile::DetectorSelection, ManagedFile::OcrSelection, ManagedFile::ModelAssets];
    // Six base64 entries at the per-file limit take just over 8 MiB with JSON overhead.
    const JOURNAL_LIMIT: u64 = 9 * LIMIT;

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Journal {
        schema_version: u32,
        files: Vec<Entry>,
        /// Recorded by `prepare_commit` before staging an inline broken-settings
        /// backup in `.runtime/save-aside/settings.json` so `restore` removes
        /// only a pending copy owned by this Save and never touches an earlier
        /// committed orphan backup.
        #[serde(default, deserialize_with = "present_u64", skip_serializing_if = "Option::is_none")]
        pending_broken_len: Option<u64>,
    }

    /// Previous contents recorded in a journal entry's `"before"` field.
    ///
    /// Keeps an omitted key (`Missing`, valid only alongside `"aside": true` in v3)
    /// distinct from `"before": null` (`Absent`, meaning the file did not exist)
    /// so a truncated entry is rejected instead of deleting the target file.
    #[derive(Default)]
    enum Before {
        #[default]
        Missing,
        Absent,
        Bytes(String),
    }

    impl Before {
        const fn is_missing(&self) -> bool {
            matches!(self, Self::Missing)
        }

        fn deserialize_present<'de, D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            Ok(match Option::<String>::deserialize(deserializer)? {
                None => Self::Absent,
                Some(text) => Self::Bytes(text),
            })
        }

        fn serialize_present<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            match self {
                Self::Missing | Self::Absent => serializer.serialize_none(),
                Self::Bytes(text) => serializer.serialize_str(text),
            }
        }
    }

    /// Distinguishes an absent `"aside"` key (`None`) from `"aside": true/false`
    /// and rejects `"aside": null`.
    fn present_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        bool::deserialize(deserializer).map(Some)
    }

    /// Distinguishes an absent `"len"` key (`None`) from `"len": N` and rejects
    /// `"len": null`.
    fn present_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        u64::deserialize(deserializer).map(Some)
    }

    /// Either `{ file, before }` (inline base64 or `null`) or, in v3,
    /// `{ file, aside: true, len }`.
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Entry {
        file: ManagedFile,
        #[serde(
            default,
            deserialize_with = "Before::deserialize_present",
            serialize_with = "Before::serialize_present",
            skip_serializing_if = "Before::is_missing"
        )]
        before: Before,
        #[serde(default, deserialize_with = "present_bool", skip_serializing_if = "Option::is_none")]
        aside: Option<bool>,
        #[serde(default, deserialize_with = "present_u64", skip_serializing_if = "Option::is_none")]
        len: Option<u64>,
    }

    impl Entry {
        fn inline(file: ManagedFile, before: Option<String>) -> Self {
            let before = match before {
                None => Before::Absent,
                Some(text) => Before::Bytes(text),
            };
            Self { file, before, aside: None, len: None }
        }

        const fn aside(file: ManagedFile, len: u64) -> Self {
            Self { file, before: Before::Missing, aside: Some(true), len: Some(len) }
        }
    }

    #[derive(Clone, Copy)]
    pub(super) struct CommitOptions {
        pub(super) keep_broken_settings: bool,
        pub(super) key_kept: bool,
    }

    enum Restorable {
        Inline(Option<Vec<u8>>),
        AsidePresent(PathBuf),
        AsideAbsent,
    }

    struct ParsedJournal {
        journal: Journal,
        entries: Vec<(ManagedFile, Restorable)>,
    }

    fn io(layout: &Layout, path: &Path) -> impl FnOnce(std::io::Error) -> JournalError {
        let shown = projection::shown(layout, path);
        move |source| JournalError::Io { path: shown, source }
    }

    fn is_regular_file(meta: &std::fs::Metadata) -> bool {
        let kind = meta.file_type();
        kind.is_file() && !kind.is_symlink()
    }

    /// Returns `Ok(true)` when `.runtime/save-aside` exists as a real directory
    /// (not a symlink, junction, or file), `Ok(false)` when it does not exist,
    /// and `Err(NotADir)` if anything else occupies that path.
    fn check_aside_dir(layout: &Layout) -> Result<bool, JournalError> {
        let aside_dir = layout.save_aside();
        match std::fs::symlink_metadata(&aside_dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(io(layout, &aside_dir)(error)),
            Ok(meta) => {
                let kind = meta.file_type();
                if kind.is_dir() && !kind.is_symlink() {
                    Ok(true)
                } else {
                    Err(JournalError::NotADir { path: projection::shown(layout, &aside_dir) })
                }
            }
        }
    }

    /// Ensures `.runtime/save-aside` exists and is a real directory before any
    /// write or rename inside it.
    fn ensure_aside_dir(layout: &Layout) -> Result<(), JournalError> {
        if check_aside_dir(layout)? {
            return Ok(());
        }
        let aside_dir = layout.save_aside();
        std::fs::create_dir_all(&aside_dir).map_err(io(layout, &aside_dir))?;
        if !check_aside_dir(layout)? {
            return Err(JournalError::NotADir { path: projection::shown(layout, &aside_dir) });
        }
        Ok(())
    }

    fn remove_regular_if_exists(layout: &Layout, path: &Path) -> Result<(), JournalError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if is_regular_file(&meta) => fsx::remove_if_exists(path).map_err(io(layout, path)),
            Ok(_) => Err(JournalError::NotAFile { path: projection::shown(layout, path) }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io(layout, path)(error)),
        }
    }

    /// Matches exactly the temporary file names `fsx::write_atomic` creates in
    /// `.runtime/save-aside`: `.<aside_name>.<32 lowercase hex>.tmp`.
    fn is_aside_temp_name(name: &str) -> bool {
        let Some(rest) = name.strip_prefix('.') else {
            return false;
        };
        ManagedFile::ALL.iter().any(|file| {
            let Some(tail) = rest.strip_prefix(file.aside_name()).and_then(|after| after.strip_prefix('.')) else {
                return false;
            };
            let Some((hex, ext)) = tail.split_once('.') else {
                return false;
            };
            ext == "tmp"
                && hex.len() == 32
                && hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
    }

    /// Removes regular files in `.runtime/save-aside` matching the exact
    /// temporary name `fsx::write_atomic` creates for a managed aside file
    /// (`.<aside_name>.<32 lowercase hex>.tmp`). Never follows links and never
    /// touches any other entry.
    fn remove_aside_temps(layout: &Layout) {
        if !matches!(check_aside_dir(layout), Ok(true)) {
            return;
        }
        let aside_dir = layout.save_aside();
        let entries = match std::fs::read_dir(&aside_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(path = %projection::shown(layout, &aside_dir), %error, "could not list save-aside for temporary files");
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(path = %projection::shown(layout, &aside_dir), %error, "could not read a save-aside entry");
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !is_aside_temp_name(name) {
                continue;
            }
            let path = entry.path();
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if is_regular_file(&meta) => {
                    if let Err(error) = fsx::remove_if_exists(&path) {
                        tracing::warn!(path = %projection::shown(layout, &path), %error, "could not remove temporary file in save-aside");
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(path = %projection::shown(layout, &path), %error, "could not inspect temporary file in save-aside");
                }
            }
        }
    }

    fn remove_empty_aside_dir(layout: &Layout) {
        if !matches!(check_aside_dir(layout), Ok(true)) {
            return;
        }
        let aside_dir = layout.save_aside();
        match std::fs::remove_dir(&aside_dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %projection::shown(layout, &aside_dir), %error, "save-aside folder could not be removed");
            }
        }
    }

    /// Cleans up `.runtime/save-aside` when no journal exists. Any aside file
    /// present then came from a committed Save: `settings.json` becomes
    /// `settings.broken.json`, every other aside is removed, and the empty
    /// folder is removed.
    pub(super) fn finish_orphans(layout: &Layout) -> Result<(), JournalError> {
        if !check_aside_dir(layout)? {
            return Ok(());
        }
        // Check every managed slot before mutating anything so a symlink/folder
        // inside save-aside aborts without touching other files.
        let mut settings_present = false;
        for file in ManagedFile::ALL {
            let aside = file.aside_path(layout);
            match std::fs::symlink_metadata(&aside) {
                Ok(meta) if is_regular_file(&meta) => {
                    if file == ManagedFile::Settings {
                        settings_present = true;
                    }
                }
                Ok(_) => return Err(JournalError::NotAFile { path: projection::shown(layout, &aside) }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io(layout, &aside)(error)),
            }
        }
        if settings_present {
            let settings_aside = ManagedFile::Settings.aside_path(layout);
            let broken = layout.runtime().join("settings.broken.json");
            if let Err(primary) = std::fs::rename(&settings_aside, &broken) {
                let fallback = layout.runtime().join(format!("settings.broken-{}.json", uuid::Uuid::new_v4().simple()));
                match std::fs::rename(&settings_aside, &fallback) {
                    Ok(()) => {
                        tracing::warn!(
                            target = %projection::shown(layout, &broken),
                            fallback = %projection::shown(layout, &fallback),
                            error = %primary,
                            "could not replace settings.broken.json; preserved backup under fallback name"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            path = %projection::shown(layout, &settings_aside),
                            target = %projection::shown(layout, &broken),
                            fallback = %projection::shown(layout, &fallback),
                            primary = %primary,
                            %error,
                            "could not move committed settings save-aside backup; will retry later"
                        );
                    }
                }
            }
        }
        for file in ManagedFile::ALL {
            if file == ManagedFile::Settings {
                continue;
            }
            let aside = file.aside_path(layout);
            match remove_regular_if_exists(layout, &aside) {
                Ok(()) => {}
                Err(JournalError::NotAFile { path }) => return Err(JournalError::NotAFile { path }),
                Err(error) => {
                    tracing::warn!(
                        path = %projection::shown(layout, &aside),
                        %error,
                        "could not remove committed save-aside file; will retry later"
                    );
                }
            }
        }
        remove_aside_temps(layout);
        remove_empty_aside_dir(layout);
        Ok(())
    }

    fn parse_journal(layout: &Layout, journal_path: &Path, bytes: &[u8]) -> Result<ParsedJournal, JournalError> {
        let corrupt = || JournalError::Corrupt(projection::shown(layout, journal_path));
        let journal: Journal = serde_json::from_slice(bytes).map_err(|_| corrupt())?;
        // Exactly the files that version records, each once: a journal missing
        // api.json would otherwise "restore" while the new address stays.
        let (expected, allow_aside): (&[ManagedFile], bool) = match journal.schema_version {
            1 => (&LEGACY, false),
            VERSION_V2 => (&ManagedFile::ALL, false),
            VERSION_ASIDE => (&ManagedFile::ALL, true),
            _ => return Err(corrupt()),
        };
        if journal.schema_version < VERSION_V2 && journal.pending_broken_len.is_some() {
            return Err(corrupt());
        }
        let listed: Vec<ManagedFile> = journal.files.iter().map(|entry| entry.file).collect();
        if listed.len() != expected.len() || expected.iter().any(|file| listed.iter().filter(|listed| *listed == file).count() != 1) {
            return Err(corrupt());
        }
        let aside_dir_exists = check_aside_dir(layout)?;
        // Validate and decode everything first: a bad entry must not leave a half-restored set.
        let mut entries = Vec::with_capacity(journal.files.len());
        for entry in &journal.files {
            let state = match (&entry.before, entry.aside, entry.len) {
                (Before::Absent, None, None) => Restorable::Inline(None),
                (Before::Bytes(text), None, None) => Restorable::Inline(Some(BASE64.decode(text).map_err(|_| corrupt())?)),
                (Before::Missing, Some(true), Some(expected_len)) if allow_aside && expected_len > LIMIT => {
                    let aside_present = if aside_dir_exists {
                        let aside = entry.file.aside_path(layout);
                        match std::fs::symlink_metadata(&aside) {
                            Ok(meta) if is_regular_file(&meta) && meta.len() == expected_len => Some(aside),
                            Ok(_) => return Err(corrupt()),
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                            Err(error) => return Err(io(layout, &aside)(error)),
                        }
                    } else {
                        None
                    };
                    if let Some(aside) = aside_present {
                        Restorable::AsidePresent(aside)
                    } else {
                        // An aside entry records the original file's length (> LIMIT).
                        // When the aside is absent, the original is still in place only
                        // if the target itself is a regular file with that exact length.
                        let target = entry.file.path(layout);
                        match std::fs::symlink_metadata(&target) {
                            Ok(meta) if is_regular_file(&meta) && meta.len() == expected_len => Restorable::AsideAbsent,
                            Ok(_) => return Err(corrupt()),
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(corrupt()),
                            Err(error) => return Err(io(layout, &target)(error)),
                        }
                    }
                }
                _ => return Err(corrupt()),
            };
            if entry.file == ManagedFile::Settings
                && let Some(pending_len) = journal.pending_broken_len
            {
                let Restorable::Inline(Some(before)) = &state else { return Err(corrupt()) };
                if u64::try_from(before.len()).ok() != Some(pending_len) {
                    return Err(corrupt());
                }
                if aside_dir_exists {
                    let pending = ManagedFile::Settings.aside_path(layout);
                    match std::fs::symlink_metadata(&pending) {
                        // The pending copy is exactly the `before` this Save staged;
                        // another file of the same length is not ours to remove.
                        Ok(meta) if is_regular_file(&meta) && meta.len() == pending_len => {
                            if !fsx::matches_bytes(&pending, before) {
                                return Err(corrupt());
                            }
                        }
                        Ok(meta) if !is_regular_file(&meta) => {
                            return Err(JournalError::NotAFile { path: projection::shown(layout, &pending) });
                        }
                        Ok(_) => return Err(corrupt()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(io(layout, &pending)(error)),
                    }
                }
            }
            entries.push((entry.file, state));
        }
        Ok(ParsedJournal { journal, entries })
    }

    /// Records the current contents of every managed file, durably, before any changes.
    /// Returns the files moved aside (too large to keep in the journal).
    pub(super) fn begin(layout: &Layout) -> Result<Vec<ManagedFile>, JournalError> {
        // A journal still here holds the only copy of the configuration before an
        // earlier Save whose rollback failed. Put that back first; never overwrite it.
        restore(layout)?;
        finish_orphans(layout)?;
        let mut files = Vec::with_capacity(ManagedFile::ALL.len());
        let mut asides = Vec::new();
        for file in ManagedFile::ALL {
            let path = file.path(layout);
            let meta = match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    files.push(Entry::inline(file, None));
                    continue;
                }
                Err(error) => return Err(io(layout, &path)(error)),
                Ok(meta) if !is_regular_file(&meta) => {
                    return Err(JournalError::NotAFile { path: projection::shown(layout, &path) });
                }
                Ok(meta) => meta,
            };
            if meta.len() > LIMIT {
                files.push(Entry::aside(file, meta.len()));
                asides.push(file);
                continue;
            }
            match fsx::read_limited(&path, LIMIT) {
                Ok(before) => files.push(Entry::inline(file, before.map(|bytes| BASE64.encode(bytes)))),
                Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                    let current = std::fs::symlink_metadata(&path).map_err(io(layout, &path))?;
                    if !is_regular_file(&current) {
                        return Err(JournalError::NotAFile { path: projection::shown(layout, &path) });
                    }
                    if current.len() <= LIMIT {
                        return Err(io(layout, &path)(error));
                    }
                    files.push(Entry::aside(file, current.len()));
                    asides.push(file);
                }
                Err(error) => return Err(io(layout, &path)(error)),
            }
        }
        // Every aside slot this Save needs must be free before the journal is
        // written; otherwise a failed rename would leave a v3 journal pointing
        // at a stale aside from an older committed Save.
        for &file in &asides {
            let aside = file.aside_path(layout);
            match std::fs::symlink_metadata(&aside) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => return Err(JournalError::AsideOccupied { path: projection::shown(layout, &aside) }),
                Err(error) => return Err(io(layout, &aside)(error)),
            }
        }
        let schema_version = if asides.is_empty() { VERSION_V2 } else { VERSION_ASIDE };
        let journal = Journal { schema_version, files, pending_broken_len: None };
        let journal_path = layout.save_journal();
        let bytes = serde_json::to_vec(&journal).map_err(|_| JournalError::Corrupt(projection::shown(layout, &journal_path)))?;
        fsx::write_atomic(&journal_path, &bytes).map_err(io(layout, &journal_path))?;
        if !asides.is_empty() {
            ensure_aside_dir(layout)?;
            for &file in &asides {
                let target = file.path(layout);
                let aside = file.aside_path(layout);
                std::fs::rename(&target, &aside).map_err(io(layout, &target))?;
            }
        }
        Ok(asides)
    }

    /// Performs all pre-commit disk staging (journal read, pending broken-settings
    /// backup in `.runtime/save-aside`, and moving an oversized kept `api-key.bin`
    /// back) while the journal remains intact for rollback if a later check fails.
    pub(super) fn prepare_commit(layout: &Layout, options: CommitOptions) -> Result<(), JournalError> {
        if !(options.keep_broken_settings || options.key_kept) {
            return Ok(());
        }
        let journal_path = layout.save_journal();
        let Some(bytes) = fsx::read_limited(&journal_path, JOURNAL_LIMIT).map_err(io(layout, &journal_path))? else {
            return Ok(());
        };
        let mut parsed = parse_journal(layout, &journal_path, &bytes)?;
        for (file, state) in parsed.entries {
            match (file, state) {
                (ManagedFile::Settings, Restorable::Inline(Some(before))) if options.keep_broken_settings => {
                    let pending_len = u64::try_from(before.len())
                        .map_err(|_| JournalError::Corrupt(projection::shown(layout, &journal_path)))?;
                    let pending = ManagedFile::Settings.aside_path(layout);
                    // Require the Settings aside slot to be free before marking the
                    // journal or staging, so a locked committed orphan backup is never
                    // overwritten or removed by rollback.
                    if check_aside_dir(layout)? {
                        match std::fs::symlink_metadata(&pending) {
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Ok(meta) if is_regular_file(&meta) => {
                                return Err(JournalError::AsideOccupied { path: projection::shown(layout, &pending) });
                            }
                            Ok(_) => return Err(JournalError::NotAFile { path: projection::shown(layout, &pending) }),
                            Err(error) => return Err(io(layout, &pending)(error)),
                        }
                    }
                    // Record ownership in the journal before writing the pending copy
                    // so restore deletes it if and only if this Save staged it.
                    parsed.journal.pending_broken_len = Some(pending_len);
                    let updated = serde_json::to_vec(&parsed.journal)
                        .map_err(|_| JournalError::Corrupt(projection::shown(layout, &journal_path)))?;
                    fsx::write_atomic(&journal_path, &updated).map_err(io(layout, &journal_path))?;
                    ensure_aside_dir(layout)?;
                    fsx::write_atomic(&pending, &before).map_err(io(layout, &pending))?;
                }
                (ManagedFile::ApiKey, Restorable::AsidePresent(aside)) if options.key_kept => {
                    // The plan keeps api-key.bin; move an oversized file back before
                    // commit so finish_orphans does not delete it.
                    let target = ManagedFile::ApiKey.path(layout);
                    std::fs::rename(&aside, &target).map_err(io(layout, &target))?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Commit point: removes the journal, then runs post-commit `save-aside` cleanup.
    pub(super) fn finish_commit(layout: &Layout) -> Result<(), JournalError> {
        let journal_path = layout.save_journal();
        fsx::remove_if_exists(&journal_path).map_err(io(layout, &journal_path))?;
        if let Err(error) = finish_orphans(layout) {
            tracing::warn!(%error, "post-commit save-aside cleanup did not finish");
        }
        Ok(())
    }

    /// Puts back every recorded file, then removes the journal. `Ok(false)` when
    /// there was no journal.
    pub(super) fn restore(layout: &Layout) -> Result<bool, JournalError> {
        let journal_path = layout.save_journal();
        let Some(bytes) = fsx::read_limited(&journal_path, JOURNAL_LIMIT).map_err(io(layout, &journal_path))? else {
            return Ok(false);
        };
        let parsed = parse_journal(layout, &journal_path, &bytes)?;
        let aside_dir_exists = check_aside_dir(layout)?;
        for (file, state) in parsed.entries {
            let target = file.path(layout);
            match state {
                Restorable::Inline(before) => match before {
                    None => fsx::remove_if_exists(&target).map_err(io(layout, &target))?,
                    Some(bytes) if fsx::matches_bytes(&target, &bytes) => {}
                    Some(bytes) => fsx::write_atomic(&target, &bytes).map_err(io(layout, &target))?,
                },
                Restorable::AsidePresent(aside) => {
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent).map_err(io(layout, parent))?;
                    }
                    std::fs::rename(&aside, &target).map_err(io(layout, &target))?;
                }
                Restorable::AsideAbsent => {}
            }
        }
        // Discard a pending broken-settings copy only when this Save explicitly
        // recorded ownership of it in the journal via `pendingBrokenLen`.
        if let Some(pending_len) = parsed.journal.pending_broken_len
            && aside_dir_exists
        {
            let pending = ManagedFile::Settings.aside_path(layout);
            match std::fs::symlink_metadata(&pending) {
                Ok(meta) if is_regular_file(&meta) && meta.len() == pending_len => {
                    fsx::remove_if_exists(&pending).map_err(io(layout, &pending))?;
                }
                Ok(meta) if !is_regular_file(&meta) => {
                    return Err(JournalError::NotAFile { path: projection::shown(layout, &pending) });
                }
                Ok(_) => return Err(JournalError::Corrupt(projection::shown(layout, &journal_path))),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io(layout, &pending)(error)),
            }
        }
        fsx::remove_if_exists(&journal_path).map_err(io(layout, &journal_path))?;
        remove_aside_temps(layout);
        remove_empty_aside_dir(layout);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::tests::Builder;
    use crate::projection::tests::layout;
    use crate::settings::{Detector, Device, Ocr, Stage, TranslatorOptions};
    use std::collections::BTreeMap;

    /// A runtime whose every call can be told to fail.
    #[derive(Default)]
    struct Fake {
        calls: Vec<String>,
        fail: BTreeMap<String, String>,
        /// Detector each successful start loaded, to prove what really ran.
        running: Option<Detector>,
        started: Vec<(Target, bool)>,
        read_at: Option<(String, Vec<PathBuf>)>,
        read: Vec<Vec<u8>>,
        probe_on_check_alive: Option<PathBuf>,
        probed_exists: Option<bool>,
        cancel_on_check_alive: Option<CancellationToken>,
        overwrite_at: Option<(String, PathBuf, Vec<u8>)>,
        start_count: usize,
        fail_start_at: Option<(usize, bool)>,
        last_stale_gguf: bool,
    }

    impl Fake {
        fn failing(call: &str) -> Self {
            Self { fail: BTreeMap::from([(call.to_owned(), format!("{call} hỏng"))]), ..Self::default() }
        }

        fn call(&mut self, name: String) -> Result<(), RuntimeError> {
            let failure = self.fail.remove(&name);
            if let Some((call, files)) = &self.read_at
                && *call == name
            {
                self.read = files.iter().map(|path| std::fs::read(path).unwrap()).collect();
            }
            if let Some((call, path, bytes)) = &self.overwrite_at
                && *call == name
            {
                std::fs::write(path, bytes).map_err(|error| RuntimeError(Msg::capture(|| error.to_string())))?;
            }
            self.calls.push(name);
            failure.map_or(Ok(()), |message| Err(RuntimeError(Msg::capture(|| message.clone()))))
        }
    }

    impl Runtime for Fake {
        fn stop(&mut self) -> impl Future<Output = Result<(), RuntimeError>> + Send {
            self.running = None;
            std::future::ready(self.call("stop".to_owned()))
        }

        fn start(&mut self, target: &Target, _: &CancellationToken) -> impl Future<Output = Result<(), RuntimeError>> + Send {
            self.last_stale_gguf = false;
            self.start_count += 1;
            self.started.push((target.clone(), target.local().is_some()));
            let detector = target.settings.detector.model;
            let name = format!("start:{}", detector.id());
            if let Some((at, stale)) = self.fail_start_at
                && at == self.start_count
            {
                self.last_stale_gguf = stale;
                self.calls.push(name);
                return std::future::ready(Err(RuntimeError(Msg::capture(|| "start failed".to_owned()))));
            }
            let result = self.call(name);
            if result.is_ok() {
                self.running = Some(detector);
            }
            std::future::ready(result)
        }

        fn verify(&mut self, stage: Verify, _: &Target, _: &CancellationToken) -> impl Future<Output = Result<(), RuntimeError>> + Send {
            std::future::ready(self.call(format!("verify:{stage:?}")))
        }

        fn check_alive(&mut self) -> impl Future<Output = Result<(), RuntimeError>> + Send {
            if let Some(path) = &self.probe_on_check_alive {
                self.probed_exists = Some(path.exists());
            }
            if let Some(token) = &self.cancel_on_check_alive {
                token.cancel();
            }
            std::future::ready(self.call("check_alive".to_owned()))
        }

        fn was_stale_gguf(&self) -> bool {
            self.last_stale_gguf
        }
    }

    fn draft(gguf: &Path, detector: Detector) -> Draft {
        Draft {
            gguf: Some(gguf.to_path_buf()),
            translator: TranslatorOptions::for_model(Device::Auto, 8192),
            detector: Stage { model: detector, device: Device::Auto },
            ocr: Stage { model: Ocr::MangaOcr, device: Device::Auto },
            restoration: true,
            restorer_device: Device::Auto,
            ..Draft::default()
        }
    }

    fn snapshot(layout: &Layout) -> Vec<Option<Vec<u8>>> {
        ManagedFile::ALL.iter().map(|file| std::fs::read(file.path(layout)).ok()).collect()
    }

    fn local_request<'a>(saved: Option<&'a Target>, draft: &'a Draft) -> Request<'a> {
        Request { saved, draft, key: None, consent: None, key_status: KeyStatus::Absent, api_unavailable: None, workers_ready: false, previous_stale: false }
    }

    fn ready_plan(request: Request<'_>) -> Plan {
        match prepare(request, &CancellationToken::new()).unwrap() {
            Prepared::Ready(plan) => plan,
            other => panic!("expected a plan, got {other:?}"),
        }
    }

    fn local_plan(saved: Option<&Target>, draft: &Draft) -> Plan {
        ready_plan(local_request(saved, draft))
    }

    #[test]
    fn a_save_writes_the_restoration_device_the_user_chose() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        for device in [Device::Auto, Device::Cpu, Device::Gpu] {
            let wanted = Draft { restorer_device: device, ..draft(&gguf, Detector::Ctd) };
            assert_eq!(local_plan(None, &wanted).next.settings.restorer_device, device);
        }
    }

    async fn save(layout: &Layout, saved: Option<&Target>, draft: &Draft, runtime: &mut Fake) -> Result<Target, SaveError> {
        let plan = local_plan(saved, draft);
        apply(layout, &plan, runtime, &CancellationToken::new(), |_, _| {}).await.map(|()| plan.next)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn first_save_writes_everything_and_tests_every_stage() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let mut runtime = Fake::default();
        let mut steps = Vec::new();
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |step, state| steps.push((step, state))).await.unwrap();

        assert_eq!(runtime.calls, ["stop", "start:ctd", "verify:Detector", "verify:Ocr", "verify:Translator", "check_alive"]);
        assert!(!steps.iter().any(|(_, state)| matches!(state, StepState::Failed(_))));
        assert_eq!(steps.last(), Some(&(Row::Step(Step::Commit), StepState::Done)));
        assert!(!layout.save_journal().exists());
        let startup = startup(&layout).unwrap();
        assert_eq!(startup.settings.as_ref(), Some(&plan.next().settings));
        assert!(!startup.recovered && !startup.gguf_changed);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_changed_stages_are_tested() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let plan = local_plan(Some(&saved), &draft(&gguf, Detector::PpOcrV6Small));
        assert_eq!(plan.steps(), [Step::Stop, Step::Write, Step::Start, Step::Verify(Verify::Detector), Step::Commit]);
        assert!(matches!(prepare(local_request(Some(&saved), &saved.settings.draft()), &CancellationToken::new()), Ok(Prepared::Nothing)));
    }

    /// A failed detector change must not keep the new detector.
    #[tokio::test(flavor = "current_thread")]
    async fn failure_at_any_step_restores_every_file_and_the_previous_runtime() {
        for call in ["start:ppocrv6-small", "verify:Detector"] {
            let (_folder, layout) = layout();
            let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
            let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
            let before = snapshot(&layout);

            let mut runtime = Fake::failing(call);
            let error = save(&layout, Some(&saved), &draft(&gguf, Detector::PpOcrV6Small), &mut runtime).await.unwrap_err();
            assert_eq!(error.recovery, Recovery::Restarted, "{call}: {error}");
            assert!(error.to_string().contains(&format!("{call} hỏng")), "{error}");
            assert_eq!(snapshot(&layout), before, "{call}: every managed file is back");
            assert_eq!(runtime.running, Some(Detector::Ctd), "{call}: the previous detector runs again");
            assert!(!layout.save_journal().exists());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn broken_install_fails_before_anything_stops() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        std::fs::remove_file(layout.lock("ctd-lock.json")).unwrap();
        let mut runtime = Fake::default();
        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut runtime).await.unwrap_err();
        assert_eq!(error.recovery, Recovery::Untouched);
        assert_eq!(runtime.calls.len(), 0, "the running configuration was not stopped");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_first_save_leaves_no_settings() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let mut runtime = Fake::failing("verify:Translator");
        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut runtime).await.unwrap_err();
        assert_eq!((error.step, error.recovery.clone()), (Step::Verify(Verify::Translator), Recovery::NothingSaved));
        assert_eq!(snapshot(&layout), vec![None; ManagedFile::ALL.len()]);
        assert_eq!(error.summary().get(), "Chưa lưu. Không có gì được ghi; bản nháp vẫn giữ để bạn sửa.");
    }

    /// The list ends with the failed step and how it was undone, never with
    /// steps that did not run.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failure_reports_the_undo_as_its_last_step() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let plan = local_plan(Some(&saved), &draft(&gguf, Detector::PpOcrV6Small));
        let mut steps = Vec::new();
        let mut runtime = Fake::failing("verify:Detector");
        let error = apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |step, state| steps.push((step, state))).await.unwrap_err();
        let tail: Vec<_> = steps.iter().rev().take(3).rev().cloned().collect();
        assert!(matches!(&tail[..], [(Row::Step(Step::Verify(Verify::Detector)), StepState::Failed(_)), (Row::Restore(true), StepState::Active), (Row::Restore(true), StepState::Done)]), "{tail:?}");
        assert!(!steps.iter().any(|(row, _)| *row == Row::Step(Step::Commit)), "Commit never ran");
        assert_eq!(error.summary().get(), "Chưa lưu. Đã khôi phục cấu hình cũ, app đang chạy như trước; bản nháp vẫn giữ để bạn sửa.");

        let (_folder, layout) = self::layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        let mut steps = Vec::new();
        apply(&layout, &plan, &mut Fake::failing("start:ctd"), &CancellationToken::new(), |step, state| steps.push((step, state))).await.unwrap_err();
        assert_eq!(steps.last(), Some(&(Row::Restore(false), StepState::Done)), "a first Save is undone, not restored");
        assert_eq!(Row::Restore(false).label(), "Hoàn tác thay đổi");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_rolls_back() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let before = snapshot(&layout);
        let plan = local_plan(Some(&saved), &draft(&gguf, Detector::PpOcrV6Small));
        let cancel = CancellationToken::new();
        let mut runtime = Fake::default();
        let error = apply(&layout, &plan, &mut runtime, &cancel, |step, _| {
            if step == Row::Step(Step::Start) {
                cancel.cancel();
            }
        })
        .await
        .unwrap_err();
        assert_eq!(error.step, Step::Verify(Verify::Detector));
        assert_eq!(snapshot(&layout), before);
        assert_eq!(runtime.running, Some(Detector::Ctd));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interrupted_save_is_rolled_back_on_next_start() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let before = snapshot(&layout);

        // Simulate a crash right after the new files were written.
        let plan = local_plan(Some(&saved), &draft(&gguf, Detector::PpOcrV6Small));
        write(&layout, &plan, &projection::render(&layout, &plan.next().settings).unwrap()).unwrap();
        assert_ne!(snapshot(&layout), before);

        let startup = startup(&layout).unwrap();
        assert!(startup.recovered);
        assert_eq!(startup.settings, Some(saved.settings));
        assert_eq!(snapshot(&layout), before);
    }

    /// After a rollback that could not restore the files, a second Save must not
    /// replace the journal that still holds the original configuration.
    #[tokio::test(flavor = "current_thread")]
    async fn a_left_over_journal_is_restored_before_the_next_save() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let original = snapshot(&layout);
        // A Save that wrote its files and then lost its rollback.
        let half = local_plan(Some(&saved), &draft(&gguf, Detector::PpOcrV6Small));
        write(&layout, &half, &projection::render(&layout, &half.next().settings).unwrap()).unwrap();

        let mut runtime = Fake::failing("verify:Ocr");
        let mut other = draft(&gguf, Detector::Ctd);
        other.ocr.model = Ocr::NarR16;
        let error = save(&layout, Some(&saved), &other, &mut runtime).await.unwrap_err();
        assert_eq!(error.recovery, Recovery::Restarted);
        assert_eq!(snapshot(&layout), original, "the configuration before both Saves is back");
    }

    #[test]
    fn corrupt_journal_is_kept_and_reported() {
        let (_folder, layout) = layout();
        fsx::write_atomic(&layout.save_journal(), b"{\"schemaVersion\":1,\"files\":[{\"file\":\"../../evil\",\"before\":null}]}").unwrap();
        assert!(matches!(startup(&layout), Err(StartupError::Journal(JournalError::Corrupt(_)))));
        assert!(layout.save_journal().exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replaced_gguf_is_detected_and_hashed_again() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let mut other = Builder::llama(8192).string("general.name", "Another model with a longer name").bytes();
        other.extend_from_slice(&[0; 32]);
        std::fs::write(&gguf, other).unwrap();

        assert!(startup(&layout).unwrap().gguf_changed);
        let plan = local_plan(Some(&saved), &saved.settings.draft());
        assert!(plan.changes().contains(Change::Gguf));
        assert_ne!(plan.next().local().unwrap().gguf.sha256, saved.local().unwrap().gguf.sha256);
        assert_eq!(plan.steps(), [Step::Stop, Step::Write, Step::Start, Step::Verify(Verify::Translator), Step::Commit]);
    }

    #[test]
    fn context_beyond_the_model_is_a_field_issue() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(4096).write(layout.root(), "model.gguf");
        let mut wide = draft(&gguf, Detector::Ctd);
        wide.translator = TranslatorOptions::default();
        match prepare(local_request(None, &wide), &CancellationToken::new()) {
            Err(PrepareError::Draft(issues)) => assert_eq!(issues.first().map(|i| i.field), Some(Field::ContextSize)),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unreadable_settings_are_backed_up_before_replacement() {
        let (_folder, layout) = layout();
        fsx::write_atomic(&layout.settings(), b"not json").unwrap();
        assert!(settings::load(&layout).is_err());
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        assert_eq!(std::fs::read(layout.runtime().join("settings.broken.json")).unwrap(), b"not json");
    }

    const HTTPS: &str = "https://api.openai.com/v1/chat/completions";
    const OTHER_HTTPS: &str = "https://api.deepseek.com/chat/completions";
    const LOOPBACK: &str = "http://127.0.0.1:11434/v1/chat/completions";
    #[cfg(windows)]
    const SENTINEL: &str = "sk-test-SENTINEL-0123456789";

    fn api_draft() -> Draft {
        Draft {
            mode: Mode::Api,
            api: ApiDraft { model: "provider/model".into(), key: KeyIntent::Replace, ..ApiDraft::default() },
            ..Draft::default()
        }
    }

    fn saved_draft(saved: &Target) -> Draft {
        draft_of(Some(&saved.settings), saved.api.as_ref())
    }

    fn api_request<'a>(saved: Option<&'a Target>, draft: &'a Draft, key: Option<&str>, consent: Option<&'a str>, key_saved: bool) -> Request<'a> {
        Request {
            saved,
            draft,
            key: key.map(|key| ApiKey::new(key).unwrap()),
            consent,
            key_status: if key_saved { KeyStatus::Present } else { KeyStatus::Absent },
            api_unavailable: None,
            workers_ready: false,
            previous_stale: false,
        }
    }

    fn light_api_request<'a>(saved: Option<&'a Target>, draft: &'a Draft, key: Option<&str>, consent: Option<&'a str>, key_saved: bool) -> Request<'a> {
        Request { workers_ready: true, ..api_request(saved, draft, key, consent, key_saved) }
    }

    #[cfg(windows)]
    async fn saved_api(layout: &Layout, previous: Option<&Target>) -> Target {
        let mut draft = api_draft();
        if let Some(previous) = previous {
            // As in the window: the hidden Local tab still shows the saved model.
            let saved = saved_draft(previous);
            draft.detector = previous.settings.detector;
            draft.gguf = saved.gguf;
            draft.translator = saved.translator;
        }
        let plan = ready_plan(api_request(previous, &draft, Some(SENTINEL), Some(HTTPS), false));
        apply(layout, &plan, &mut Fake::default(), &CancellationToken::new(), |_, _| {}).await.unwrap();
        plan.next
    }

    /// A saved connection is enough for preparation checks that deliberately do not decrypt the key.
    fn consented_https(layout: &Layout) -> Target {
        let config_id = api_config::new_config_id();
        Target {
            settings: Settings { translator: None, ..settings::tests::sample(&layout.root().join("unused.gguf")) },
            api: Some(ApiState {
                schema_version: api_config::STATE_VERSION,
                enabled: true,
                consented_config_id: Some(config_id.clone()),
                connection: ApiConfig {
                    url: HTTPS.into(),
                    model: "provider/model".into(),
                    format: api_config::JsonFormat::Text,
                    max_tokens: 2048,
                    temperature: Some(0.25),
                    daily_cap: None,
                    config_id,
                },
            }),
        }
    }

    fn assert_issue(result: Result<Prepared, PrepareError>, field: Field) {
        match result {
            Err(PrepareError::Draft(issues)) => assert!(issues.iter().any(|issue| issue.field == field), "{issues:?}"),
            other => panic!("expected an issue for {field:?}, got {other:?}"),
        }
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn first_api_save_persists_consent_and_key_without_a_gguf() {
        let (_folder, layout) = layout();
        let mut draft = api_draft();
        draft.gguf = Some(layout.root().join("nonexistent.gguf"));
        draft.translator.context_size = 0;
        let plan = ready_plan(api_request(None, &draft, Some(SENTINEL), Some(HTTPS), false));
        assert!(plan.steps().contains(&Step::Verify(Verify::Translator)));
        assert!(!plan.changes().contains(Change::Gguf));
        assert!(!plan.changes().contains(Change::ContextSize));

        let mut runtime = Fake::default();
        apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert_eq!(runtime.started, [(plan.next().clone(), false)]);
        assert!(runtime.calls.iter().any(|call| call == "verify:Translator"));
        let settings: serde_json::Value = serde_json::from_slice(&std::fs::read(layout.settings()).unwrap()).unwrap();
        assert!(settings.get("translator").is_none());

        let startup = startup(&layout).unwrap();
        assert!(!startup.gguf_changed);
        assert_eq!(startup.settings.as_ref(), Some(&plan.next().settings));
        assert_eq!(startup.api, plan.next().api);
        let api = startup.api.unwrap();
        assert!(api.enabled && api.consented());
        assert_eq!(api.consented_config_id.as_deref(), Some(api.connection.config_id.as_str()));
        assert_eq!((api.connection.max_tokens, api.connection.temperature), (api_config::API_MAX_TOKENS_DEFAULT, None));
        let ApiUrl::Https(address) = api.check().unwrap() else { panic!("expected HTTPS") };
        let key = api_key::load(&layout.runtime(), &address).unwrap().unwrap();
        assert_eq!(key.expose(), SENTINEL);
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn missing_or_mismatched_consent_leaves_every_file_untouched() {
        let (_folder, layout) = layout();
        let saved = saved_api(&layout, None).await;
        let before = snapshot(&layout);
        let mut draft = saved_draft(&saved);
        draft.api.url = " https://API.DEEPSEEK.COM/chat/completions ".into();
        draft.api.key = KeyIntent::Replace;
        for consent in [None, Some(HTTPS), Some(draft.api.url.as_str())] {
            let request = api_request(Some(&saved), &draft, Some(SENTINEL), consent, true);
            let prepared = prepare(request, &CancellationToken::new()).unwrap();
            let Prepared::NeedsConsent(ask) = prepared else { panic!("expected consent, got {prepared:?}") };
            assert_eq!(ask, ConsentAsk { url: OTHER_HTTPS.into(), host: "api.deepseek.com".into(), loopback: false });
            assert_eq!(snapshot(&layout), before);
            assert!(!layout.save_journal().exists());
        }
    }

    #[test]
    fn cap_and_model_changes_keep_consent_and_verify_only_for_model() {
        let (_folder, layout) = layout();
        let saved = consented_https(&layout);
        let connection = &saved.api.as_ref().unwrap().connection;
        let mut draft = saved_draft(&saved);
        // A different spelling of the same address is no change.
        draft.api.url = " https://API.OPENAI.COM/v1/chat/completions ".into();
        let request = api_request(Some(&saved), &draft, None, None, true);
        assert!(matches!(prepare(request, &CancellationToken::new()), Ok(Prepared::Nothing)));
        draft.api.daily_cap = Some(1234);
        let cap = ready_plan(api_request(Some(&saved), &draft, None, None, true));
        assert_eq!(cap.changes(), Changes::default().with(Change::ApiCap));
        assert!(!cap.steps().contains(&Step::Verify(Verify::Translator)));
        assert_eq!(cap.key, KeyWrite::Keep);
        let api = cap.next().api.as_ref().unwrap();
        assert!(api.consented());
        assert_eq!(api.connection, ApiConfig { daily_cap: Some(1234), ..connection.clone() });

        draft.api.daily_cap = None;
        draft.api.model = "another/model".into();
        let model = ready_plan(api_request(Some(&saved), &draft, None, None, true));
        assert_eq!(model.changes(), Changes::default().with(Change::ApiModel));
        assert!(model.steps().contains(&Step::Verify(Verify::Translator)));
        assert_eq!(model.key, KeyWrite::Keep);
        let api = model.next().api.as_ref().unwrap();
        assert!(api.consented());
        assert_eq!(api.connection.config_id, connection.config_id);
        assert_eq!(api.connection.format, api_config::JsonFormat::JsonSchema);
        assert_eq!((api.connection.max_tokens, api.connection.temperature), (2048, Some(0.25)));

        let mut tokens_draft = saved_draft(&saved);
        assert_eq!(tokens_draft.api.max_tokens, 2048);
        tokens_draft.api.max_tokens = 12000;
        let tokens_plan = ready_plan(api_request(Some(&saved), &tokens_draft, None, None, true));
        assert_eq!(tokens_plan.changes(), Changes::default().with(Change::ApiMaxTokens));
        assert!(tokens_plan.steps().contains(&Step::Verify(Verify::Translator)));
        let api = tokens_plan.next().api.as_ref().unwrap();
        assert!(api.consented());
        assert_eq!(api.connection.max_tokens, 12000);
        assert_eq!(saved_draft(tokens_plan.next()).api.max_tokens, 12000);
    }

    #[test]
    fn hosted_api_requires_a_key_for_the_exact_address() {
        let (_folder, layout) = layout();
        let saved = consented_https(&layout);
        let mut draft = saved_draft(&saved);
        // Forget is not here: in API mode it turns the API off (its own test).
        for (intent, key_saved) in [(KeyIntent::Keep, false), (KeyIntent::Replace, true)] {
            draft.api.key = intent;
            let request = api_request(Some(&saved), &draft, None, None, key_saved);
            assert_issue(prepare(request, &CancellationToken::new()), Field::ApiKey);
        }
        draft.api.key = KeyIntent::Keep;
        draft.api.url = OTHER_HTTPS.into();
        let request = api_request(Some(&saved), &draft, None, Some(OTHER_HTTPS), true);
        assert_issue(prepare(request, &CancellationToken::new()), Field::ApiKey);
    }

    #[cfg(windows)]
    #[test]
    fn address_or_key_replacement_requires_consent_and_a_new_id() {
        let (_folder, layout) = layout();
        let saved = consented_https(&layout);
        let old = &saved.api.as_ref().unwrap().connection;
        for canonical in [HTTPS, OTHER_HTTPS] {
            let mut draft = saved_draft(&saved);
            draft.api.url = canonical.into();
            draft.api.provider = Provider::Custom;
            draft.api.key = KeyIntent::Replace;
            let unapproved = api_request(Some(&saved), &draft, Some(SENTINEL), None, true);
            assert!(matches!(
                prepare(unapproved, &CancellationToken::new()),
                Ok(Prepared::NeedsConsent(ask)) if ask.url == canonical
            ));
            let plan = ready_plan(api_request(Some(&saved), &draft, Some(SENTINEL), Some(canonical), true));
            let api = plan.next().api.as_ref().unwrap();
            assert!(api.consented());
            assert_ne!(api.connection.config_id, old.config_id);
            assert_eq!(api.connection.url, canonical);
            assert_eq!((api.connection.max_tokens, api.connection.temperature), (old.max_tokens, None));
            assert_eq!(api.connection.format, if canonical == HTTPS { old.format } else { api_config::JsonFormat::JsonObject });
            assert!(plan.changes().contains(Change::ApiKey));
            assert!(plan.steps().contains(&Step::Verify(Verify::Translator)));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn moving_to_loopback_removes_a_saved_key_and_refuses_replacement() {
        let (_folder, layout) = layout();
        let saved = consented_https(&layout);
        let file = ManagedFile::ApiKey.path(&layout);
        fsx::write_atomic(&file, b"opaque previous block").unwrap();
        let mut draft = saved_draft(&saved);
        draft.api.url = LOOPBACK.into();
        draft.api.provider = Provider::Ollama;
        draft.api.key = KeyIntent::Replace;
        let request = api_request(Some(&saved), &draft, Some("test-key"), Some(LOOPBACK), true);
        assert_issue(prepare(request, &CancellationToken::new()), Field::ApiKey);
        for intent in [KeyIntent::Keep, KeyIntent::Forget] {
            draft.api.key = intent;
            let plan = ready_plan(api_request(Some(&saved), &draft, None, Some(LOOPBACK), true));
            assert_eq!(plan.key, KeyWrite::Remove);
            assert_eq!(plan.next().api.as_ref().unwrap().connection.format, api_config::JsonFormat::JsonObject);
            apply(&layout, &plan, &mut Fake::default(), &CancellationToken::new(), |_, _| {}).await.unwrap();
            assert!(!file.exists());
            fsx::write_atomic(&file, b"opaque previous block").unwrap();
        }
    }

    #[test]
    fn invalid_fields_are_reported_before_consent() {
        let mut draft = api_draft();
        draft.api.url = LOOPBACK.into();
        draft.api.key = KeyIntent::Keep;
        draft.detector = Stage { model: Detector::Ctd, device: Device::Gpu };
        let request = api_request(None, &draft, None, None, false);
        assert_issue(prepare(request, &CancellationToken::new()), Field::DetectorDevice);
        draft.detector.device = Device::Auto;
        let request = api_request(None, &draft, None, None, false);
        assert!(matches!(
            prepare(request, &CancellationToken::new()),
            Ok(Prepared::NeedsConsent(ask)) if ask.url == LOOPBACK && ask.host == "127.0.0.1" && ask.loopback
        ));
    }

    #[cfg(windows)]
    fn replace_connection(saved: &Target) -> Plan {
        let mut draft = saved_draft(saved);
        draft.api.url = OTHER_HTTPS.into();
        draft.api.provider = Provider::DeepSeek;
        draft.api.key = KeyIntent::Replace;
        draft.detector.model = Detector::Ctd;
        draft.ocr.model = Ocr::CharSpotSmall;
        draft.restoration = false;
        ready_plan(api_request(Some(saved), &draft, Some("new-key"), Some(OTHER_HTTPS), true))
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn api_save_runtime_failures_restore_all_files_and_restart_the_previous_target() {
        for (call, step) in [
            ("stop", Step::Stop),
            ("start:ctd", Step::Start),
            ("verify:Detector", Step::Verify(Verify::Detector)),
            ("verify:Ocr", Step::Verify(Verify::Ocr)),
            ("verify:Translator", Step::Verify(Verify::Translator)),
        ] {
            let (_folder, layout) = layout();
            let saved = saved_api(&layout, None).await;
            let before = snapshot(&layout);
            assert_eq!(before.iter().flatten().count(), 6);
            let plan = replace_connection(&saved);
            let mut runtime = Fake::failing(call);
            let error = apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap_err();
            assert_eq!(error.step, step);
            assert_eq!(error.recovery, Recovery::Restarted);
            assert_eq!(snapshot(&layout), before, "{call} changed a managed file");
            assert_eq!(runtime.started.last(), Some(&(saved, false)));
            assert!(!layout.save_journal().exists());
        }
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn key_write_failure_after_writing_api_state_rolls_back_every_file() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ_WRITE: u32 = 3;

        let (_folder, layout) = layout();
        let saved = saved_api(&layout, None).await;
        let before = snapshot(&layout);
        let plan = replace_connection(&saved);
        // The journal can read the old block. Replacing it needs delete sharing.
        let key = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ_WRITE)
            .open(ManagedFile::ApiKey.path(&layout)).unwrap();
        let mut observed_api = None;
        let mut runtime = Fake::default();
        let error = apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |row, state| {
            if row == Row::Step(Step::Write) && matches!(state, StepState::Failed(_)) {
                observed_api = api_config::load(&layout.runtime()).unwrap();
            }
        }).await.unwrap_err();
        drop(key);
        assert_eq!(observed_api.as_ref(), plan.next().api.as_ref(), "API state was written before the key write failed");
        assert_eq!(error.step, Step::Write);
        assert_eq!(error.recovery, Recovery::Restarted);
        assert_eq!(snapshot(&layout), before);
        assert_eq!(runtime.started, [(saved, false)]);
        assert!(!layout.save_journal().exists());
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn startup_restores_api_state_and_key_after_a_crash_during_save() {
        let (_folder, layout) = layout();
        let saved = saved_api(&layout, None).await;
        let before = snapshot(&layout);
        let plan = replace_connection(&saved);
        let rendered = projection::render(&layout, &plan.next().settings).unwrap();
        write(&layout, &plan, &rendered).unwrap();
        let written = snapshot(&layout);
        assert_ne!(written[4], before[4]);
        assert_ne!(written[5], before[5]);
        assert!(layout.save_journal().exists());

        let startup = startup(&layout).unwrap();
        assert!(startup.recovered);
        assert_eq!(startup.api, saved.api);
        assert_eq!(startup.settings, Some(saved.settings));
        assert_eq!(snapshot(&layout), before);
        assert!(!layout.save_journal().exists());
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn returning_to_local_clears_consent_and_only_forget_removes_the_key() {
        for intent in [KeyIntent::Keep, KeyIntent::Forget] {
            let (_folder, layout) = layout();
            let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
            let local = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
            let saved = saved_api(&layout, Some(&local)).await;
            assert_eq!(local.settings.translator, saved.settings.translator);
            let file = ManagedFile::ApiKey.path(&layout);
            let before = std::fs::read(&file).unwrap();
            let mut draft = saved_draft(&saved);
            draft.mode = Mode::Local;
            draft.api.key = intent;
            // Edits left in the hidden API tab, even invalid ones, hold the Save;
            // they are never dropped in silence.
            draft.api.url = "ignored".into();
            draft.api.model.clear();
            draft.api.daily_cap = Some(0);
            draft.api.provider = Provider::Ollama;
            let refused = prepare(api_request(Some(&saved), &draft, None, None, true), &CancellationToken::new());
            assert!(matches!(&refused, Err(PrepareError::Draft(issues)) if issues.iter().all(|issue| issue.field == Field::Mode)), "{refused:?}");
            // Put back as saved, the switch goes through.
            draft.api = ApiDraft { key: intent, ..saved_draft(&saved).api };
            let plan = ready_plan(api_request(Some(&saved), &draft, None, None, true));
            assert!(!plan.changes().contains(Change::ApiUrl));
            assert!(!plan.changes().contains(Change::ApiModel));
            assert!(!plan.changes().contains(Change::ApiCap));
            // Switching from saved HTTPS API to Local with only Forget uses the key-only plan without stopping or starting workers.
            if intent == KeyIntent::Forget {
                assert_eq!(plan.steps(), [Step::Write, Step::Commit]);
            } else {
                assert!(plan.steps().contains(&Step::Verify(Verify::Translator)));
            }

            let mut runtime = Fake::default();
            apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
            if intent == KeyIntent::Forget {
                assert_eq!(runtime.started.len(), 0, "no worker was started");
            } else {
                assert_eq!(runtime.started, [(plan.next().clone(), true)]);
            }
            let api = api_config::load(&layout.runtime()).unwrap().unwrap();
            assert!(!api.enabled);
            assert_eq!(api.consented_config_id, None);
            assert_eq!(api.connection, saved.api.unwrap().connection);
            if intent == KeyIntent::Forget {
                assert!(!file.exists());
            } else {
                assert_eq!(std::fs::read(&file).unwrap(), before);
                let mut reenable = saved_draft(plan.next());
                reenable.mode = Mode::Api;
                let request = api_request(Some(plan.next()), &reenable, None, None, true);
                assert!(matches!(prepare(request, &CancellationToken::new()), Ok(Prepared::NeedsConsent(ask)) if ask.url == HTTPS));
            }
        }
    }

    #[test]
    fn local_mode_refuses_key_replacement() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let mut draft = draft(&gguf, Detector::Ctd);
        draft.api.key = KeyIntent::Replace;
        let request = api_request(None, &draft, Some("test-key"), None, false);
        assert_issue(prepare(request, &CancellationToken::new()), Field::ApiKey);
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn journal_config_and_debug_never_hold_plaintext_keys() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let (_folder, layout) = layout();
        let saved = saved_api(&layout, None).await;
        let mut draft = saved_draft(&saved);
        draft.api.key = KeyIntent::Replace;
        let plan = ready_plan(api_request(Some(&saved), &draft, Some(SENTINEL), Some(HTTPS), true));
        let file_paths = vec![layout.save_journal(), ManagedFile::ApiState.path(&layout), layout.settings()];
        let mut runtime = Fake { read_at: Some(("verify:Translator".into(), file_paths)), ..Fake::default() };
        apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert_eq!(runtime.read.len(), 3);
        let no_plaintext = |bytes: &[u8]| !bytes.windows(SENTINEL.len()).any(|part| part == SENTINEL.as_bytes());
        assert!(runtime.read.iter().all(|bytes| no_plaintext(bytes)));
        assert!(no_plaintext(format!("{plan:?}").as_bytes()));

        let journal: serde_json::Value = serde_json::from_slice(&runtime.read[0]).unwrap();
        let key_entry = journal["files"].as_array().unwrap().iter().find(|entry| entry["file"] == "api-key.bin").unwrap();
        let old_block = BASE64.decode(key_entry["before"].as_str().unwrap()).unwrap();
        assert!(no_plaintext(&old_block));
    }

    #[test]
    fn a_journal_must_list_exactly_its_files_once() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let entry = |file: ManagedFile| serde_json::json!({ "file": file, "before": BASE64.encode(b"x") });
        let legacy = [ManagedFile::Settings, ManagedFile::DetectorSelection, ManagedFile::OcrSelection, ManagedFile::ModelAssets];
        let cases = [
            // Version 2 without api.json: restoring it would leave a new address in place.
            (2, ManagedFile::ALL.iter().copied().filter(|file| *file != ManagedFile::ApiState).map(entry).collect::<Vec<_>>()),
            (2, ManagedFile::ALL.iter().copied().chain([ManagedFile::Settings]).map(entry).collect()),
            (1, ManagedFile::ALL.iter().copied().map(entry).collect()),
            (1, legacy.iter().copied().take(3).map(entry).collect()),
            (4, ManagedFile::ALL.iter().copied().map(entry).collect()),
        ];
        for (version, files) in cases {
            let (_folder, layout) = layout();
            fsx::write_atomic(&layout.settings(), b"current").unwrap();
            let journal = serde_json::json!({ "schemaVersion": version, "files": files });
            fsx::write_atomic(&layout.save_journal(), &serde_json::to_vec(&journal).unwrap()).unwrap();
            assert!(matches!(startup(&layout), Err(StartupError::Journal(JournalError::Corrupt(_)))), "version {version}: {journal}");
            assert!(layout.save_journal().exists());
            assert_eq!(std::fs::read(layout.settings()).unwrap(), b"current", "nothing restored from a refused journal");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_a_key_that_is_not_saved_is_no_change() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let mut forget = saved_draft(&saved);
        forget.api.key = KeyIntent::Forget;
        let request = |key_saved| Request { saved: Some(&saved), draft: &forget, key: None, consent: None, key_status: if key_saved { KeyStatus::Present } else { KeyStatus::Absent }, api_unavailable: None, workers_ready: false, previous_stale: false };
        assert!(matches!(prepare(request(false), &CancellationToken::new()).unwrap(), Prepared::Nothing));
        assert!(matches!(prepare(request(true), &CancellationToken::new()).unwrap(), Prepared::Ready(plan) if plan.key == KeyWrite::Remove));
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_the_key_in_api_mode_turns_the_api_off_without_a_request() {
        let (_folder, layout) = layout();
        let saved = saved_api(&layout, None).await;
        assert!(saved.api_mode() && saved.settings.translator.is_none());
        let mut forget = saved_draft(&saved);
        forget.api.key = KeyIntent::Forget;
        let request = Request { saved: Some(&saved), draft: &forget, key: None, consent: None, key_status: KeyStatus::Present, api_unavailable: None, workers_ready: false, previous_stale: false };
        let Prepared::Ready(plan) = prepare(request, &CancellationToken::new()).unwrap() else { panic!("a plan") };
        assert_eq!(plan.steps(), [Step::Write, Step::Commit], "no translator left: nothing to stop, start, or test");
        let mut runtime = Fake::default();
        apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert_eq!(runtime.calls.len(), 0, "the runtime was not touched");
        assert!(!ManagedFile::ApiKey.path(&layout).exists());
        let api = api_config::load(&layout.runtime()).unwrap().unwrap();
        assert!(!api.enabled && api.consented_config_id.is_none());
        assert_eq!(draft_of(Some(&plan.next().settings), Some(&api)).mode, Mode::Local);
    }

    #[test]
    fn old_journal_restores_only_its_four_files() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let (_folder, layout) = layout();
        let files = [ManagedFile::Settings, ManagedFile::DetectorSelection, ManagedFile::OcrSelection, ManagedFile::ModelAssets];
        let entries: Vec<_> = files.iter().map(|file| {
            fsx::write_atomic(&file.path(&layout), b"interrupted").unwrap();
            serde_json::json!({ "file": file, "before": BASE64.encode(b"original") })
        }).collect();
        let journal = serde_json::json!({ "schemaVersion": 1, "files": entries });
        fsx::write_atomic(&layout.save_journal(), &serde_json::to_vec(&journal).unwrap()).unwrap();
        let api_path = ManagedFile::ApiState.path(&layout);
        let key_path = ManagedFile::ApiKey.path(&layout);
        fsx::write_atomic(&api_path, b"existing API state").unwrap();
        fsx::write_atomic(&key_path, b"existing opaque block").unwrap();

        assert!(journal::restore(&layout).unwrap());
        for file in files {
            assert_eq!(std::fs::read(file.path(&layout)).unwrap(), b"original");
        }
        assert_eq!(std::fs::read(api_path).unwrap(), b"existing API state");
        assert_eq!(std::fs::read(key_path).unwrap(), b"existing opaque block");
    }

    #[test]
    fn startup_reports_invalid_api_state_and_keeps_its_bytes() {
        let (_folder, layout) = layout();
        let file = ManagedFile::ApiState.path(&layout);
        fsx::write_atomic(&file, b"invalid API JSON").unwrap();
        let startup = startup(&layout).unwrap();
        assert!(startup.api.is_none());
        assert!(startup.api_problem.is_some());
        assert_eq!(std::fs::read(file).unwrap(), b"invalid API JSON");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn light_save_skips_worker_restart_for_api_only_changes() {
        let (_folder, layout) = layout();
        let saved = consented_https(&layout);

        let mut cap_draft = saved_draft(&saved);
        cap_draft.api.daily_cap = Some(5000);
        let cap_plan = ready_plan(light_api_request(Some(&saved), &cap_draft, None, None, true));
        assert_eq!(cap_plan.steps(), [Step::Write, Step::Commit]);
        let mut runtime = Fake::default();
        apply(&layout, &cap_plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert_eq!(runtime.calls.len(), 0, "cap-only Save must not stop, start, or verify workers: {:?}", runtime.calls);

        let mut model_draft = saved_draft(&saved);
        model_draft.api.model = "another/model".into();
        let model_plan = ready_plan(light_api_request(Some(&saved), &model_draft, None, None, true));
        assert_eq!(model_plan.steps(), [Step::Write, Step::Verify(Verify::Translator), Step::Commit]);
        let mut runtime = Fake::default();
        apply(&layout, &model_plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert_eq!(runtime.calls, ["verify:Translator"]);

        let mut tokens_draft = saved_draft(&saved);
        tokens_draft.api.max_tokens = 12000;
        let tokens_plan = ready_plan(light_api_request(Some(&saved), &tokens_draft, None, None, true));
        assert_eq!(tokens_plan.steps(), [Step::Write, Step::Verify(Verify::Translator), Step::Commit]);
        let mut runtime = Fake::default();
        apply(&layout, &tokens_plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert_eq!(runtime.calls, ["verify:Translator"]);
    }

    #[test]
    fn api_only_change_without_running_workers_uses_full_save_steps() {
        let (_folder, layout) = layout();
        let saved = consented_https(&layout);

        let mut cap_draft = saved_draft(&saved);
        cap_draft.api.daily_cap = Some(5000);
        let cap_plan = ready_plan(api_request(Some(&saved), &cap_draft, None, None, true));
        assert_eq!(cap_plan.steps(), [Step::Stop, Step::Write, Step::Start, Step::Commit]);

        let mut model_draft = saved_draft(&saved);
        model_draft.api.model = "another/model".into();
        let model_plan = ready_plan(api_request(Some(&saved), &model_draft, None, None, true));
        assert_eq!(model_plan.steps(), [Step::Stop, Step::Write, Step::Start, Step::Verify(Verify::Translator), Step::Commit]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn non_api_changes_and_mode_switches_keep_full_save_steps() {
        let (_folder, layout) = layout();
        let saved = consented_https(&layout);

        // Detector change while in API mode -> full steps even when workers are ready.
        let mut detector_draft = saved_draft(&saved);
        // A detector other than the saved one, whichever that is.
        detector_draft.detector.model = if detector_draft.detector.model == Detector::Ctd { Detector::PpOcrV6Small } else { Detector::Ctd };
        let detector_plan = ready_plan(light_api_request(Some(&saved), &detector_draft, None, None, true));
        assert_eq!(detector_plan.steps(), [Step::Stop, Step::Write, Step::Start, Step::Verify(Verify::Detector), Step::Commit]);

        // First API Save (no previous) -> full steps.
        let mut first_draft = api_draft();
        first_draft.api.url = LOOPBACK.into();
        first_draft.api.provider = Provider::Ollama;
        first_draft.api.key = KeyIntent::Keep;
        let first_plan = ready_plan(light_api_request(None, &first_draft, None, Some(LOOPBACK), false));
        assert_eq!(
            first_plan.steps(),
            [Step::Stop, Step::Write, Step::Start, Step::Verify(Verify::Detector), Step::Verify(Verify::Ocr), Step::Verify(Verify::Translator), Step::Commit]
        );

        // Local -> API -> full steps.
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let local = save(&layout, None, &draft(&gguf, Detector::PpOcrV6Small), &mut Fake::default()).await.unwrap();
        let mut to_api = saved_draft(&local);
        to_api.mode = Mode::Api;
        to_api.api.url = LOOPBACK.into();
        to_api.api.provider = Provider::Ollama;
        to_api.api.model = "qwen3:8b".into();
        to_api.api.key = KeyIntent::Keep;
        let to_api_plan = ready_plan(light_api_request(Some(&local), &to_api, None, Some(LOOPBACK), false));
        assert_eq!(to_api_plan.steps(), [Step::Stop, Step::Write, Step::Start, Step::Verify(Verify::Translator), Step::Commit]);
        apply(&layout, &to_api_plan, &mut Fake::default(), &CancellationToken::new(), |_, _| {}).await.unwrap();

        // API -> Local -> full steps.
        let api_target = to_api_plan.next().clone();
        let mut to_local = saved_draft(&api_target);
        to_local.mode = Mode::Local;
        let to_local_plan = ready_plan(light_api_request(Some(&api_target), &to_local, None, None, false));
        assert_eq!(to_local_plan.steps(), [Step::Stop, Step::Write, Step::Start, Step::Verify(Verify::Translator), Step::Commit]);
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn light_save_verify_failure_restores_files_without_stopping_or_starting_workers() {
        let (_folder, layout) = layout();
        let saved = saved_api(&layout, None).await;
        let before = snapshot(&layout);
        let api_before = std::fs::read(ManagedFile::ApiState.path(&layout)).unwrap();
        let key_before = std::fs::read(ManagedFile::ApiKey.path(&layout)).unwrap();

        let mut draft = saved_draft(&saved);
        draft.api.url = OTHER_HTTPS.into();
        draft.api.provider = Provider::DeepSeek;
        draft.api.key = KeyIntent::Replace;
        let plan = ready_plan(light_api_request(Some(&saved), &draft, Some("sk-replacement-key"), Some(OTHER_HTTPS), true));
        assert_eq!(plan.steps(), [Step::Write, Step::Verify(Verify::Translator), Step::Commit]);

        let mut rows = Vec::new();
        let mut runtime = Fake::failing("verify:Translator");
        let error = apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |row, state| rows.push((row, state))).await.unwrap_err();
        assert_eq!(error.step, Step::Verify(Verify::Translator));
        assert_eq!(error.recovery, Recovery::Restarted);
        assert_eq!(rows.last(), Some(&(Row::Restore(false), StepState::Done)), "light rollback undoes files without reloading workers");
        assert_eq!(runtime.calls, ["verify:Translator"]);
        assert_eq!(runtime.started.len(), 0, "no worker was started");
        assert_eq!(snapshot(&layout), before);
        assert_eq!(std::fs::read(ManagedFile::ApiState.path(&layout)).unwrap(), api_before);
        assert_eq!(std::fs::read(ManagedFile::ApiKey.path(&layout)).unwrap(), key_before);
        assert!(!layout.save_journal().exists());
    }

    fn oversized_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| b'A' + u8::try_from(i % 26).unwrap()).collect()
    }

    fn aside_is_gone_or_empty(layout: &Layout) -> bool {
        let aside = layout.save_aside();
        !aside.exists() || std::fs::read_dir(&aside).unwrap().next().is_none()
    }

    // prepare_api drops standby translator so Plan::steps() does not schedule Start or Verify(Translator).
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_https_key_with_deleted_standby_gguf_deletes_key_without_starting() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let local = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let saved = saved_api(&layout, Some(&local)).await;
        std::fs::remove_file(&gguf).unwrap();

        let mut forget = saved_draft(&saved);
        forget.api.key = KeyIntent::Forget;
        let request = Request { saved: Some(&saved), draft: &forget, key: None, consent: None, key_status: KeyStatus::Present, api_unavailable: None, workers_ready: false, previous_stale: false };
        let Prepared::Ready(plan) = prepare(request, &CancellationToken::new()).unwrap() else { panic!("expected Ready") };
        assert_eq!(plan.steps(), [Step::Write, Step::Commit]);

        let mut runtime = Fake::default();
        apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert!(!ManagedFile::ApiKey.path(&layout).exists());
        let api = api_config::load(&layout.runtime()).unwrap().unwrap();
        assert!(!api.enabled && api.consented_config_id.is_none());
        assert_eq!(runtime.calls.len(), 0, "the runtime was not touched");
        assert_eq!(runtime.started.len(), 0, "no worker was started");
        assert!(!layout.save_journal().exists());
        assert_eq!(plan.next().settings, saved.settings);
    }

    // prepare_api does not schedule Start or Verify(Translator), so start:ctd failure does not roll back the key.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_https_key_succeeds_even_when_runtime_start_would_fail() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let local = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let saved = saved_api(&layout, Some(&local)).await;

        let mut forget = saved_draft(&saved);
        forget.api.key = KeyIntent::Forget;
        let request = Request { saved: Some(&saved), draft: &forget, key: None, consent: None, key_status: KeyStatus::Present, api_unavailable: None, workers_ready: false, previous_stale: false };
        let Prepared::Ready(plan) = prepare(request, &CancellationToken::new()).unwrap() else { panic!("expected Ready") };
        assert_eq!(plan.steps(), [Step::Write, Step::Commit]);

        let mut runtime = Fake::failing("start:ctd");
        apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert!(!ManagedFile::ApiKey.path(&layout).exists());
        let api = api_config::load(&layout.runtime()).unwrap().unwrap();
        assert!(!api.enabled && api.consented_config_id.is_none());
        assert_eq!(runtime.calls.len(), 0, "the runtime was not touched");
        assert_eq!(runtime.started.len(), 0, "no worker was started");
        assert!(!layout.save_journal().exists());
        assert_eq!(plan.next().settings, saved.settings);
    }

    // prepare_api rejects HTTPS KeyIntent::Forget alongside other draft changes with Field::ApiKey.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_https_key_rejects_other_changes_in_the_same_draft() {
        let (_folder, layout) = layout();
        let saved = saved_api(&layout, None).await;
        let before = snapshot(&layout);

        let mut forget_detector = saved_draft(&saved);
        forget_detector.api.key = KeyIntent::Forget;
        forget_detector.detector.model = if forget_detector.detector.model == Detector::Ctd {
            Detector::PpOcrV6Small
        } else {
            Detector::Ctd
        };
        match prepare(api_request(Some(&saved), &forget_detector, None, None, true), &CancellationToken::new()) {
            Err(PrepareError::Draft(issues)) => {
                assert_eq!(issues.len(), 1, "{issues:?}");
                assert_eq!(issues[0].field, Field::ApiKey);
            }
            other => panic!("expected Draft error on Field::ApiKey, got {other:?}"),
        }
        assert_eq!(snapshot(&layout), before);

        let mut forget_cap = saved_draft(&saved);
        forget_cap.api.key = KeyIntent::Forget;
        forget_cap.api.daily_cap = Some(1234);
        match prepare(api_request(Some(&saved), &forget_cap, None, None, true), &CancellationToken::new()) {
            Err(PrepareError::Draft(issues)) => {
                assert_eq!(issues.len(), 1, "{issues:?}");
                assert_eq!(issues[0].field, Field::ApiKey);
            }
            other => panic!("expected Draft error on Field::ApiKey, got {other:?}"),
        }
        assert_eq!(snapshot(&layout), before);
    }

    // journal::begin can handle settings.json above 1 MiB without failing with InvalidData.
    #[tokio::test(flavor = "current_thread")]
    async fn oversized_corrupt_settings_can_be_repaired_and_preserved_byte_for_byte() {
        let (_folder, layout) = layout();
        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&layout.settings(), &original).unwrap();
        assert!(settings::load(&layout).is_err());

        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();

        assert_eq!(std::fs::read(layout.runtime().join("settings.broken.json")).unwrap(), original);
        assert_eq!(settings::load(&layout).unwrap().as_ref(), Some(&saved.settings));
        assert!(!layout.save_journal().exists());
        assert!(aside_is_gone_or_empty(&layout));
    }

    // Oversized broken settings reaches Step::Start and rolls back cleanly.
    #[tokio::test(flavor = "current_thread")]
    async fn failed_save_over_oversized_broken_settings_restores_byte_for_byte_without_broken_copy() {
        let (_folder, layout) = layout();
        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&layout.settings(), &original).unwrap();

        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let mut runtime = Fake::failing("start:ctd");
        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut runtime).await.unwrap_err();

        assert_eq!(error.step, Step::Start);
        assert_eq!(error.recovery, Recovery::NothingSaved);
        assert_eq!(std::fs::read(layout.settings()).unwrap(), original);
        assert!(!layout.runtime().join("settings.broken.json").exists());
        assert!(!layout.save_journal().exists());
        assert!(aside_is_gone_or_empty(&layout));
    }

    // write() handles oversized settings.json without failing in journal::begin.
    #[test]
    fn crash_after_write_with_oversized_settings_restores_and_is_idempotent() {
        let (_folder, layout) = layout();
        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&layout.settings(), &original).unwrap();

        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        let rendered = projection::render(&layout, &plan.next().settings).unwrap();
        write(&layout, &plan, &rendered).unwrap();

        assert!(layout.save_journal().exists());
        assert_eq!(settings::load(&layout).unwrap().as_ref(), Some(&plan.next().settings));

        assert!(journal::restore(&layout).unwrap());
        assert_eq!(std::fs::read(layout.settings()).unwrap(), original);
        assert!(!layout.save_journal().exists());
        assert!(aside_is_gone_or_empty(&layout));
        assert!(!layout.runtime().join("settings.broken.json").exists());

        assert!(!journal::restore(&layout).unwrap());
    }

    // write() handles oversized settings.json without failing in journal::begin.
    #[test]
    fn crash_after_commit_before_cleanup_finishes_broken_settings_on_startup() {
        let (_folder, layout) = layout();
        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&layout.settings(), &original).unwrap();

        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        let rendered = projection::render(&layout, &plan.next().settings).unwrap();
        write(&layout, &plan, &rendered).unwrap();

        std::fs::remove_file(layout.save_journal()).unwrap();

        let startup = startup(&layout).unwrap();
        assert!(!startup.recovered);
        assert_eq!(startup.settings.as_ref(), Some(&plan.next().settings));
        assert_eq!(std::fs::read(layout.runtime().join("settings.broken.json")).unwrap(), original);
        assert_eq!(settings::load(&layout).unwrap().as_ref(), Some(&plan.next().settings));
        assert!(aside_is_gone_or_empty(&layout));
    }

    // journal::restore accepts schemaVersion 3 and the "aside" field.
    #[test]
    fn v3_journal_before_aside_rename_restores_without_touching_target() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let (_folder, layout) = layout();
        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&layout.settings(), &original).unwrap();

        let entries: Vec<_> = ManagedFile::ALL.iter().copied().map(|file| {
            if file == ManagedFile::Settings {
                serde_json::json!({ "file": file, "aside": true, "len": original.len() })
            } else {
                let before = std::fs::read(file.path(&layout)).ok().map(|bytes| BASE64.encode(bytes));
                serde_json::json!({ "file": file, "before": before })
            }
        }).collect();
        let journal = serde_json::json!({ "schemaVersion": 3, "files": entries });
        fsx::write_atomic(&layout.save_journal(), &serde_json::to_vec(&journal).unwrap()).unwrap();

        assert!(journal::restore(&layout).unwrap());
        assert_eq!(std::fs::read(layout.settings()).unwrap(), original);
        assert!(!layout.save_journal().exists());
    }

    // v2 must still reject "aside": true as Corrupt.
    #[test]
    fn aside_entry_in_v2_journal_is_rejected_as_corrupt() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let (_folder, layout) = layout();
        fsx::write_atomic(&layout.settings(), b"current").unwrap();
        let entries: Vec<_> = ManagedFile::ALL.iter().copied().map(|file| {
            if file == ManagedFile::Settings {
                serde_json::json!({ "file": file, "aside": true })
            } else {
                serde_json::json!({ "file": file, "before": BASE64.encode(b"x") })
            }
        }).collect();
        let journal = serde_json::json!({ "schemaVersion": 2, "files": entries });
        fsx::write_atomic(&layout.save_journal(), &serde_json::to_vec(&journal).unwrap()).unwrap();

        assert!(matches!(journal::restore(&layout), Err(JournalError::Corrupt(_))));
        assert_eq!(std::fs::read(layout.settings()).unwrap(), b"current");
        assert!(layout.save_journal().exists());
    }

    // Missing "before" in a v2 journal is rejected as Corrupt instead of deleting settings.json.
    #[test]
    fn v2_journal_missing_before_field_is_rejected_as_corrupt_without_deleting_file() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let (_folder, layout) = layout();
        fsx::write_atomic(&layout.settings(), b"keep me").unwrap();
        let entries: Vec<_> = ManagedFile::ALL.iter().copied().map(|file| {
            if file == ManagedFile::Settings {
                serde_json::json!({ "file": file })
            } else {
                serde_json::json!({ "file": file, "before": BASE64.encode(b"x") })
            }
        }).collect();
        let journal = serde_json::json!({ "schemaVersion": 2, "files": entries });
        fsx::write_atomic(&layout.save_journal(), &serde_json::to_vec(&journal).unwrap()).unwrap();

        assert!(matches!(journal::restore(&layout), Err(JournalError::Corrupt(_))));
        assert_eq!(std::fs::read(layout.settings()).unwrap(), b"keep me");
    }

    // journal::begin handles any managed file larger than LIMIT.
    #[tokio::test(flavor = "current_thread")]
    async fn oversized_non_settings_managed_file_rolls_back_and_replaces_cleanly() {
        for file in [ManagedFile::ApiState, ManagedFile::ModelAssets] {
            let (_folder, layout) = layout();
            let original = oversized_bytes(1024 * 1024 + 4096);
            fsx::write_atomic(&file.path(&layout), &original).unwrap();
            let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");

            let mut failing = Fake::failing("verify:Detector");
            let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut failing).await.unwrap_err();
            assert_eq!(error.step, Step::Verify(Verify::Detector));
            assert_eq!(std::fs::read(file.path(&layout)).unwrap(), original, "{file:?} restored byte-for-byte");
            assert!(!layout.runtime().join("settings.broken.json").exists());
            assert!(!layout.save_journal().exists());
            assert!(aside_is_gone_or_empty(&layout));

            save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
            assert_ne!(std::fs::read(file.path(&layout)).unwrap_or_default(), original);
            assert!(!layout.runtime().join("settings.broken.json").exists());
            assert!(!layout.save_journal().exists());
            assert!(aside_is_gone_or_empty(&layout));
        }
    }

    // journal::begin returns JournalError::NotAFile when settings.json is a directory.
    #[tokio::test(flavor = "current_thread")]
    async fn settings_path_as_directory_fails_with_not_a_file_and_leaves_contents_untouched() {
        let (_folder, layout) = layout();
        let settings_dir = layout.settings();
        std::fs::create_dir_all(&settings_dir).unwrap();
        let keep = settings_dir.join("keep.txt");
        std::fs::write(&keep, b"important").unwrap();

        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap_err();

        let expected = JournalError::NotAFile { path: projection::shown(&layout, &settings_dir) }.to_string();
        assert_eq!(error.step, Step::Write);
        assert_eq!(error.message.get(), expected);
        assert!(settings_dir.is_dir());
        assert_eq!(std::fs::read(&keep).unwrap(), b"important");
        assert!(!layout.save_journal().exists());
    }

    // write() stages the broken copy in save-aside and only writes settings.broken.json on commit.
    #[tokio::test(flavor = "current_thread")]
    async fn empty_zero_byte_settings_is_preserved_only_on_commit() {
        let (_folder, layout) = layout();
        fsx::write_atomic(&layout.settings(), b"").unwrap();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");

        let mut failing = Fake::failing("start:ctd");
        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut failing).await.unwrap_err();
        assert_eq!(error.step, Step::Start);
        assert_eq!(std::fs::read(layout.settings()).unwrap(), b"");
        assert!(!layout.runtime().join("settings.broken.json").exists());

        save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let broken = layout.runtime().join("settings.broken.json");
        assert!(broken.exists());
        assert_eq!(std::fs::read(&broken).unwrap(), b"");
    }

    // save::run calls runtime.check_alive() at Step::Commit.
    #[tokio::test(flavor = "current_thread")]
    async fn commit_checks_worker_liveness_only_when_save_started_workers() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let before = snapshot(&layout);

        let mut runtime = Fake::failing("check_alive");
        let error = save(&layout, Some(&saved), &draft(&gguf, Detector::PpOcrV6Small), &mut runtime).await.unwrap_err();
        assert_eq!(error.step, Step::Commit);
        assert_eq!(error.recovery, Recovery::Restarted);
        assert_eq!(snapshot(&layout), before);
        assert!(!layout.save_journal().exists());
        assert_eq!(runtime.running, Some(Detector::Ctd));
        assert!(runtime.calls.iter().any(|call| call == "check_alive"));

        let (_folder, api_layout) = self::layout();
        let api_saved = consented_https(&api_layout);

        let mut cap_draft = saved_draft(&api_saved);
        cap_draft.api.daily_cap = Some(5000);
        let cap_plan = ready_plan(light_api_request(Some(&api_saved), &cap_draft, None, None, true));
        assert_eq!(cap_plan.steps(), [Step::Write, Step::Commit]);
        let mut cap_runtime = Fake::default();
        apply(&api_layout, &cap_plan, &mut cap_runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert!(!cap_runtime.calls.iter().any(|call| call == "check_alive"));

        let mut model_draft = saved_draft(&api_saved);
        model_draft.api.model = "another/model".into();
        let model_plan = ready_plan(light_api_request(Some(&api_saved), &model_draft, None, None, true));
        assert_eq!(model_plan.steps(), [Step::Write, Step::Verify(Verify::Translator), Step::Commit]);
        let mut model_runtime = Fake::default();
        apply(&api_layout, &model_plan, &mut model_runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert!(!model_runtime.calls.iter().any(|call| call == "check_alive"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn begin_finishes_orphan_aside_before_recording_next_oversized_settings() {
        let (_folder, layout) = layout();
        let broken_a = oversized_bytes(1024 * 1024 + 4096);
        let broken_b = vec![b'Z'; 1024 * 1024 + 4096];
        assert_ne!(broken_a, broken_b);
        fsx::write_atomic(&layout.settings(), &broken_a).unwrap();

        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        let rendered = projection::render(&layout, &plan.next().settings).unwrap();
        write(&layout, &plan, &rendered).unwrap();

        // Simulate a crash right after the commit point (journal removed, aside left).
        std::fs::remove_file(layout.save_journal()).unwrap();

        // Simulate settings.json being broken again with different oversized non-JSON bytes.
        fsx::write_atomic(&layout.settings(), &broken_b).unwrap();

        let mut runtime = Fake::failing("start:ctd");
        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut runtime).await.unwrap_err();
        assert_eq!(error.step, Step::Start);
        assert_eq!(error.recovery, Recovery::NothingSaved);

        assert_eq!(std::fs::read(layout.runtime().join("settings.broken.json")).unwrap(), broken_a);
        assert_eq!(std::fs::read(layout.settings()).unwrap(), broken_b);
        assert!(!layout.save_journal().exists());
        assert!(aside_is_gone_or_empty(&layout));
    }

    // Regular file at .runtime/save-aside must be left untouched by startup and fail Save with JournalError::NotADir.
    #[tokio::test(flavor = "current_thread")]
    async fn save_aside_as_regular_file_is_untouched_by_startup_and_fails_save_with_not_a_dir() {
        let (_folder, layout) = layout();
        let aside = layout.save_aside();
        fsx::write_atomic(&aside, b"do not touch").unwrap();

        startup(&layout).unwrap();
        assert!(aside.is_file());
        assert_eq!(std::fs::read(&aside).unwrap(), b"do not touch");

        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&layout.settings(), &original).unwrap();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap_err();

        let expected = JournalError::NotADir { path: projection::shown(&layout, &aside) }.to_string();
        assert_eq!(error.step, Step::Write);
        assert_eq!(error.message.get(), expected);
        assert_eq!(std::fs::read(layout.settings()).unwrap(), original);
        assert_eq!(std::fs::read(&aside).unwrap(), b"do not touch");
        assert!(!layout.save_journal().exists());
    }

    // Directory symlink at .runtime/save-aside must not be followed by startup or Save.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn save_aside_as_directory_symlink_leaves_target_folder_untouched() {
        let (_folder, layout) = layout();
        let target_dir = tempfile::tempdir().unwrap();
        let target_settings = target_dir.path().join("settings.json");
        let target_api = target_dir.path().join("api.json");
        std::fs::write(&target_settings, b"victim settings").unwrap();
        std::fs::write(&target_api, b"victim api").unwrap();

        std::fs::create_dir_all(layout.runtime()).unwrap();
        let aside = layout.save_aside();
        // ERROR_PRIVILEGE_NOT_HELD (1314): symlinks need Developer Mode; a junction
        // needs no privilege, so fall back to one.
        match std::os::windows::fs::symlink_dir(target_dir.path(), &aside) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314) => {
                let made = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&aside)
                    .arg(target_dir.path())
                    .output()
                    .unwrap();
                assert!(made.status.success(), "mklink /J failed: {}", String::from_utf8_lossy(&made.stderr));
            }
            Err(err) => panic!("unexpected symlink_dir error: {err}"),
        }
        assert!(std::fs::symlink_metadata(&aside).unwrap().file_type().is_symlink(), "save-aside must be a link for this test");

        startup(&layout).unwrap();
        assert_eq!(std::fs::read(&target_settings).unwrap(), b"victim settings");
        assert_eq!(std::fs::read(&target_api).unwrap(), b"victim api");

        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&layout.settings(), &original).unwrap();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap_err();

        let expected = JournalError::NotADir { path: projection::shown(&layout, &aside) }.to_string();
        assert_eq!(error.step, Step::Write);
        assert_eq!(error.message.get(), expected);
        assert_eq!(std::fs::read(layout.settings()).unwrap(), original);
        assert_eq!(std::fs::read(&target_settings).unwrap(), b"victim settings");
        assert_eq!(std::fs::read(&target_api).unwrap(), b"victim api");
        assert!(!layout.save_journal().exists());
    }

    // Forgetting a retained HTTPS key after switching to Local succeeds in both Api and Local drafts without starting workers, while rejecting extra changes.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_retained_https_key_from_saved_local_mode_removes_key_without_starting() {
        for draft_mode in [Mode::Api, Mode::Local] {
            let (_folder, layout) = layout();
            let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
            let local = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
            let api_saved = saved_api(&layout, Some(&local)).await;
            let mut to_local = saved_draft(&api_saved);
            to_local.mode = Mode::Local;
            to_local.api.key = KeyIntent::Keep;
            let saved_local = save(&layout, Some(&api_saved), &to_local, &mut Fake::default()).await.unwrap();
            assert!(!saved_local.api_mode());
            assert!(ManagedFile::ApiKey.path(&layout).exists());

            if draft_mode == Mode::Api {
                let mut forget_detector = saved_draft(&saved_local);
                forget_detector.mode = Mode::Api;
                forget_detector.api.key = KeyIntent::Forget;
                forget_detector.detector.model = Detector::PpOcrV6Small;
                let bad = api_request(Some(&saved_local), &forget_detector, None, None, true);
                match prepare(bad, &CancellationToken::new()) {
                    Err(PrepareError::Draft(issues)) => {
                        assert_eq!(issues.len(), 1, "{issues:?}");
                        assert_eq!(issues[0].field, Field::ApiKey);
                    }
                    other => panic!("expected Draft error on Field::ApiKey, got {other:?}"),
                }
            }

            std::fs::remove_file(&gguf).unwrap();
            let mut forget = saved_draft(&saved_local);
            forget.mode = draft_mode;
            forget.api.key = KeyIntent::Forget;
            let request = Request { saved: Some(&saved_local), draft: &forget, key: None, consent: None, key_status: KeyStatus::Present, api_unavailable: None, workers_ready: false, previous_stale: false };
            let Prepared::Ready(plan) = prepare(request, &CancellationToken::new()).unwrap() else { panic!("expected Ready") };
            assert_eq!(plan.steps(), [Step::Write, Step::Commit]);

            let mut runtime = Fake::failing("start:ctd");
            apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
            assert!(!ManagedFile::ApiKey.path(&layout).exists());
            let api = api_config::load(&layout.runtime()).unwrap().unwrap();
            assert!(!api.enabled && api.consented_config_id.is_none());
            assert_eq!(plan.next().settings, saved_local.settings);
            assert_eq!(settings::load(&layout).unwrap().as_ref(), Some(&saved_local.settings));
            assert_eq!(runtime.calls.len(), 0, "the runtime was not touched");
        }
    }

    // Oversized api-key.bin with KeyWrite::Keep must be restored on failure and moved back before commit on success.
    #[tokio::test(flavor = "current_thread")]
    async fn oversized_api_key_with_keep_is_preserved_after_failed_and_successful_local_save() {
        let (_folder, layout) = layout();
        let original_key = oversized_bytes(1024 * 1024 + 1024);
        let key_path = ManagedFile::ApiKey.path(&layout);
        fsx::write_atomic(&key_path, &original_key).unwrap();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");

        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::failing("start:ctd")).await.unwrap_err();
        assert_eq!(error.step, Step::Start);
        assert_eq!(std::fs::read(&key_path).unwrap(), original_key);
        assert!(!layout.save_journal().exists());
        assert!(aside_is_gone_or_empty(&layout));

        save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        assert_eq!(std::fs::read(&key_path).unwrap(), original_key);
        assert!(!layout.save_journal().exists());
        assert!(aside_is_gone_or_empty(&layout));
    }

    // Inline broken settings backup is staged via prepare_commit in save-aside before commit and discarded on restore without touching existing settings.broken.json.
    #[tokio::test(flavor = "current_thread")]
    async fn inline_broken_settings_backup_is_untouched_on_restore_and_updated_only_on_commit() {
        let (_folder, layout) = layout();
        let previous_broken = b"previous broken settings X";
        let current_corrupt = b"small corrupt settings Y";
        let broken_path = layout.runtime().join("settings.broken.json");
        fsx::write_atomic(&broken_path, previous_broken).unwrap();
        fsx::write_atomic(&layout.settings(), current_corrupt).unwrap();
        assert!(settings::load(&layout).is_err());

        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        let rendered = projection::render(&layout, &plan.next().settings).unwrap();
        write(&layout, &plan, &rendered).unwrap();

        journal::prepare_commit(&layout, journal::CommitOptions { keep_broken_settings: true, key_kept: true }).unwrap();
        let pending = ManagedFile::Settings.aside_path(&layout);
        assert_eq!(std::fs::read(&pending).unwrap(), current_corrupt);

        assert!(journal::restore(&layout).unwrap());
        assert_eq!(std::fs::read(&broken_path).unwrap(), previous_broken);
        assert!(!pending.exists());
        assert!(aside_is_gone_or_empty(&layout));
        assert_eq!(std::fs::read(layout.settings()).unwrap(), current_corrupt);
        assert!(!layout.save_journal().exists());

        save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        assert_eq!(std::fs::read(&broken_path).unwrap(), current_corrupt);
        assert!(!pending.exists());
        assert!(aside_is_gone_or_empty(&layout));
    }

    // Switching from saved HTTPS API to Local with only Forget removes the key without starting workers, while combining Forget with extra changes is refused on Field::ApiKey.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn switching_from_https_api_to_local_with_forget_only_removes_key_without_starting() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let local = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let saved = saved_api(&layout, Some(&local)).await;

        let before = snapshot(&layout);
        let mut with_detector = saved_draft(&saved);
        with_detector.mode = Mode::Local;
        with_detector.api.key = KeyIntent::Forget;
        with_detector.detector.model = Detector::PpOcrV6Small;
        let Err(PrepareError::Draft(issues)) = prepare(api_request(Some(&saved), &with_detector, None, None, true), &CancellationToken::new()) else {
            panic!("expected Draft error when combining Forget with another change");
        };
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].field, Field::ApiKey);
        assert_eq!(snapshot(&layout), before, "refused Forget + detector change must leave disk untouched");

        std::fs::remove_file(&gguf).unwrap();
        let mut forget = saved_draft(&saved);
        forget.mode = Mode::Local;
        forget.api.key = KeyIntent::Forget;
        let request = Request { saved: Some(&saved), draft: &forget, key: None, consent: None, key_status: KeyStatus::Present, api_unavailable: None, workers_ready: false, previous_stale: false };
        let Prepared::Ready(plan) = prepare(request, &CancellationToken::new()).unwrap() else { panic!("expected Ready") };
        assert_eq!(plan.steps(), [Step::Write, Step::Commit]);

        let mut runtime = Fake::failing("start:ctd");
        apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert!(!ManagedFile::ApiKey.path(&layout).exists());
        let api = api_config::load(&layout.runtime()).unwrap().unwrap();
        assert!(!api.enabled && api.consented_config_id.is_none());
        assert_eq!(plan.next().settings, saved.settings);
        assert_eq!(settings::load(&layout).unwrap().as_ref(), Some(&saved.settings));
        assert_eq!(runtime.calls.len(), 0, "the runtime was not touched");
        assert_eq!(runtime.started.len(), 0, "no worker was started");
    }

    // Pre-commit staging happens before check_alive so a liveness failure rolls back the pending broken copy and leaves settings.broken.json untouched.
    #[tokio::test(flavor = "current_thread")]
    async fn check_alive_runs_after_staging_pending_broken_copy_and_rolls_back_on_failure() {
        let (_folder, layout) = layout();
        let previous_broken = b"previous broken settings X";
        let current_corrupt = b"small corrupt settings Y";
        let broken_path = layout.runtime().join("settings.broken.json");
        fsx::write_atomic(&broken_path, previous_broken).unwrap();
        fsx::write_atomic(&layout.settings(), current_corrupt).unwrap();
        assert!(settings::load(&layout).is_err());

        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let pending = ManagedFile::Settings.aside_path(&layout);
        let mut runtime = Fake {
            probe_on_check_alive: Some(pending.clone()),
            ..Fake::failing("check_alive")
        };
        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut runtime).await.unwrap_err();

        assert_eq!(runtime.probed_exists, Some(true), "pending broken copy must be staged before check_alive runs");
        assert_eq!(error.step, Step::Commit);
        assert_eq!(error.recovery, Recovery::NothingSaved);
        assert_eq!(std::fs::read(&broken_path).unwrap(), previous_broken);
        assert!(!pending.exists());
        assert!(aside_is_gone_or_empty(&layout));
        assert!(!layout.save_journal().exists());
        assert_eq!(std::fs::read(layout.settings()).unwrap(), current_corrupt);
    }

    // An unreplaceable settings.broken.json directory falls back to a unique settings.broken-*.json backup without blocking future Saves.
    #[tokio::test(flavor = "current_thread")]
    async fn unreplaceable_settings_broken_dir_uses_fallback_backup_and_does_not_block_saves() {
        let (_folder, layout) = layout();
        let broken_dir = layout.runtime().join("settings.broken.json");
        std::fs::create_dir_all(&broken_dir).unwrap();
        let marker = broken_dir.join("keep.txt");
        std::fs::write(&marker, b"keep").unwrap();

        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&layout.settings(), &original).unwrap();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();

        let fallbacks: Vec<_> = std::fs::read_dir(layout.runtime())
            .unwrap()
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name()?.to_str()?;
                (name.starts_with("settings.broken-") && path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("json"))).then_some(path.clone())
            })
            .collect();
        let [fallback] = fallbacks.as_slice() else {
            panic!("expected one fallback broken settings file: {fallbacks:?}");
        };
        assert_eq!(std::fs::read(fallback).unwrap(), original);
        assert_eq!(settings::load(&layout).unwrap().as_ref(), Some(&saved.settings));
        assert!(broken_dir.is_dir());
        assert_eq!(std::fs::read(&marker).unwrap(), b"keep");
        assert!(!layout.save_journal().exists());
        assert!(aside_is_gone_or_empty(&layout));

        let second = save(&layout, Some(&saved), &draft(&gguf, Detector::PpOcrV6Small), &mut Fake::default()).await.unwrap();
        assert_eq!(settings::load(&layout).unwrap().as_ref(), Some(&second.settings));
    }

    // Cancelling during commit staging/check_alive fails Commit as cancelled, restores files without a journal, and restarts the previous config.
    #[tokio::test(flavor = "current_thread")]
    async fn cancel_during_check_alive_aborts_commit_and_restarts_previous() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let before = snapshot(&layout);

        let cancel = CancellationToken::new();
        let plan = local_plan(Some(&saved), &draft(&gguf, Detector::PpOcrV6Small));
        assert!(plan.steps().contains(&Step::Start));
        let mut runtime = Fake {
            cancel_on_check_alive: Some(cancel.clone()),
            ..Fake::default()
        };

        let error = apply(&layout, &plan, &mut runtime, &cancel, |_, _| {}).await.unwrap_err();
        assert_eq!(error.step, Step::Commit);
        assert_eq!(error.message.get(), say(&Text::Cancelled));
        assert_eq!(error.recovery, Recovery::Restarted);
        assert_eq!(runtime.running, Some(Detector::Ctd));
        assert_eq!(snapshot(&layout), before);
        assert!(!layout.save_journal().exists());
        assert!(aside_is_gone_or_empty(&layout));
    }

    // An undeletable committed non-settings aside does not block a Save needing no aside, and is cleaned up on a later startup once released.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn locked_committed_non_settings_aside_does_not_block_save_and_cleans_up_later() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        std::fs::create_dir_all(layout.save_aside()).unwrap();
        let orphan_aside = ManagedFile::ApiState.aside_path(&layout);
        std::fs::write(&orphan_aside, b"orphan committed aside").unwrap();

        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&orphan_aside)
            .unwrap();

        save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        assert!(orphan_aside.exists());

        drop(lock);
        startup(&layout).unwrap();
        assert!(!orphan_aside.exists());
        assert!(aside_is_gone_or_empty(&layout));
    }

    // H4/K5: startup and v2 journal::restore remove only exact write_atomic temp files for managed aside names in save-aside while leaving other files and directories untouched.
    #[test]
    fn startup_and_v2_restore_remove_only_write_atomic_temp_files_in_save_aside() {
        let removed = ".settings.json.0123456789abcdef0123456789abcdef.tmp";
        let survivors: [(&str, &[u8]); 5] = [
            ("keep.txt", b"keep"),
            (".settings.json.0123abcd.tmp", b"short"),
            (".manual-backup.tmp", b"manual"),
            (".unknown.json.0123456789abcdef0123456789abcdef.tmp", b"unknown"),
            // A different id: Windows names are case-insensitive, so the uppercase form
            // of `removed` would be the same file.
            (".settings.json.FEDCBA9876543210FEDCBA9876543210.tmp", b"upper"),
        ];

        let (_folder, first) = layout();
        let aside = first.save_aside();
        std::fs::create_dir_all(aside.join(".x.tmp")).unwrap();
        std::fs::write(aside.join(removed), b"temp").unwrap();
        for (name, bytes) in survivors {
            std::fs::write(aside.join(name), bytes).unwrap();
        }

        startup(&first).unwrap();
        assert!(!aside.join(removed).exists());
        for (name, bytes) in survivors {
            assert_eq!(std::fs::read(aside.join(name)).unwrap(), bytes);
        }
        assert!(aside.join(".x.tmp").is_dir());

        let (_folder2, layout2) = layout();
        let gguf = Builder::llama(8192).write(layout2.root(), "model.gguf");
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        let rendered = projection::render(&layout2, &plan.next().settings).unwrap();
        write(&layout2, &plan, &rendered).unwrap();

        let aside2 = layout2.save_aside();
        std::fs::create_dir_all(aside2.join(".x.tmp")).unwrap();
        std::fs::write(aside2.join(removed), b"temp").unwrap();
        for (name, bytes) in survivors {
            std::fs::write(aside2.join(name), bytes).unwrap();
        }

        assert!(journal::restore(&layout2).unwrap());
        assert!(!aside2.join(removed).exists());
        for (name, bytes) in survivors {
            assert_eq!(std::fs::read(aside2.join(name)).unwrap(), bytes);
        }
        assert!(aside2.join(".x.tmp").is_dir());
    }

    // A locked orphan committed aside blocks a Save needing that aside slot at Step::Write with AsideOccupied without writing a journal or overwriting the current oversized file.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn locked_orphan_aside_blocks_save_needing_that_slot_without_overwriting_current_file() {
        use std::io::Read as _;
        use std::os::windows::fs::OpenOptionsExt as _;

        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        std::fs::create_dir_all(layout.save_aside()).unwrap();
        let aside = ManagedFile::ApiState.aside_path(&layout);
        let old = b"old committed aside";
        std::fs::write(&aside, old).unwrap();

        let mut lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&aside)
            .unwrap();

        let cur = oversized_bytes(1024 * 1024 + 4096);
        let api_path = ManagedFile::ApiState.path(&layout);
        fsx::write_atomic(&api_path, &cur).unwrap();

        let error = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap_err();
        let expected_error = JournalError::AsideOccupied { path: projection::shown(&layout, &aside) }.to_string();
        assert_eq!(error.step, Step::Write);
        assert_eq!(error.recovery, Recovery::NothingSaved);
        assert_eq!(error.message.get(), expected_error);
        assert!(error.message.get().contains(&projection::shown(&layout, &aside)));
        assert!(!layout.save_journal().exists());
        assert_eq!(std::fs::read(&api_path).unwrap(), cur);
        assert!(aside.exists());
        let mut aside_bytes = Vec::new();
        lock.read_to_end(&mut aside_bytes).unwrap();
        assert_eq!(aside_bytes, old);

        drop(lock);
        startup(&layout).unwrap();
        assert_eq!(std::fs::read(&api_path).unwrap(), cur);
        assert!(!aside.exists());
        assert!(aside_is_gone_or_empty(&layout));
    }

    // Local draft + Forget + detector change from saved Local mode with a retained HTTPS key is refused on Field::ApiKey.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn local_forget_with_other_changes_from_saved_local_is_refused() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let local = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let api_saved = saved_api(&layout, Some(&local)).await;

        let mut to_local = saved_draft(&api_saved);
        to_local.mode = Mode::Local;
        to_local.api.key = KeyIntent::Keep;
        let to_local_plan = ready_plan(api_request(Some(&api_saved), &to_local, None, None, true));
        apply(&layout, &to_local_plan, &mut Fake::default(), &CancellationToken::new(), |_, _| {}).await.unwrap();
        let saved_local = to_local_plan.next;
        assert!(!saved_local.api_mode());
        assert!(ManagedFile::ApiKey.path(&layout).exists());

        let before = snapshot(&layout);
        let mut with_detector = saved_draft(&saved_local);
        with_detector.mode = Mode::Local;
        with_detector.api.key = KeyIntent::Forget;
        with_detector.detector.model = Detector::PpOcrV6Small;
        let Err(PrepareError::Draft(issues)) = prepare(api_request(Some(&saved_local), &with_detector, None, None, true), &CancellationToken::new()) else {
            panic!("expected Draft error when combining Forget with another change in saved Local mode");
        };
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].field, Field::ApiKey);
        assert_eq!(snapshot(&layout), before, "refused Forget + detector change must leave disk untouched");
    }

    // commit_step honours a cancelled token before finish_commit runs, returning Cancelled and leaving the journal in place.
    #[tokio::test(flavor = "current_thread")]
    async fn commit_step_with_cancelled_token_aborts_before_finish_commit_and_keeps_journal() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let before = snapshot(&layout);

        let plan = local_plan(Some(&saved), &draft(&gguf, Detector::PpOcrV6Small));
        let rendered = projection::render(&layout, &plan.next().settings).unwrap();
        write(&layout, &plan, &rendered).unwrap();
        assert!(layout.save_journal().exists());

        // commit_step has no hook between check_alive and finish_commit's blocking task,
        // and journal::finish_commit does not take a CancellationToken directly, so we
        // call commit_step with a pre-cancelled token and a Fake whose check_alive does not cancel.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut runtime = Fake::default();
        let error = commit_step(&layout, &plan, true, &mut runtime, &cancel).await.unwrap_err();
        assert_eq!(error.get(), say(&Text::Cancelled));
        assert_eq!(runtime.calls, ["check_alive"]);
        assert!(layout.save_journal().exists(), "journal must remain in place so rollback can restore");

        assert!(journal::restore(&layout).unwrap());
        assert_eq!(snapshot(&layout), before);
        assert!(!layout.save_journal().exists());
    }

    // Lost aside with a non-oversized target rejects restore as Corrupt, keeps the journal, and leaves all other managed files untouched.
    // (The pre-rename aside-absent case where target > LIMIT is already guarded by `v3_journal_before_aside_rename_restores_without_touching_target`.)
    #[test]
    fn lost_aside_returns_corrupt_keeps_journal_and_leaves_other_files_untouched() {
        let (_folder, test_layout) = layout();
        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&test_layout.settings(), &original).unwrap();

        let gguf = Builder::llama(8192).write(test_layout.root(), "model.gguf");
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        let rendered = projection::render(&test_layout, &plan.next().settings).unwrap();
        write(&test_layout, &plan, &rendered).unwrap();

        let aside = ManagedFile::Settings.aside_path(&test_layout);
        assert!(aside.exists());
        std::fs::remove_file(&aside).unwrap();

        let before_restore = snapshot(&test_layout);
        assert!(matches!(journal::restore(&test_layout), Err(JournalError::Corrupt(_))));
        assert!(test_layout.save_journal().exists());
        assert_eq!(snapshot(&test_layout), before_restore);
    }

    // A truncated 0-byte aside file for a v3 aside entry rejects restore as Corrupt, keeps the journal, and leaves the new settings.json and all other managed files untouched.
    #[test]
    fn truncated_aside_returns_corrupt_keeps_journal_and_leaves_files_untouched() {
        let (_folder, test_layout) = layout();
        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&test_layout.settings(), &original).unwrap();

        let gguf = Builder::llama(8192).write(test_layout.root(), "model.gguf");
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        let rendered = projection::render(&test_layout, &plan.next().settings).unwrap();
        write(&test_layout, &plan, &rendered).unwrap();

        let aside = ManagedFile::Settings.aside_path(&test_layout);
        assert!(aside.exists());
        std::fs::write(&aside, b"").unwrap();
        assert_eq!(std::fs::metadata(&aside).unwrap().len(), 0);

        let new_settings = std::fs::read(test_layout.settings()).unwrap();
        assert_ne!(new_settings, original);
        let before_restore = snapshot(&test_layout);
        assert!(matches!(journal::restore(&test_layout), Err(JournalError::Corrupt(_))));
        assert!(test_layout.save_journal().exists());
        assert_eq!(std::fs::read(test_layout.settings()).unwrap(), new_settings);
        assert_eq!(snapshot(&test_layout), before_restore);
    }

    // Key-only HTTPS Forget does not touch workers, succeeding even when both stop and start would fail.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_https_key_succeeds_even_when_stop_and_start_would_fail() {
        let (_folder, layout) = layout();
        let saved = saved_api(&layout, None).await;
        let mut forget = saved_draft(&saved);
        forget.api.key = KeyIntent::Forget;
        let request = Request { saved: Some(&saved), draft: &forget, key: None, consent: None, key_status: KeyStatus::Present, api_unavailable: None, workers_ready: false, previous_stale: false };
        let Prepared::Ready(plan) = prepare(request, &CancellationToken::new()).unwrap() else { panic!("expected Ready") };
        assert_eq!(plan.steps(), [Step::Write, Step::Commit]);

        let mut runtime = Fake {
            fail: BTreeMap::from([
                ("stop".to_owned(), "stop hỏng".to_owned()),
                (format!("start:{}", saved.settings.detector.model.id()), "start hỏng".to_owned()),
            ]),
            ..Fake::default()
        };
        apply(&layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert!(!ManagedFile::ApiKey.path(&layout).exists());
        let api = api_config::load(&layout.runtime()).unwrap().unwrap();
        assert!(!api.enabled && api.consented_config_id.is_none());
        assert_eq!(runtime.calls.len(), 0, "the runtime was not touched");
        assert!(!layout.save_journal().exists());
    }

    // Truncating a v3 aside file to a length still above the 1 MiB LIMIT rejects restore as Corrupt without touching any file.
    #[test]
    fn truncated_oversized_aside_still_above_limit_returns_corrupt() {
        let (_folder, test_layout) = layout();
        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&test_layout.settings(), &original).unwrap();

        let gguf = Builder::llama(8192).write(test_layout.root(), "model.gguf");
        let plan = local_plan(None, &draft(&gguf, Detector::Ctd));
        let rendered = projection::render(&test_layout, &plan.next().settings).unwrap();
        write(&test_layout, &plan, &rendered).unwrap();

        let aside = ManagedFile::Settings.aside_path(&test_layout);
        assert!(aside.exists());
        let truncated_len = u64::try_from(original.len() - 1024).unwrap();
        std::fs::OpenOptions::new().write(true).open(&aside).unwrap().set_len(truncated_len).unwrap();
        assert_eq!(std::fs::metadata(&aside).unwrap().len(), truncated_len);

        let before_restore = snapshot(&test_layout);
        assert!(matches!(journal::restore(&test_layout), Err(JournalError::Corrupt(_))));
        assert!(test_layout.save_journal().exists());
        assert_eq!(snapshot(&test_layout), before_restore);
    }

    // A v3 aside journal entry without `len` is rejected as Corrupt without touching any file.
    #[test]
    fn v3_aside_entry_without_len_is_rejected_as_corrupt() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let (_folder, test_layout) = layout();
        let original = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&test_layout.settings(), &original).unwrap();

        let entries: Vec<_> = ManagedFile::ALL.iter().copied().map(|file| {
            if file == ManagedFile::Settings {
                serde_json::json!({ "file": file, "aside": true })
            } else {
                let before = std::fs::read(file.path(&test_layout)).ok().map(|bytes| BASE64.encode(bytes));
                serde_json::json!({ "file": file, "before": before })
            }
        }).collect();
        let journal = serde_json::json!({ "schemaVersion": 3, "files": entries });
        fsx::write_atomic(&test_layout.save_journal(), &serde_json::to_vec(&journal).unwrap()).unwrap();

        let before_restore = snapshot(&test_layout);
        assert!(matches!(journal::restore(&test_layout), Err(JournalError::Corrupt(_))));
        assert!(test_layout.save_journal().exists());
        assert_eq!(snapshot(&test_layout), before_restore);
    }

    // A v3 aside entry whose aside is absent and whose target length differs from `len` is rejected as Corrupt without touching any file.
    #[test]
    fn v3_aside_absent_with_mismatched_target_len_returns_corrupt() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let (_folder, test_layout) = layout();
        let actual = oversized_bytes(1024 * 1024 + 3072);
        fsx::write_atomic(&test_layout.settings(), &actual).unwrap();

        let entries: Vec<_> = ManagedFile::ALL.iter().copied().map(|file| {
            if file == ManagedFile::Settings {
                serde_json::json!({ "file": file, "aside": true, "len": actual.len() + 1024 })
            } else {
                let before = std::fs::read(file.path(&test_layout)).ok().map(|bytes| BASE64.encode(bytes));
                serde_json::json!({ "file": file, "before": before })
            }
        }).collect();
        let journal = serde_json::json!({ "schemaVersion": 3, "files": entries });
        fsx::write_atomic(&test_layout.save_journal(), &serde_json::to_vec(&journal).unwrap()).unwrap();

        let before_restore = snapshot(&test_layout);
        assert!(matches!(journal::restore(&test_layout), Err(JournalError::Corrupt(_))));
        assert!(test_layout.save_journal().exists());
        assert_eq!(snapshot(&test_layout), before_restore);
    }

    // A locked committed settings aside does not block a Save needing no aside, still blocks a Save needing the Settings aside slot with AsideOccupied, and moves to settings.broken.json on a later startup once released.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn locked_committed_settings_aside_only_blocks_saves_needing_settings_slot() {
        use std::io::Read as _;
        use std::os::windows::fs::OpenOptionsExt as _;

        let (_folder, test_layout) = layout();
        let gguf = Builder::llama(8192).write(test_layout.root(), "model.gguf");
        std::fs::create_dir_all(test_layout.save_aside()).unwrap();
        let aside = ManagedFile::Settings.aside_path(&test_layout);
        let orig = b"orphan committed settings aside";
        std::fs::write(&aside, orig).unwrap();
        assert!(!test_layout.save_journal().exists());

        let mut lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&aside)
            .unwrap();

        let saved = save(&test_layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        assert_eq!(settings::load(&test_layout).unwrap().as_ref(), Some(&saved.settings));
        assert!(aside.exists());
        let mut aside_bytes = Vec::new();
        lock.read_to_end(&mut aside_bytes).unwrap();
        assert_eq!(aside_bytes, orig);

        let oversized = oversized_bytes(1024 * 1024 + 4096);
        fsx::write_atomic(&test_layout.settings(), &oversized).unwrap();
        let error = save(&test_layout, None, &draft(&gguf, Detector::PpOcrV6Small), &mut Fake::default()).await.unwrap_err();
        let expected_error = JournalError::AsideOccupied { path: projection::shown(&test_layout, &aside) }.to_string();
        assert_eq!(error.step, Step::Write);
        assert_eq!(error.message.get(), expected_error);
        assert!(!test_layout.save_journal().exists());
        assert_eq!(std::fs::read(test_layout.settings()).unwrap(), oversized);
        assert!(aside.exists());

        drop(lock);
        // The oversized settings.json above is unreadable, which startup reports
        // on its own; remove it so this checks only that the orphan is finished.
        std::fs::remove_file(test_layout.settings()).unwrap();
        startup(&test_layout).unwrap();
        assert!(!aside.exists());
        assert!(aside_is_gone_or_empty(&test_layout));
        assert_eq!(std::fs::read(test_layout.runtime().join("settings.broken.json")).unwrap(), orig);
    }

    // An unmarked locked committed orphan at save-aside/settings.json is skipped by begin's finish_orphans, untouched by rollback of a failed small-settings Save, and moved to settings.broken.json on startup.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn unmarked_committed_settings_orphan_survives_failed_save_and_moves_on_startup() {
        use std::io::Read as _;
        use std::os::windows::fs::OpenOptionsExt as _;

        let (_folder, test_layout) = layout();
        let gguf = Builder::llama(8192).write(test_layout.root(), "model.gguf");
        let saved = save(&test_layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();

        std::fs::create_dir_all(test_layout.save_aside()).unwrap();
        let aside = ManagedFile::Settings.aside_path(&test_layout);
        let orig = b"unmarked committed orphan settings ORIG";
        std::fs::write(&aside, orig).unwrap();
        assert!(!test_layout.save_journal().exists());

        let mut lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&aside)
            .unwrap();

        let error = save(
            &test_layout,
            Some(&saved),
            &draft(&gguf, Detector::PpOcrV6Small),
            &mut Fake::failing(&format!("start:{}", Detector::PpOcrV6Small.id())),
        )
        .await
        .unwrap_err();
        assert_eq!(error.step, Step::Start);
        assert_eq!(error.recovery, Recovery::Restarted);
        assert!(!test_layout.save_journal().exists());
        assert!(aside.exists());
        let mut aside_bytes = Vec::new();
        lock.read_to_end(&mut aside_bytes).unwrap();
        assert_eq!(aside_bytes, orig);

        drop(lock);
        startup(&test_layout).unwrap();
        assert!(!aside.exists());
        assert!(aside_is_gone_or_empty(&test_layout));
        assert_eq!(std::fs::read(test_layout.runtime().join("settings.broken.json")).unwrap(), orig);
    }

    // prepare_commit refuses with AsideOccupied when the pending settings slot is occupied by a locked orphan, leaving the orphan untouched and restoring the corrupt settings without a journal.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_commit_refuses_aside_occupied_when_pending_slot_has_orphan() {
        use std::io::Read as _;
        use std::os::windows::fs::OpenOptionsExt as _;

        let (_folder, test_layout) = layout();
        let gguf = Builder::llama(8192).write(test_layout.root(), "model.gguf");
        let corrupt = b"small corrupt inline settings";
        fsx::write_atomic(&test_layout.settings(), corrupt).unwrap();
        assert!(settings::load(&test_layout).is_err());

        std::fs::create_dir_all(test_layout.save_aside()).unwrap();
        let aside = ManagedFile::Settings.aside_path(&test_layout);
        let orig = b"orphan occupying pending settings slot";
        std::fs::write(&aside, orig).unwrap();

        let mut lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&aside)
            .unwrap();

        let error = save(&test_layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap_err();
        let expected_error = JournalError::AsideOccupied { path: projection::shown(&test_layout, &aside) }.to_string();
        assert_eq!(error.step, Step::Commit);
        assert_eq!(error.recovery, Recovery::NothingSaved);
        assert_eq!(error.message.get(), expected_error);
        assert!(!test_layout.save_journal().exists());
        assert_eq!(std::fs::read(test_layout.settings()).unwrap(), corrupt);
        assert!(aside.exists());
        let mut aside_bytes = Vec::new();
        lock.read_to_end(&mut aside_bytes).unwrap();
        assert_eq!(aside_bytes, orig);
    }

    fn loopback_switch_draft(previous: &Target) -> Draft {
        let mut draft = saved_draft(previous);
        draft.mode = Mode::Api;
        draft.api.provider = Provider::Ollama;
        draft.api.url = LOOPBACK.to_owned();
        draft.api.model = "qwen3:8b".to_owned();
        draft.api.key = KeyIntent::Keep;
        draft
    }

    // Rollback honours plan.previous_stale and does not restart the stale previous local GGUF.
    #[tokio::test(flavor = "current_thread")]
    async fn rollback_does_not_restart_when_previous_local_gguf_was_marked_stale() {
        let (_folder, test_layout) = layout();
        let gguf = Builder::llama(8192).write(test_layout.root(), "model.gguf");
        let saved = save(&test_layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let before = snapshot(&test_layout);

        let api = loopback_switch_draft(&saved);
        let plan = ready_plan(Request {
            saved: Some(&saved),
            draft: &api,
            key: None,
            consent: Some(LOOPBACK),
            key_status: KeyStatus::Absent, api_unavailable: None,
            workers_ready: false,
            previous_stale: true,
        });
        let mut runtime = Fake::failing("check_alive");
        let error = apply(&test_layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap_err();

        assert_eq!(error.step, Step::Commit);
        assert_eq!(error.recovery, Recovery::PreviousStale);
        assert_eq!(runtime.started.len(), 1, "rollback must not start previous when previous_stale is true");
        assert!(!runtime.started[0].1, "the only start must be the API attempt");
        assert!(!test_layout.save_journal().exists());
        assert_eq!(snapshot(&test_layout), before);
    }

    // Rollback checks previous.local().gguf.unchanged() and does not restart an overwritten GGUF.
    #[tokio::test(flavor = "current_thread")]
    async fn rollback_does_not_restart_when_previous_local_gguf_changed_during_save() {
        let (_folder, test_layout) = layout();
        let gguf = Builder::llama(8192).write(test_layout.root(), "model.gguf");
        let saved = save(&test_layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let before = snapshot(&test_layout);

        let api = loopback_switch_draft(&saved);
        let plan = ready_plan(Request {
            saved: Some(&saved),
            draft: &api,
            key: None,
            consent: Some(LOOPBACK),
            key_status: KeyStatus::Absent, api_unavailable: None,
            workers_ready: false,
            previous_stale: false,
        });
        let mut runtime = Fake::failing("verify:Translator");
        runtime.overwrite_at = Some((
            "verify:Translator".to_owned(),
            gguf.clone(),
            b"GGUF-overwritten-during-save-different-size".to_vec(),
        ));
        let error = apply(&test_layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap_err();

        assert_eq!(error.step, Step::Verify(Verify::Translator));
        assert_eq!(error.recovery, Recovery::PreviousStale);
        assert_eq!(runtime.started.len(), 1, "rollback must not start previous after GGUF changed");
        assert!(!runtime.started[0].1, "the only start must be the API attempt");
        assert!(!test_layout.save_journal().exists());
        assert_eq!(snapshot(&test_layout), before);
    }

    // Rollback maps runtime.was_stale_gguf() to Recovery::PreviousStale instead of Recovery::RestartFailed.
    #[tokio::test(flavor = "current_thread")]
    async fn rollback_maps_runtime_stale_gguf_error_to_previous_stale() {
        let (_folder, test_layout) = layout();
        let gguf = Builder::llama(8192).write(test_layout.root(), "model.gguf");
        let saved = save(&test_layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let before = snapshot(&test_layout);

        let api = loopback_switch_draft(&saved);
        let plan = ready_plan(Request {
            saved: Some(&saved),
            draft: &api,
            key: None,
            consent: Some(LOOPBACK),
            key_status: KeyStatus::Absent, api_unavailable: None,
            workers_ready: false,
            previous_stale: false,
        });
        let mut runtime = Fake::failing("check_alive");
        runtime.fail_start_at = Some((2, true));
        let error = apply(&test_layout, &plan, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap_err();

        assert_eq!(error.step, Step::Commit);
        assert_eq!(error.recovery, Recovery::PreviousStale);
        assert_eq!(runtime.started.len(), 2, "rollback attempted start which failed with was_stale_gguf");
        assert!(!test_layout.save_journal().exists());
        assert_eq!(snapshot(&test_layout), before);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn previous_stale_save_rehashes_an_unchanged_gguf() {
        let (_folder, layout) = layout();
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let mut saved = save(&layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let same_draft = saved.settings.draft();
        let real_sha = saved.settings.translator.as_ref().unwrap().gguf.sha256.clone();
        // A stand-in saved hash: only a real re-hash can bring back `real_sha`.
        saved.settings.translator.as_mut().unwrap().gguf.sha256 = "f".repeat(64);

        let nothing = prepare(local_request(Some(&saved), &same_draft), &CancellationToken::new()).unwrap();
        assert!(matches!(nothing, Prepared::Nothing), "unchanged draft with previous_stale=false must be Nothing, got {nothing:?}");

        let stale_request = Request { previous_stale: true, ..local_request(Some(&saved), &same_draft) };
        let plan = ready_plan(stale_request);
        assert!(plan.changes().contains(Change::Gguf), "previous_stale=true must include Change::Gguf, got {:?}", plan.changes());
        assert!(plan.verifies_local(), "previous_stale=true Local Save must start and verify local translator");
        assert_eq!(plan.next().settings.translator.as_ref().unwrap().gguf.sha256, real_sha, "the plan carries the fresh hash, not the saved one");
    }

    #[cfg(windows)]
    /// Saved HTTPS API with a standby GGUF; the key file exists.
    async fn saved_https_with_standby(layout: &Layout) -> Target {
        let gguf = Builder::llama(8192).write(layout.root(), "model.gguf");
        let local = save(layout, None, &draft(&gguf, Detector::Ctd), &mut Fake::default()).await.unwrap();
        let saved = saved_api(layout, Some(&local)).await;
        assert!(saved.api_mode() && ManagedFile::ApiKey.path(layout).exists());
        saved
    }

    #[cfg(windows)]
    fn mode_issue(result: &Result<Prepared, PrepareError>) -> String {
        match result {
            Err(PrepareError::Draft(issues)) => {
                assert_eq!(issues.len(), 1, "{issues:?}");
                assert_eq!(issues.first().map(|issue| issue.field), Some(Field::Mode), "{issues:?}");
                issues.first().map(|issue| issue.message.get().to_owned()).unwrap_or_default()
            }
            other => panic!("expected one issue on Field::Mode, got {other:?}"),
        }
    }

    #[cfg(windows)]
    /// An edit left in the hidden API tab is never dropped by a Local
    /// Save, and cannot ride along with a key removal.
    #[tokio::test(flavor = "current_thread")]
    async fn hidden_api_tab_edits_hold_a_local_save_and_a_key_removal() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        let before = snapshot(&layout);
        for intent in [KeyIntent::Keep, KeyIntent::Forget] {
            let mut draft = saved_draft(&saved);
            draft.mode = Mode::Local;
            draft.api.key = intent;
            draft.api.daily_cap = Some(50_000);
            let result = prepare(api_request(Some(&saved), &draft, None, None, true), &CancellationToken::new());
            let message = mode_issue(&result);
            if intent == KeyIntent::Forget {
                assert_eq!(message, forget_alone_message().get());
            }
        }
        assert_eq!(snapshot(&layout), before, "nothing was written");
    }

    #[cfg(windows)]
    /// An API Save never drops an edit left in the Local tab.
    #[tokio::test(flavor = "current_thread")]
    async fn hidden_local_tab_edits_hold_an_api_save() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        let mut draft = saved_draft(&saved);
        draft.api.daily_cap = Some(1234);
        draft.translator.context_size = 4096;
        mode_issue(&prepare(api_request(Some(&saved), &draft, None, None, true), &CancellationToken::new()));
        // The same draft without the hidden edit saves.
        draft.translator = saved_draft(&saved).translator;
        assert!(matches!(prepare(api_request(Some(&saved), &draft, None, None, true), &CancellationToken::new()), Ok(Prepared::Ready(_))));
    }

    #[cfg(windows)]
    /// A key file that cannot be read is never "no key": Forget is not
    /// turned into a no-op that reports success while the key stays on disk.
    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_an_unreadable_key_is_refused_not_a_silent_success() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        let mut forget = saved_draft(&saved);
        forget.api.key = KeyIntent::Forget;
        for mode in [Mode::Api, Mode::Local] {
            forget.mode = mode;
            let request = Request {
                key_status: KeyStatus::Unreadable(Msg::capture(|| "locked".to_owned())),
                ..api_request(Some(&saved), &forget, None, None, true)
            };
            match prepare(request, &CancellationToken::new()) {
                Err(PrepareError::Draft(issues)) => assert_eq!(issues, [Issue { field: Field::ApiKey, message: Msg::capture(|| "locked".to_owned()) }]),
                other => panic!("{mode:?}: expected the unreadable reason, got {other:?}"),
            }
        }
        // Keep with the same address cannot run on a key it cannot read either.
        let mut edited = saved_draft(&saved);
        edited.api.daily_cap = Some(777);
        let request = Request { key_status: KeyStatus::Unreadable(Msg::capture(|| "locked".to_owned())), ..api_request(Some(&saved), &edited, None, None, true) };
        match prepare(request, &CancellationToken::new()) {
            Err(PrepareError::Draft(issues)) => assert_eq!(issues, [Issue { field: Field::ApiKey, message: Msg::capture(|| "locked".to_owned()) }]),
            other => panic!("expected the unreadable reason, got {other:?}"),
        }
    }

    #[cfg(windows)]
    /// A key file that opens but cannot be used (another account, damaged)
    /// can still be removed.
    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_an_unusable_key_file_removes_it() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        let mut forget = saved_draft(&saved);
        forget.api.key = KeyIntent::Forget;
        let request = Request { key_status: KeyStatus::Unusable, ..api_request(Some(&saved), &forget, None, None, false) };
        let Ok(Prepared::Ready(plan)) = prepare(request, &CancellationToken::new()) else { panic!("expected a key-only plan") };
        assert_eq!(plan.steps(), [Step::Write, Step::Commit]);
        apply(&layout, &plan, &mut Fake::default(), &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert!(!ManagedFile::ApiKey.path(&layout).exists());
    }

    #[cfg(windows)]
    /// With the HTTPS client down, removing the saved key still works
    /// (it needs no connection) while any Save that would send is refused
    /// before a key is sealed or consent asked.
    #[tokio::test(flavor = "current_thread")]
    async fn tls_down_allows_key_removal_and_refuses_api_saves() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        let reason = "Không dựng được kết nối HTTPS.";
        let unavailable = Msg::capture(|| reason.to_owned());
        let down = Some(&unavailable);
        let mut forget = saved_draft(&saved);
        forget.api.key = KeyIntent::Forget;
        for mode in [Mode::Api, Mode::Local] {
            forget.mode = mode;
            let request = Request { api_unavailable: down, ..api_request(Some(&saved), &forget, None, None, true) };
            let Ok(Prepared::Ready(plan)) = prepare(request, &CancellationToken::new()) else { panic!("{mode:?}: expected the key-only plan") };
            assert_eq!(plan.steps(), [Step::Write, Step::Commit]);
        }
        let mut edited = saved_draft(&saved);
        edited.api.daily_cap = Some(4242);
        let request = Request { api_unavailable: down, ..api_request(Some(&saved), &edited, None, None, true) };
        assert_eq!(mode_issue(&prepare(request, &CancellationToken::new())), reason);
        let mut replace = saved_draft(&saved);
        replace.api.key = KeyIntent::Replace;
        let request = Request { api_unavailable: down, ..api_request(Some(&saved), &replace, Some(SENTINEL), None, true) };
        assert_eq!(mode_issue(&prepare(request, &CancellationToken::new())), reason);
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn api_unavailable_reason_reaches_the_save_issue_in_every_language() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        let reason = Msg::capture(|| match crate::i18n::current() {
            crate::i18n::Lang::Vi => "Không dựng được kết nối HTTPS.".to_owned(),
            crate::i18n::Lang::En => "The HTTPS connection could not be set up.".to_owned(),
        });
        let mut edited = saved_draft(&saved);
        edited.api.daily_cap = Some(4242);
        let request = Request { api_unavailable: Some(&reason), ..api_request(Some(&saved), &edited, None, None, true) };
        let Err(PrepareError::Draft(issues)) = prepare(request, &CancellationToken::new()) else {
            panic!("expected Draft error when api_unavailable is set");
        };
        let [issue] = issues.as_slice() else {
            panic!("expected one issue, got {issues:?}");
        };
        assert_eq!(issue.field, Field::Mode);
        assert_eq!(issue.message.in_lang(crate::i18n::Lang::Vi), "Không dựng được kết nối HTTPS.");
        assert_eq!(issue.message.in_lang(crate::i18n::Lang::En), "The HTTPS connection could not be set up.");
    }

    #[cfg(windows)]
    /// A key-only removal and a light API Save change no settings and
    /// start nothing, so a broken bundled lock file cannot block them; a Save
    /// that starts workers still fails cleanly on it.
    #[tokio::test(flavor = "current_thread")]
    async fn saves_that_start_nothing_do_not_read_the_bundled_locks() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        std::fs::remove_file(layout.lock("ctd-lock.json")).unwrap();
        std::fs::write(layout.lock("ocr-lock.json"), b"not json").unwrap();

        let mut light = saved_draft(&saved);
        light.api.daily_cap = Some(9999);
        let plan = ready_plan(Request { workers_ready: true, ..api_request(Some(&saved), &light, None, None, true) });
        assert!(!plan.steps().contains(&Step::Start), "{:?}", plan.steps());
        apply(&layout, &plan, &mut Fake::default(), &CancellationToken::new(), |_, _| {}).await.unwrap();
        let after_light = plan.next().clone();

        let mut forget = saved_draft(&after_light);
        forget.api.key = KeyIntent::Forget;
        let plan = ready_plan(api_request(Some(&after_light), &forget, None, None, true));
        let settings_before = std::fs::read(layout.settings()).unwrap();
        apply(&layout, &plan, &mut Fake::default(), &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert!(!ManagedFile::ApiKey.path(&layout).exists());
        assert_eq!(std::fs::read(layout.settings()).unwrap(), settings_before, "settings.json untouched");

        let mut detector = saved_draft(plan.next());
        detector.detector.model = Detector::PpOcrV6Small;
        let starting = ready_plan(local_request(Some(plan.next()), &detector));
        let mut runtime = Fake::default();
        let error = apply(&layout, &starting, &mut runtime, &CancellationToken::new(), |_, _| {}).await.unwrap_err();
        assert_eq!(error.recovery, Recovery::Untouched);
        assert_eq!(runtime.calls.len(), 0, "nothing was stopped");
    }

    /// The hidden-tab rule compares what Save would
    /// store (canonical address), counts a pending key replacement, and a Save
    /// that skips the projections still rewrites one too large for the journal.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn hidden_tab_rule_uses_canonical_values_and_counts_a_pending_key() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        let mut local = saved_draft(&saved);
        local.mode = Mode::Local;
        local.api.url = local.api.url.replacen("api.", "API.", 1);
        assert_ne!(local.api.url, saved_draft(&saved).api.url);
        assert!(dormant_edits(&saved_draft(&saved), &local).is_none(), "same address, other spelling");
        local.api.url = saved_draft(&saved).api.url;
        local.api.key = KeyIntent::Replace;
        mode_issue(&prepare(api_request(Some(&saved), &local, None, None, true), &CancellationToken::new()));
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_save_without_projections_rewrites_one_too_large_to_journal() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        let selection = ManagedFile::DetectorSelection.path(&layout);
        let expected = std::fs::read(&selection).unwrap();
        std::fs::write(&selection, vec![b' '; 1024 * 1024 + 1]).unwrap();
        let mut light = saved_draft(&saved);
        light.api.daily_cap = Some(31_337);
        let plan = ready_plan(Request { workers_ready: true, ..api_request(Some(&saved), &light, None, None, true) });
        assert!(!plan.writes_projections());
        apply(&layout, &plan, &mut Fake::default(), &CancellationToken::new(), |_, _| {}).await.unwrap();
        assert_eq!(std::fs::read(&selection).unwrap(), expected, "the projection is written again, not lost");
    }

    /// The journal never deletes a projection the Save does not write again:
    /// if one is moved aside anyway (it grew, or an earlier journal put a large
    /// one back), the Save stops and rolls back instead.
    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn the_journal_refuses_to_drop_a_projection_it_moved_aside() {
        let (_folder, layout) = layout();
        let saved = saved_https_with_standby(&layout).await;
        let mut light = saved_draft(&saved);
        light.api.daily_cap = Some(4_444);
        let plan = ready_plan(Request { workers_ready: true, ..api_request(Some(&saved), &light, None, None, true) });
        let selection = ManagedFile::DetectorSelection.path(&layout);
        let large = vec![b' '; 1024 * 1024 + 1];
        std::fs::write(&selection, &large).unwrap();
        assert!(matches!(write(&layout, &plan, &[]), Err(JournalError::NotRewritten { .. })));
        journal::restore(&layout).unwrap();
        assert_eq!(std::fs::read(&selection).unwrap(), large, "rolled back, not deleted");
    }

    /// `restore` removes `save-aside/settings.json` only when both its
    /// length (`pendingBrokenLen`) AND its contents match the Settings `before`
    /// entry; a same-length file with different contents is kept and `Corrupt`
    /// is returned.
    #[test]
    fn restore_keeps_pending_broken_settings_when_same_length_differs_in_content() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let original = b"original-settings-bytes";
        let tampered = b"tampered-settings-bytes";
        assert_eq!(original.len(), tampered.len());

        let write_v2_journal = |test_layout: &Layout| {
            let entries: Vec<_> = ManagedFile::ALL
                .iter()
                .copied()
                .map(|file| {
                    if file == ManagedFile::Settings {
                        serde_json::json!({ "file": file, "before": BASE64.encode(original) })
                    } else {
                        serde_json::json!({ "file": file, "before": null })
                    }
                })
                .collect();
            let journal = serde_json::json!({
                "schemaVersion": 2,
                "files": entries,
                "pendingBrokenLen": original.len(),
            });
            fsx::write_atomic(&test_layout.save_journal(), &serde_json::to_vec(&journal).unwrap()).unwrap();
        };

        // Mismatch: same length, different contents -> Corrupt, aside kept, journal kept.
        let (_folder, test_layout) = layout();
        write_v2_journal(&test_layout);
        std::fs::create_dir_all(test_layout.save_aside()).unwrap();
        let aside_path = ManagedFile::Settings.aside_path(&test_layout);
        std::fs::write(&aside_path, tampered).unwrap();

        assert!(matches!(journal::restore(&test_layout), Err(JournalError::Corrupt(_))));
        assert!(aside_path.exists());
        assert_eq!(std::fs::read(&aside_path).unwrap(), tampered);
        assert!(test_layout.save_journal().exists());

        // Control: same length and same contents -> removed and restore succeeds.
        let (_folder2, control_layout) = layout();
        write_v2_journal(&control_layout);
        std::fs::create_dir_all(control_layout.save_aside()).unwrap();
        let control_aside = ManagedFile::Settings.aside_path(&control_layout);
        std::fs::write(&control_aside, original).unwrap();

        assert!(journal::restore(&control_layout).unwrap());
        assert!(!control_aside.exists());
        assert_eq!(std::fs::read(control_layout.settings()).unwrap(), original);
    }
}
