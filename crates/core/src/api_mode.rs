//! Activation checks and the budgeted Save probe for API translation.

use crate::i18n::Msg;
use crate::text::{Text, arg, say};
use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::api_budget::Budget;
use crate::api_client::{ApiClient, ApiError};
use crate::api_config::{self, ApiConfig, ApiConfigError, ApiDraft, ApiState, JsonFormat, KeyIntent, Provider};
use crate::api_key::{self, ApiKey, ApiUrl, KeyError};
use crate::pipeline::{ApiActive, KeySource, StopMode, translate_api_until};
use crate::translator::{self, TranslateError};

/// Why API mode is off. These messages are shown to the user as written.
#[derive(Debug, thiserror::Error)]
pub enum ApiOff {
    /// The saved connection has no matching consent.
    #[error("{}", say(&Text::ConsentRequiredConfigurationOpenModelsTranslation))]
    NotConsented,
    /// The saved connection settings are invalid.
    #[error("{}", say(&Text::OpenModelsTranslationFixApiSettings { reason: arg(&.0) }))]
    Invalid(#[source] ApiConfigError),
    /// An HTTPS connection has no saved key.
    #[error("{}", say(&Text::NoKeySavedAddressOpenModels))]
    NoKey,
    /// The saved key could not be used for the configured HTTPS URL.
    #[error("{}", say(&Text::OpenModelsTranslationCheckKey { reason: arg(&.0) }))]
    Key(#[source] KeyError),
    /// The dedicated HTTP client could not be initialized.
    #[error("{}", say(&Text::ReopenAppTryAgain { reason: arg(&.0) }))]
    Client(#[source] ApiError),
}

/// Builds a runnable API backend for `state`. This may read files and decrypt
/// the saved key, so call it from a blocking thread.
///
/// # Errors
/// A missing consent, invalid configuration, or unusable key.
pub fn resolve(runtime: &Path, state: &ApiState, client: &Arc<ApiClient>, budget: &Arc<Budget>) -> Result<ApiActive, ApiOff> {
    if !state.consented() {
        return Err(ApiOff::NotConsented);
    }
    let url = state.check().map_err(ApiOff::Invalid)?;
    if let ApiUrl::Https(address) = &url {
        let key = api_key::load(runtime, address).map_err(ApiOff::Key)?.ok_or(ApiOff::NoKey)?;
        drop(key);
    }
    Ok(ApiActive {
        config: state.connection.clone(),
        url,
        key: KeySource::Saved,
        runtime: runtime.to_owned(),
        client: Arc::clone(client),
        budget: Arc::clone(budget),
    })
}

/// Why the Save's test translation stopped.
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    /// The provider rejected every available format from the starting format onward.
    #[error("{}", say(&Text::ProviderAcceptsNoneJsonAnswerFormats))]
    NoFormat,
    /// The user cancelled the Save.
    #[error("{}", say(&Text::Cancelled))]
    Cancelled,
    /// The translation failed for a reason other than an unsupported format.
    #[error(transparent)]
    Translate(#[from] TranslateError),
}

/// Translates the Save sample using the active format, moving to the next
/// format only if the provider rejects the current one. Every request is budgeted.
///
/// Cancellation is handled inside the budgeted request rather than by dropping
/// the future: pre-send cancels settle `0`, and in-flight cancels abort the
/// request and settle the reserved estimate explicitly.
///
/// # Errors
/// Cancellation, exhaustion of the available formats, or another translation error.
pub async fn probe(active: &ApiActive, cancel: &CancellationToken) -> Result<JsonFormat, ProbeError> {
    probe_until(active, StopMode::AbortOn(cancel)).await
}

/// [`probe`] with explicit cancellation handling via [`StopMode`], without
/// dropping the budgeted translation future.
async fn probe_until(active: &ApiActive, stop: StopMode<'_>) -> Result<JsonFormat, ProbeError> {
    use JsonFormat::{JsonObject, JsonSchema, Text};

    let formats: &[JsonFormat] = match active.config.format {
        JsonSchema => &[JsonSchema, JsonObject, Text],
        JsonObject => &[JsonObject, Text],
        Text => &[Text],
    };
    let page = translator::sample_page();
    for &format in formats {
        if stop.is_stopped() {
            return Err(ProbeError::Cancelled);
        }
        let result = translate_api_until(active, &page, format, stop).await;
        if stop.is_stopped() {
            return Err(ProbeError::Cancelled);
        }
        match result {
            Ok(_) => return Ok(format),
            Err(TranslateError::FormatUnsupported) => {}
            Err(TranslateError::Stopped) => return Err(ProbeError::Cancelled),
            Err(error) => return Err(error.into()),
        }
    }
    Err(ProbeError::NoFormat)
}

/// What the connection check needs from the window and the saved state.
pub struct CheckRequest<'a> {
    /// The API part of the form as typed.
    pub draft: &'a ApiDraft,
    /// The typed key, present exactly when `draft.key == KeyIntent::Replace`.
    pub typed_key: Option<ApiKey>,
    /// The saved API state, for the format and the saved key.
    pub saved: Option<&'a ApiState>,
}

/// Why a connection check could not succeed.
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    /// A form field has an invalid value.
    #[error("{0}")]
    Form(Msg),
    /// No usable API key is available for this HTTPS address.
    #[error("{}", say(&Text::NoApiKeySavedAddressClick))]
    NoKey,
    /// The saved key file could not be read.
    #[error(transparent)]
    Key(#[from] KeyError),
    /// The constructed API configuration failed validation.
    #[error(transparent)]
    Config(#[from] ApiConfigError),
    /// The provider rejected every available format.
    #[error("{}", say(&Text::ProviderAcceptsNoneJsonAnswerFormats))]
    NoFormat,
    /// The check was cancelled before finishing.
    #[error("{}", say(&Text::Cancelled))]
    Cancelled,
    /// The test translation failed.
    #[error(transparent)]
    Translate(#[from] TranslateError),
}

/// Tests the API form as typed using the fixed sample page, without writing
/// configuration or touching workers. Tokens are counted in `budget`.
/// `shutdown` is the app's closing token and is required: there is no check
/// that ignores the app closing.
///
/// Pre-send cancellation on either `cancel` or `shutdown` settles `0` and sends
/// nothing; once a request is in flight, `cancel` lets it finish and settle
/// real usage (sending no later pass) while `shutdown` aborts the request and
/// settles the reserved estimate explicitly.
///
/// # Errors
/// Form validation errors, a missing key, cancellation, or a provider failure.
pub async fn check(
    request: CheckRequest<'_>,
    runtime: &Path,
    client: &Arc<ApiClient>,
    budget: &Arc<Budget>,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<JsonFormat, CheckError> {
    if cancel.is_cancelled() || shutdown.is_cancelled() {
        return Err(CheckError::Cancelled);
    }
    if let Some(issue) = request.draft.issues().into_iter().next() {
        return Err(CheckError::Form(issue.message));
    }
    let url = ApiUrl::parse(&request.draft.url).map_err(|error| CheckError::Config(ApiConfigError::Url(error)))?;
    let canonical = url.as_str();
    let key = match (&url, request.draft.key) {
        (ApiUrl::Loopback(_), _) => {
            drop(request.typed_key);
            KeySource::Saved
        }
        (ApiUrl::Https(_), KeyIntent::Replace) => {
            let key = request.typed_key.ok_or(CheckError::NoKey)?;
            KeySource::Typed(Arc::new(key))
        }
        (ApiUrl::Https(_), KeyIntent::Keep) => {
            drop(request.typed_key);
            let runtime_dir = runtime.to_owned();
            let address = canonical.to_owned();
            let key = tokio::task::spawn_blocking(move || api_key::read(&runtime_dir, &address))
                .await
                .map_err(|error| CheckError::Key(KeyError::Io(std::io::Error::other(error))))??
                .ok_or(CheckError::NoKey)?;
            KeySource::Typed(Arc::new(key))
        }
        (ApiUrl::Https(_), KeyIntent::Forget) => {
            drop(request.typed_key);
            return Err(CheckError::NoKey);
        }
    };
    if cancel.is_cancelled() || shutdown.is_cancelled() {
        return Err(CheckError::Cancelled);
    }
    let same_url = request.saved.map(|api| &api.connection).filter(|connection| connection.url == canonical);
    let provider = if request.draft.provider == Provider::Custom { Provider::of(canonical) } else { request.draft.provider };
    let format = same_url
        .filter(|connection| connection.model == request.draft.model)
        .map_or(provider.format(), |connection| connection.format);
    let saved_cap = request.saved.and_then(|api| api.connection.daily_cap);
    let daily_cap = match (saved_cap, request.draft.daily_cap) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let config = ApiConfig {
        url: canonical.to_owned(),
        model: request.draft.model.clone(),
        format,
        max_tokens: request.draft.max_tokens,
        temperature: same_url.and_then(|connection| connection.temperature),
        daily_cap,
        config_id: api_config::new_config_id(),
    };
    let checked_url = config.check()?;
    let active = ApiActive {
        config,
        url: checked_url,
        key,
        runtime: runtime.to_owned(),
        client: Arc::clone(client),
        budget: Arc::clone(budget),
    };
    probe_until(&active, StopMode::FinishOrAbort { finish: cancel, abort: Some(shutdown) }).await.map_err(|error| match error {
        ProbeError::NoFormat => CheckError::NoFormat,
        ProbeError::Cancelled => CheckError::Cancelled,
        ProbeError::Translate(error) => CheckError::Translate(error),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::TcpListener;
    use tokio::time::timeout;

    use super::*;
    use crate::api_budget::Day;
    use crate::api_config::{ApiConfig, STATE_VERSION, new_config_id};

    fn state(url: String) -> ApiState {
        let config_id = new_config_id();
        ApiState {
            schema_version: STATE_VERSION,
            enabled: true,
            consented_config_id: Some(config_id.clone()),
            connection: ApiConfig {
                url,
                model: "test-model".to_owned(),
                format: JsonFormat::JsonSchema,
                max_tokens: 128,
                temperature: None,
                daily_cap: None,
                config_id,
            },
        }
    }

    #[tokio::test]
    async fn https_without_key_cannot_activate_or_connect() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let state = state(format!("https://{}/v1/chat/completions", listener.local_addr().unwrap()));
        let path = runtime.path().to_owned();
        let result = tokio::task::spawn_blocking(move || {
            let client = Arc::new(ApiClient::new().unwrap());
            let budget = Budget::load(&path, Day::today());
            resolve(&path, &state, &client, &budget)
        }).await.unwrap();

        assert!(matches!(result, Err(ApiOff::NoKey)));
        assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
    }

    #[test]
    fn consent_must_match_the_current_config_id() {
        let runtime = tempfile::tempdir().unwrap();
        let mut state = state("http://127.0.0.1:11434/v1/chat/completions".to_owned());
        state.consented_config_id = Some("a".repeat(32));
        state.connection.config_id = "b".repeat(32);
        let client = Arc::new(ApiClient::new().unwrap());
        let budget = Budget::load(runtime.path(), Day::today());

        assert!(matches!(resolve(runtime.path(), &state, &client, &budget), Err(ApiOff::NotConsented)));
    }

    #[tokio::test]
    async fn check_loopback_succeeds_without_writing_config_and_counts_tokens() {
        use axum::{Json, Router, http::StatusCode, routing::post};
        use serde_json::{Value, json};

        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let content = json!({"translations": [
            {"id": "sample_1", "translated": "Xin chào. Hôm nay trời đẹp quá nhỉ?"},
            {"id": "sample_2", "translated": "Cảm ơn bạn. Hẹn gặp lại vào ngày mai!"}
        ]}).to_string();
        let reply = json!({"choices": [{"message": {"content": content}}], "usage": {"total_tokens": 42}});
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| {
                let reply = reply.clone();
                async move { (StatusCode::OK, Json(reply)) }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let draft = ApiDraft {
            provider: Provider::Custom,
            url: format!("http://{address}/v1/chat/completions"),
            model: "test-model".into(),
            max_tokens: 1024,
            daily_cap: None,
            key: KeyIntent::Keep,
        };
        let client = Arc::new(ApiClient::new().unwrap());
        let budget = Budget::load(runtime.path(), Day::today());
        let request = CheckRequest { draft: &draft, typed_key: None, saved: None };

        let format = timeout(Duration::from_secs(5), check(request, runtime.path(), &client, &budget, &CancellationToken::new(), &CancellationToken::new()))
            .await
            .unwrap()
            .unwrap();
        server.abort();

        assert_eq!(format, JsonFormat::JsonSchema);
        assert!(!runtime.path().join(api_config::FILE).exists());
        assert!(!runtime.path().join(api_key::FILE).exists());
        assert!(!runtime.path().join("save-journal.json").exists());
        assert_eq!(budget.usage(Day::today()).used, 42);
    }

    #[tokio::test]
    async fn check_form_issue_returns_form_without_connecting() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let draft = ApiDraft {
            provider: Provider::Custom,
            url: format!("http://{address}/v1/chat/completions"),
            model: String::new(),
            max_tokens: 1024,
            daily_cap: None,
            key: KeyIntent::Keep,
        };
        let client = Arc::new(ApiClient::new().unwrap());
        let budget = Budget::load(runtime.path(), Day::today());
        let request = CheckRequest { draft: &draft, typed_key: None, saved: None };

        let result = check(request, runtime.path(), &client, &budget, &CancellationToken::new(), &CancellationToken::new()).await;
        assert!(matches!(result, Err(CheckError::Form(_))));
        assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
    }

    #[tokio::test]
    async fn check_https_keep_without_saved_key_returns_no_key_without_connecting() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let draft = ApiDraft {
            provider: Provider::Custom,
            url: format!("https://{address}/v1/chat/completions"),
            model: "test-model".into(),
            max_tokens: 1024,
            daily_cap: None,
            key: KeyIntent::Keep,
        };
        let client = Arc::new(ApiClient::new().unwrap());
        let budget = Budget::load(runtime.path(), Day::today());
        let request = CheckRequest { draft: &draft, typed_key: None, saved: None };

        let result = check(request, runtime.path(), &client, &budget, &CancellationToken::new(), &CancellationToken::new()).await;
        assert!(matches!(result, Err(CheckError::NoKey)));
        assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
    }

    #[tokio::test]
    async fn check_https_keep_with_other_address_key_returns_no_key_and_keeps_file() {
        let runtime = tempfile::tempdir().unwrap();
        let ApiUrl::Https(other) = ApiUrl::parse("https://other.example/v1/chat/completions").unwrap() else {
            panic!("expected https");
        };
        api_key::store(runtime.path(), &other, &ApiKey::new("sk-other-0123456789").unwrap()).unwrap();
        let key_file = runtime.path().join(api_key::FILE);
        let before = std::fs::read(&key_file).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let draft = ApiDraft {
            provider: Provider::Custom,
            url: format!("https://{address}/v1/chat/completions"),
            model: "test-model".into(),
            max_tokens: 1024,
            daily_cap: None,
            key: KeyIntent::Keep,
        };
        let client = Arc::new(ApiClient::new().unwrap());
        let budget = Budget::load(runtime.path(), Day::today());
        let request = CheckRequest { draft: &draft, typed_key: None, saved: None };

        let result = check(request, runtime.path(), &client, &budget, &CancellationToken::new(), &CancellationToken::new()).await;
        assert!(matches!(result, Err(CheckError::NoKey)));
        assert_eq!(std::fs::read(&key_file).unwrap(), before, "key for another address must stay untouched");
        assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
    }

    #[tokio::test]
    async fn check_respects_stricter_saved_cap_without_connecting() {
        use crate::api_budget::BudgetError;

        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let budget = Budget::load(runtime.path(), Day::today());
        budget.reserve(100, None, Day::today()).unwrap().settle(Some(100)).unwrap();

        let mut saved = state("https://api.openai.com/v1/chat/completions".to_owned());
        saved.connection.daily_cap = Some(100);
        let draft = ApiDraft {
            provider: Provider::Custom,
            url: format!("http://{address}/v1/chat/completions"),
            model: "test-model".into(),
            max_tokens: 1024,
            daily_cap: None,
            key: KeyIntent::Keep,
        };
        let client = Arc::new(ApiClient::new().unwrap());
        let request = CheckRequest { draft: &draft, typed_key: None, saved: Some(&saved) };

        let result = check(request, runtime.path(), &client, &budget, &CancellationToken::new(), &CancellationToken::new()).await;
        assert!(matches!(result, Err(CheckError::Translate(TranslateError::Budget(BudgetError::Cap { cap: 100 })))));
        assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
    }

    #[tokio::test]
    async fn check_cancelled_token_returns_cancelled_without_connecting() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let draft = ApiDraft {
            provider: Provider::Custom,
            url: format!("http://{address}/v1/chat/completions"),
            model: "test-model".into(),
            max_tokens: 1024,
            daily_cap: None,
            key: KeyIntent::Keep,
        };
        let client = Arc::new(ApiClient::new().unwrap());
        let budget = Budget::load(runtime.path(), Day::today());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let request = CheckRequest { draft: &draft, typed_key: None, saved: None };

        let result = check(request, runtime.path(), &client, &budget, &cancel, &CancellationToken::new()).await;
        assert!(matches!(result, Err(CheckError::Cancelled)));
        assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
    }

    /// A check cancelled while its first request is in flight: that request is
    /// answered and settled, and none of the follow-ups (another format, a
    /// repair, a second try in the right language) is sent.
    #[tokio::test]
    async fn check_cancelled_in_flight_sends_no_other_request() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::{Json, Router, http::StatusCode, routing::post};
        use serde_json::{Value, json};

        let bad_json = json!({"choices": [{"message": {"content": "not json"}}], "usage": {"total_tokens": 42}});
        let english = json!({"translations": [{"id": "sample_1", "translated": "Good morning everyone, the weather outside is really wonderful today and I would like to take a long walk along the river before we have lunch together."}, {"id": "sample_2", "translated": "Thank you very much for your help this afternoon, it was a great pleasure to work with you, and I hope that we will see each other again tomorrow morning."}]}).to_string();
        let wrong = json!({"choices": [{"message": {"content": english}}], "usage": {"total_tokens": 42}});
        let vietnamese = json!({"translations": [
            {"id": "sample_1", "translated": "Xin chào. Hôm nay trời đẹp quá nhỉ?"},
            {"id": "sample_2", "translated": "Cảm ơn bạn. Hẹn gặp lại vào ngày mai!"}
        ]}).to_string();
        let good = json!({"choices": [{"message": {"content": vietnamese}}], "usage": {"total_tokens": 42}});
        for (status, reply, used, others) in [
            (StatusCode::OK, good, 42, 0),
            (StatusCode::BAD_REQUEST, json!({"error": {"param": "response_format"}}), 0, 2),
            (StatusCode::OK, bad_json, 42, 1),
            (StatusCode::OK, wrong, 42, 1),
        ] {
            for stopped in [true, false] {
                let runtime = tempfile::tempdir().unwrap();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let cancel = CancellationToken::new();
                let requests = Arc::new(AtomicUsize::new(0));
                let app = Router::new().route("/v1/chat/completions", {
                    let (reply, cancel, requests) = (reply.clone(), cancel.clone(), Arc::clone(&requests));
                    post(move |Json(_body): Json<Value>| {
                        requests.fetch_add(1, Ordering::SeqCst);
                        if stopped {
                            cancel.cancel();
                        }
                        let reply = reply.clone();
                        async move { (status, Json(reply)) }
                    })
                });
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let draft = ApiDraft {
                    provider: Provider::Custom,
                    url: format!("http://{address}/v1/chat/completions"),
                    model: "test-model".into(),
                    max_tokens: 1024,
                    daily_cap: None,
                    key: KeyIntent::Keep,
                };
                let client = Arc::new(ApiClient::new().unwrap());
                let budget = Budget::load(runtime.path(), Day::today());
                let request = CheckRequest { draft: &draft, typed_key: None, saved: None };
                let result = timeout(Duration::from_secs(10), check(request, runtime.path(), &client, &budget, &cancel, &CancellationToken::new())).await.unwrap();
                server.abort();
                let sent = requests.load(Ordering::SeqCst);
                if stopped {
                    assert!(matches!(result, Err(CheckError::Cancelled)), "{status} {reply}: {result:?}");
                    assert_eq!(sent, 1, "{status} {reply}");
                    let usage = budget.usage(Day::today());
                    assert_eq!((usage.used, usage.estimated), (used, false), "{status} {reply}: the real usage is settled");
                } else {
                    // The control: without a cancel, the follow-ups do happen.
                    assert_eq!(result.is_ok(), others == 0, "{status} {reply}: {result:?}");
                    assert_eq!(sent, 1 + others, "{status} {reply}");
                }
            }
        }
    }

    #[tokio::test]
    async fn typed_key_endpoint_returns_https_key_without_reading_disk() {
        use crate::api_client::Endpoint;

        let runtime = tempfile::tempdir().unwrap();
        let url = "https://api.example.com/v1/chat/completions";
        let config = ApiConfig {
            url: url.into(),
            model: "test-model".into(),
            format: JsonFormat::JsonSchema,
            max_tokens: 1024,
            temperature: None,
            daily_cap: None,
            config_id: new_config_id(),
        };
        let key_text = "sk-typed-test-0123456789";
        let active = ApiActive {
            url: config.check().unwrap(),
            config,
            key: KeySource::Typed(Arc::new(ApiKey::new(key_text).unwrap())),
            runtime: runtime.path().to_owned(),
            client: Arc::new(ApiClient::new().unwrap()),
            budget: Budget::load(runtime.path(), Day::today()),
        };

        assert!(!format!("{:?}", active.key).contains(key_text));
        assert!(!runtime.path().join(api_key::FILE).exists());
        match active.endpoint().await.unwrap() {
            Endpoint::Https { url: got_url, key } => {
                assert_eq!(got_url.as_str(), url);
                assert_eq!(key.expose(), key_text);
            }
            Endpoint::Loopback { .. } => panic!("expected an HTTPS endpoint"),
        }
    }
}
