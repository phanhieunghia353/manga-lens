//! Chat completion requests to the user's API.
//!
//! - One client of its own, from [`crate::tls::builder`]: no proxy, no
//!   redirects, certificate checks that cannot be turned off; 180 s per
//!   request, 10 s to connect.
//! - The key goes only to the address it was saved for: [`Endpoint::Https`]
//!   carries it, [`Endpoint::Loopback`] has no room for one. The header is
//!   marked sensitive.
//! - A 3xx is an error: `Location` is never read and nothing is sent again.
//! - Answers are at most [`LIMIT`] bytes.
//! - Error messages are built from the HTTP status and a fixed list of known
//!   error codes only; the provider's own words are never shown, logged or
//!   kept, since a gateway may put the key in them.
//! - An answer containing the key is refused, success included: as raw
//!   bytes, in any JSON string once unescaped (also a JSON text inside one,
//!   such as `content`), or in base64. Other encodings are not looked for: a
//!   provider that wants the key already has it; this only keeps it out of a
//!   translation drawn on a web page.
//!
//! Not wiped: the copy of `Bearer <key>` inside reqwest/hyper's header
//! buffers, which this crate cannot reach. A full memory dump of the process
//! can therefore hold the key while a request is sent.

use crate::text::{Text, arg, say};
use std::time::Duration;

use base64::Engine as _;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::Value;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::api_key::{ApiKey, HttpsUrl, LoopbackUrl};

/// Largest answer read from the provider.
pub const LIMIT: usize = 2 * 1024 * 1024;
/// A whole request, from connecting to the last byte of the answer.
pub const TIMEOUT: Duration = Duration::from_secs(180);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Where a request goes, and the key it may carry.
pub enum Endpoint {
    Https { url: HttpsUrl, key: ApiKey },
    /// An app on this machine: never a key.
    Loopback { url: LoopbackUrl },
}

impl Endpoint {
    fn url(&self) -> &str {
        match self {
            Self::Https { url, .. } => url.as_str(),
            Self::Loopback { url } => url.as_str(),
        }
    }

    fn key(&self) -> Option<&ApiKey> {
        match self {
            Self::Https { key, .. } => Some(key),
            Self::Loopback { .. } => None,
        }
    }

    /// The host, for "Text is sent to …".
    #[must_use]
    pub fn host(&self) -> &str {
        match self {
            Self::Https { url, .. } => url.host(),
            Self::Loopback { url } => url.host(),
        }
    }
}

/// Why a request failed. Built only from the status and known codes.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ApiError {
    #[error("{}", say(&Text::CouldNotConnectProvider))]
    Connect,
    #[error("{}", say(&Text::ProviderDidNotAnswerWithinSeconds))]
    Timeout,
    #[error("{}", say(&Text::ConnectionProviderBrokeOff))]
    Network,
    #[error("{}", say(&Text::ProviderRedirectedAnotherAddressHttpApp { status: arg(&.status) }))]
    Redirect { status: u16 },
    #[error("{}", say(&Text::ProviderSAnswerLargerThanMb))]
    TooLarge,
    #[error("{}", say(&Text::KeyWrongNotAllowedHttp { status: arg(&.status) }))]
    Unauthorized { status: u16 },
    #[error("{}", say(&Text::ProviderHasNoSuchModelAddress { status: arg(&.status) }))]
    NotFound { status: u16 },
    #[error("{}", say(&Text::ProviderDoesNotKnowModelName { status: arg(&.status) }))]
    UnknownModel { status: u16 },
    #[error("{}", say(&Text::ProviderDoesNotAcceptAppS))]
    MaxTokens,
    #[error("{}", say(&Text::ProviderLimitingRateHttpTryAgain))]
    RateLimited,
    #[error("{}", say(&Text::AccountAtProviderOutQuotaCredit))]
    Quota,
    #[error("{}", say(&Text::ProviderRefusedTranslateContent))]
    Refused,
    #[error("{}", say(&Text::ModelDoesNotSupportJsonAnswer))]
    FormatUnsupported,
    #[error("{}", say(&Text::ProviderReportedInvalidRequestHttp { status: arg(&.status) }))]
    BadRequest { status: u16 },
    #[error("{}", say(&Text::ProviderHadErrorHttpTryAgain { status: arg(&.status) }))]
    Server { status: u16 },
    #[error("{}", say(&Text::ProviderAnsweredWithUnexpectedStatusHttp { status: arg(&.status) }))]
    Status { status: u16 },
    #[error("{}", say(&Text::ProviderDidNotAnswerWithJson))]
    Json,
    #[error("{}", say(&Text::ProviderSAnswerContainedYourKey))]
    KeyEcho,
    #[error("{}", say(&Text::CouldNotSetUpHttps))]
    Setup,
    /// The job was stopped, or the app closed, before the request was sent.
    #[error("{}", say(&Text::StoppedBeforeSending))]
    Stopped,
}

impl ApiError {
    /// Explicit, pre-generation rejections only; anything ambiguous keeps the
    /// estimate.
    #[must_use]
    pub const fn rejected_before_work(&self) -> bool {
        match self {
            Self::Connect
            | Self::Unauthorized { .. }
            | Self::NotFound { .. }
            | Self::UnknownModel { .. }
            | Self::MaxTokens
            | Self::RateLimited
            | Self::Quota
            | Self::FormatUnsupported
            | Self::Stopped => true,
            Self::BadRequest { status } => matches!(*status, 400 | 413 | 422),
            Self::Redirect { .. }
            | Self::Timeout
            | Self::Network
            | Self::TooLarge
            | Self::Refused
            | Self::Server { .. }
            | Self::Status { .. }
            | Self::Json
            | Self::KeyEcho
            | Self::Setup => false,
        }
    }
}

/// Error codes that name a refusal of the content, in `error.code`,
/// `error.type` or Azure's `error.innererror.code`, compared without case.
const REFUSAL_CODES: [&str; 5] = ["content_policy_violation", "content_filter", "moderation_blocked", "responsibleaipolicyviolation", "safety"];

/// Classifies a failed answer without including any provider text in the error.
/// 451 (unavailable for legal reasons) is a refusal too.
fn classify(status: u16, body: &[u8]) -> ApiError {
    let error = serde_json::from_slice::<Value>(body).ok().and_then(|value| value.get("error").cloned());
    let field = |pointer: &str| error.as_ref().and_then(|error| error.pointer(pointer)).and_then(Value::as_str).map(str::to_ascii_lowercase);
    let (code, kind, inner, param, message) = (field("/code"), field("/type"), field("/innererror/code"), field("/param"), field("/message"));
    let names = |list: &[&str]| [&code, &kind, &inner].into_iter().flatten().any(|value| list.contains(&value.as_str()));
    if status == 451 || names(&REFUSAL_CODES) {
        return ApiError::Refused;
    }
    // A timeout, conflict or closed request (408, 409, 499) says nothing about
    // whether the provider worked: never a quota answer, whatever its body claims.
    if status == 402 || (names(&["insufficient_quota"]) && matches!(status, 400..=407 | 410..=498)) {
        return ApiError::Quota;
    }
    let model_code = names(&["model_not_found", "invalid_model"]);
    let format_param = param.as_deref() == Some("response_format");
    let tokens_param = matches!(param.as_deref(), Some("max_tokens" | "max_completion_tokens"));
    let format_text = message.as_deref().is_some_and(|text| text.contains("response_format") || text.contains("json_schema"));
    let tokens_text = message.as_deref().is_some_and(|text| text.contains("max_tokens") || text.contains("max_completion_tokens"));
    let model_text = message.as_deref().is_some_and(|text| {
        ["not a valid model", "model not found", "no such model", "unknown model", "invalid model"].iter().any(|needle| text.contains(needle))
            || (text.contains("the model") && text.contains("does not exist"))
    });
    match status {
        400 | 404 | 422 if model_code => ApiError::UnknownModel { status },
        400 | 422 if format_param => ApiError::FormatUnsupported,
        400 | 422 if tokens_param => ApiError::MaxTokens,
        400 | 422 if format_text => ApiError::FormatUnsupported,
        400 | 422 if tokens_text => ApiError::MaxTokens,
        400 | 404 | 422 if model_text => ApiError::UnknownModel { status },
        401 | 403 => ApiError::Unauthorized { status },
        404 => ApiError::NotFound { status },
        429 => ApiError::RateLimited,
        400..=499 => ApiError::BadRequest { status },
        500..=599 => ApiError::Server { status },
        _ => ApiError::Status { status },
    }
}

fn network(error: &reqwest::Error) -> ApiError {
    if error.is_timeout() {
        ApiError::Timeout
    } else if error.is_connect() {
        ApiError::Connect
    } else {
        ApiError::Network
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// The key as it may appear: itself, and its base64 forms.
fn forms(key: &ApiKey) -> Vec<Zeroizing<String>> {
    let raw = key.expose().as_bytes();
    let engines = [&base64::engine::general_purpose::STANDARD, &base64::engine::general_purpose::STANDARD_NO_PAD, &base64::engine::general_purpose::URL_SAFE, &base64::engine::general_purpose::URL_SAFE_NO_PAD];
    std::iter::once(Zeroizing::new(key.expose().to_owned())).chain(engines.into_iter().map(|engine| Zeroizing::new(engine.encode(raw)))).collect()
}

/// Whether `value` carries one of `forms` in any string, an object key, or
/// a JSON text inside a string (two levels down, as `content` holds one).
fn mentions(value: &Value, forms: &[Zeroizing<String>], depth: u8) -> bool {
    let found = |text: &str| forms.iter().any(|form| text.contains(form.as_str()));
    match value {
        Value::String(text) => {
            // The translator strips a Markdown fence before parsing (translator::strip_fence):
            // read the reply the same way, so an escaped key inside a fenced reply is decoded here too.
            let inner = |candidate: &str| serde_json::from_str::<Value>(candidate).ok().filter(|inner| inner.is_object() || inner.is_array());
            found(text)
                || (depth > 0 && [text.as_str(), crate::translator::strip_fence(text)].into_iter().filter_map(inner).any(|inner| mentions(&inner, forms, depth - 1)))
        }
        Value::Array(items) => items.iter().any(|item| mentions(item, forms, depth)),
        Value::Object(map) => map.iter().any(|(name, item)| found(name) || mentions(item, forms, depth)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// The client for the user's API.
pub struct ApiClient {
    http: reqwest::Client,
}

impl ApiClient {
    /// # Errors
    /// [`ApiError::Setup`] when the TLS configuration cannot be made.
    pub fn new() -> Result<Self, ApiError> {
        Self::with_timeout(TIMEOUT)
    }

    fn with_timeout(timeout: Duration) -> Result<Self, ApiError> {
        let http = crate::tls::builder()
            .map_err(|_| ApiError::Setup)?
            .timeout(timeout)
            .connect_timeout(CONNECT_TIMEOUT.min(timeout))
            .user_agent("Manga Lens")
            .build()
            .map_err(|_| ApiError::Setup)?;
        Ok(Self { http })
    }

    /// Sends one chat completion `body` to `endpoint`, or nothing once
    /// `stopped` says so: asked after the request is built, right before it is
    /// handed to the network, so a Stop or the app closing while the JSON is
    /// encoded sends nothing. There is no request without `stopped`.
    ///
    /// # Errors
    /// An [`ApiError`]; never one carrying the provider's words.
    /// [`ApiError::Stopped`] when nothing was sent.
    pub async fn complete(&self, endpoint: &Endpoint, body: &Value, stopped: &(dyn Fn() -> bool + Sync)) -> Result<Value, ApiError> {
        self.post(endpoint.url(), endpoint.key(), body, stopped).await
    }

    /// The one request path. `key` comes only from an [`Endpoint`]
    /// (tests also give one to an `http` server on loopback). `stopped` is
    /// asked once the request is built, right before sending.
    async fn post(&self, url: &str, key: Option<&ApiKey>, body: &Value, stopped: &(dyn Fn() -> bool + Sync)) -> Result<Value, ApiError> {
        let mut request = self.http.post(url).json(body);
        if let Some(key) = key {
            let bearer = Zeroizing::new(format!("Bearer {}", key.expose()));
            let mut value = HeaderValue::from_str(&bearer).map_err(|_| ApiError::Setup)?;
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        if stopped() {
            return Err(ApiError::Stopped);
        }
        let mut response = request.send().await.map_err(|error| network(&error))?;
        let status = response.status();
        if status.is_redirection() {
            // Dropped unread: Location is not looked at, nothing is sent again.
            return Err(ApiError::Redirect { status: status.as_u16() });
        }
        let limit = u64::try_from(LIMIT).unwrap_or(u64::MAX);
        if response.content_length().is_some_and(|length| length > limit) {
            return Err(ApiError::TooLarge);
        }
        let mut answer = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| network(&error))? {
            if answer.len().saturating_add(chunk.len()) > LIMIT {
                return Err(ApiError::TooLarge);
            }
            answer.extend_from_slice(&chunk);
        }
        let forms = key.map(forms).unwrap_or_default();
        if forms.iter().any(|form| contains(&answer, form.as_bytes())) {
            tracing::warn!(status = status.as_u16(), "the provider's answer contained the key; dropped");
            return Err(ApiError::KeyEcho);
        }
        if !status.is_success() {
            let error = classify(status.as_u16(), &answer);
            tracing::warn!(status = status.as_u16(), %error, "the provider answered with an error");
            return Err(error);
        }
        let value: Value = serde_json::from_slice(&answer).map_err(|_| ApiError::Json)?;
        // Escaped JSON hides the key from the byte check above.
        if mentions(&value, &forms, 2) {
            tracing::warn!("the provider's answer contained the key once decoded; dropped");
            return Err(ApiError::KeyEcho);
        }
        // Some gateways answer 200 with an error and no choices.
        if value.get("error").is_some() && value.get("choices").is_none() {
            let error = classify(status.as_u16(), &answer);
            let error = if matches!(error, ApiError::Refused) { error } else { ApiError::BadRequest { status: status.as_u16() } };
            tracing::warn!(status = status.as_u16(), %error, "the provider answered 200 with an error");
            return Err(error);
        }
        Ok(value)
    }
}


#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::JoinHandle;

    use super::*;
    use crate::api_key::ApiUrl;

    const KEY: &str = "sk-test-LEAK-0123456789abcdef";

    /// A server on 127.0.0.1 that answers one request with `response` and
    /// returns what it received (head and body).
    fn serve_once(response: Vec<u8>) -> (u16, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut received = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                received.extend_from_slice(buffer.get(..read).unwrap());
                let text = String::from_utf8_lossy(&received).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length: ").map(|n| n.trim().parse::<usize>().unwrap())).unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
                if read == 0 {
                    break;
                }
            }
            // The client may hang up first (an answer over the limit): not an error here.
            let _written = stream.write_all(&response);
            String::from_utf8_lossy(&received).to_string()
        });
        (port, server)
    }

    fn reply(status: &str, body: &str) -> Vec<u8> {
        format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
    }

    fn loopback(port: u16) -> Endpoint {
        match ApiUrl::parse(&format!("http://127.0.0.1:{port}/v1/chat/completions")).unwrap() {
            ApiUrl::Loopback(url) => Endpoint::Loopback { url },
            ApiUrl::Https(_) => panic!("an http address"),
        }
    }

    fn body() -> Value {
        serde_json::json!({"model": "m", "messages": [{"role": "user", "content": "テキスト"}]})
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_comes_back_and_the_key_goes_only_with_https() {
        let client = ApiClient::new().unwrap();
        let (port, server) = serve_once(reply("200 OK", r#"{"choices":[]}"#));
        let answer = client.complete(&loopback(port), &body(), &|| false).await.unwrap();
        assert_eq!(answer, serde_json::json!({"choices": []}));
        let request = server.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("post /v1/chat/completions "), "{request}");
        assert!(!request.contains("authorization"), "no key to an app on this machine");
        assert!(request.contains("user-agent: manga lens"));

        // The private path with a key, as an https endpoint sends it.
        let (port, server) = serve_once(reply("200 OK", "{}"));
        let key = ApiKey::new(KEY).unwrap();
        client.post(&format!("http://127.0.0.1:{port}/v1/chat/completions"), Some(&key), &body(), &|| false).await.unwrap();
        assert!(server.join().unwrap().contains(&format!("authorization: Bearer {KEY}")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_redirect_is_an_error_and_the_other_host_gets_nothing() {
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let other_port = other.local_addr().unwrap().port();
        for status in ["301 Moved Permanently", "302 Found", "307 Temporary Redirect", "308 Permanent Redirect"] {
            let location = format!("HTTP/1.1 {status}\r\nLocation: http://127.0.0.1:{other_port}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let (port, server) = serve_once(location.into_bytes());
            let error = ApiClient::new().unwrap().complete(&loopback(port), &body(), &|| false).await.unwrap_err();
            assert!(matches!(error, ApiError::Redirect { .. }), "{status}: {error:?}");
            server.join().unwrap();
        }
        assert!(other.accept().is_err(), "the redirect target was never contacted");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn answers_over_two_megabytes_are_refused() {
        let client = ApiClient::new().unwrap();
        let declared = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", LIMIT + 1).into_bytes();
        let (port, server) = serve_once(declared);
        assert_eq!(client.complete(&loopback(port), &body(), &|| false).await.unwrap_err(), ApiError::TooLarge);
        server.join().unwrap();
        // No length given: counted while reading.
        let mut chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for _ in 0..3 {
            chunked.extend_from_slice(format!("{:x}\r\n", 1024 * 1024).as_bytes());
            chunked.extend(std::iter::repeat_n(b'a', 1024 * 1024));
            chunked.extend_from_slice(b"\r\n");
        }
        chunked.extend_from_slice(b"0\r\n\r\n");
        let (port, server) = serve_once(chunked);
        assert_eq!(client.complete(&loopback(port), &body(), &|| false).await.unwrap_err(), ApiError::TooLarge);
        server.join().unwrap();
        // Exactly at the limit: accepted.
        let padding = LIMIT - r#"{"p":""}"#.len();
        let exact = format!(r#"{{"p":"{}"}}"#, "a".repeat(padding));
        assert_eq!(exact.len(), LIMIT);
        let (port, server) = serve_once(reply("200 OK", &exact));
        assert!(client.complete(&loopback(port), &body(), &|| false).await.is_ok());
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn errors_come_from_the_status_and_known_codes_never_from_the_provider() {
        let client = ApiClient::new().unwrap();
        let leak = format!(r#"{{"error":{{"message":"Incorrect API key provided: {KEY}","type":"invalid_request_error","code":"invalid_api_key"}}}}"#);
        for (status, answer, expected) in [
            ("401 Unauthorized", leak.as_str(), ApiError::Unauthorized { status: 401 }),
            ("402 Payment Required", "{}", ApiError::Quota),
            ("403 Forbidden", "{}", ApiError::Unauthorized { status: 403 }),
            ("404 Not Found", "not json", ApiError::NotFound { status: 404 }),
            ("400 Bad Request", "{}", ApiError::BadRequest { status: 400 }),
            ("400 Bad Request", r#"{"error":{"code":"model_not_found","message":"x"}}"#, ApiError::UnknownModel { status: 400 }),
            ("400 Bad Request", r#"{"error":{"code":"model_not_found","message":"... response_format ..."}}"#, ApiError::UnknownModel { status: 400 }),
            ("400 Bad Request", r#"{"error":{"message":"test is not a valid model ID","code":400}}"#, ApiError::UnknownModel { status: 400 }),
            ("404 Not Found", r#"{"error":{"message":"The model `x` does not exist or you do not have access to it.","code":"model_not_found"}}"#, ApiError::UnknownModel { status: 404 }),
            ("404 Not Found", r#"{"error":{"message":"The endpoint /v1/models/chat/completions does not exist"}}"#, ApiError::NotFound { status: 404 }),
            ("400 Bad Request", r#"{"error":{"message":"Invalid max_tokens value, the valid range of max_tokens is [1, 8192]","type":"invalid_request_error"}}"#, ApiError::MaxTokens),
            ("422 Unprocessable Entity", r#"{"error":{"param":"max_completion_tokens"}}"#, ApiError::MaxTokens),
            ("429 Too Many Requests", r#"{"error":{"message":"slow down"}}"#, ApiError::RateLimited),
            ("429 Too Many Requests", r#"{"error":{"code":"insufficient_quota"}}"#, ApiError::Quota),
            ("408 Request Timeout", r#"{"error":{"code":"insufficient_quota"}}"#, ApiError::BadRequest { status: 408 }),
            ("409 Conflict", r#"{"error":{"code":"insufficient_quota"}}"#, ApiError::BadRequest { status: 409 }),
            ("499 Client Closed Request", r#"{"error":{"type":"insufficient_quota"}}"#, ApiError::BadRequest { status: 499 }),
            ("403 Forbidden", r#"{"error":{"code":"insufficient_quota"}}"#, ApiError::Quota),
            ("400 Bad Request", r#"{"error":{"code":"content_policy_violation"}}"#, ApiError::Refused),
            ("400 Bad Request", r#"{"error":{"type":"content_filter"}}"#, ApiError::Refused),
            ("400 Bad Request", r#"{"error":{"param":"response_format"}}"#, ApiError::FormatUnsupported),
            ("400 Bad Request", r#"{"error":{"param":"response_format","message":"model not found"}}"#, ApiError::FormatUnsupported),
            ("400 Bad Request", r#"{"error":{"message":"This response_format type is unavailable now","type":"invalid_request_error"}}"#, ApiError::FormatUnsupported),
            ("422 Unprocessable Entity", r#"{"error":{"message":"JSON_SCHEMA is unavailable"}}"#, ApiError::FormatUnsupported),
            ("400 Bad Request", r#"{"error":{"message":"A required input is missing"}}"#, ApiError::BadRequest { status: 400 }),
            ("401 Unauthorized", r#"{"error":{"message":"json_schema is unavailable"}}"#, ApiError::Unauthorized { status: 401 }),
            ("422 Unprocessable Entity", r#"{"error":{"param":"messages"}}"#, ApiError::BadRequest { status: 422 }),
            ("500 Internal Server Error", "<html>boom</html>", ApiError::Server { status: 500 }),
            ("503 Service Unavailable", "", ApiError::Server { status: 503 }),
            ("503 Service Unavailable", r#"{"error":{"code":"insufficient_quota"}}"#, ApiError::Server { status: 503 }),
            ("200 OK", "not json", ApiError::Json),
            ("451 Unavailable For Legal Reasons", "{}", ApiError::Refused),
            ("400 Bad Request", r#"{"error":{"code":"content_filter","innererror":{"code":"ResponsibleAIPolicyViolation"}}}"#, ApiError::Refused),
            ("400 Bad Request", r#"{"error":{"code":"x","innererror":{"code":"ResponsibleAIPolicyViolation"}}}"#, ApiError::Refused),
            ("200 OK", r#"{"error":{"code":"content_policy_violation","message":"no"}}"#, ApiError::Refused),
            ("200 OK", r#"{"error":{"message":"gateway says no"}}"#, ApiError::BadRequest { status: 200 }),
        ] {
            let (port, server) = serve_once(reply(status, answer));
            let error = client.complete(&loopback(port), &body(), &|| false).await.unwrap_err();
            assert_eq!(error, expected, "{status} {answer}");
            // Both languages are fixed text in tr!; the one in force is checked here.
            let shown = error.to_string();
            assert!(
                !shown.contains(KEY)
                    && !shown.contains("Incorrect")
                    && !shown.contains("slow down")
                    && !shown.contains("boom")
                    && !shown.contains("test is not a valid")
                    && !shown.contains("does not exist")
                    && !shown.contains("[1, 8192]")
                    && !shown.contains("/v1/models/"),
                "{shown}"
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn rejected_before_work_covers_every_error_variant() {
        for error in [
            ApiError::Connect,
            ApiError::Unauthorized { status: 401 },
            ApiError::NotFound { status: 404 },
            ApiError::UnknownModel { status: 400 },
            ApiError::MaxTokens,
            ApiError::RateLimited,
            ApiError::Quota,
            ApiError::FormatUnsupported,
            ApiError::Stopped,
            ApiError::BadRequest { status: 400 },
            ApiError::BadRequest { status: 413 },
            ApiError::BadRequest { status: 422 },
        ] {
            assert!(error.rejected_before_work(), "{error:?}");
        }
        for error in [
            ApiError::Redirect { status: 302 },
            ApiError::Timeout,
            ApiError::Network,
            ApiError::TooLarge,
            ApiError::Refused,
            ApiError::BadRequest { status: 200 },
            ApiError::BadRequest { status: 408 },
            ApiError::BadRequest { status: 409 },
            ApiError::BadRequest { status: 499 },
            ApiError::Server { status: 500 },
            ApiError::Server { status: 503 },
            ApiError::Status { status: 600 },
            ApiError::Json,
            ApiError::KeyEcho,
            ApiError::Setup,
        ] {
            assert!(!error.rejected_before_work(), "{error:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_that_echoes_the_key_is_dropped() {
        let client = ApiClient::new().unwrap();
        let key = ApiKey::new(KEY).unwrap();
        // The key with every character as a JSON \u escape: invisible to a byte search.
        let escape = |prefix: &str| {
            KEY.chars().fold(String::new(), |mut out, c| {
                write!(out, "{prefix}u{:04x}", u32::from(c)).unwrap();
                out
            })
        };
        let escaped = escape("\\");
        let doubly = escape("\\\\");
        let base64 = base64::engine::general_purpose::STANDARD.encode(KEY);
        for (status, answer) in [
            ("200 OK", format!(r#"{{"choices":[{{"message":{{"content":"{{\"translations\":{{\"1\":\"{KEY}\"}}}}"}}}}]}}"#)),
            ("400 Bad Request", format!(r#"{{"error":{{"message":"{KEY}"}}}}"#)),
            ("200 OK", format!(r#"{{"choices":[{{"message":{{"content":"{escaped}"}}}}]}}"#)),
            // Inside content, itself a JSON text: escaped one level deeper.
            ("200 OK", format!(r#"{{"choices":[{{"message":{{"content":"{{\"translations\":{{\"1\":\"{doubly}\"}}}}"}}}}]}}"#)),
            ("200 OK", format!(r#"{{"choices":[{{"message":{{"content":"{base64}"}}}}]}}"#)),
            ("200 OK", format!(r#"{{"choices":[],"{escaped}":1}}"#)),
            // A Markdown-fenced JSON reply, as translator::strip_fence reads it.
            ("200 OK", format!(r#"{{"choices":[{{"message":{{"content":"```json\n{{\"translations\":{{\"1\":\"{doubly}\"}}}}\n```"}}}}]}}"#)),
        ] {
            let (port, server) = serve_once(reply(status, &answer));
            let error = client.post(&format!("http://127.0.0.1:{port}/v1/chat/completions"), Some(&key), &body(), &|| false).await.unwrap_err();
            assert_eq!(error, ApiError::KeyEcho, "{status} {answer}");
            server.join().unwrap();
        }
        // Without the key nothing is dropped.
        let (port, server) = serve_once(reply("200 OK", r#"{"choices":[{"message":{"content":"sk-test-LEAK"}}]}"#));
        assert!(client.post(&format!("http://127.0.0.1:{port}/v1/chat/completions"), Some(&key), &body(), &|| false).await.is_ok(), "a prefix of the key is not the key");
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_that_stops_halfway_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stalled = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 4096];
            let _read = stream.read(&mut buffer);
            let _written = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"choi");
            std::thread::sleep(Duration::from_secs(3));
        });
        let quick = ApiClient::with_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(quick.complete(&loopback(port), &body(), &|| false).await.unwrap_err(), ApiError::Timeout);
        stalled.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_provider_times_out_and_an_absent_one_is_a_connect_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&accepted);
        let silent = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            seen.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(3));
            drop(stream);
        });
        let quick = ApiClient::with_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(quick.complete(&loopback(port), &body(), &|| false).await.unwrap_err(), ApiError::Timeout);
        silent.join().unwrap();
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        // A socket that is bound but never listens holds the port, so no other
        // test can take it, and every connection to it is refused. (Freeing a
        // listener's port instead lets a parallel test bind it in between, and
        // the request then hangs until it times out.) Windows retries a refused
        // loopback connection for about 2 s, so this one uses the normal timeout.
        let reserved = tokio::net::TcpSocket::new_v4().unwrap();
        reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed = reserved.local_addr().unwrap().port();
        assert_eq!(ApiClient::new().unwrap().complete(&loopback(closed), &body(), &|| false).await.unwrap_err(), ApiError::Connect);
        drop(reserved);
    }

    /// `complete` stops before sending when `stopped()` is
    /// `true` and sends normally when `stopped()` is `false`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn complete_until_stops_before_sending_and_succeeds_when_not_stopped() {
        let client = ApiClient::new().unwrap();

        // `stopped() == true` returns `ApiError::Stopped` and sends nothing.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let error = client.complete(&loopback(port), &body(), &|| true).await.unwrap_err();
        assert_eq!(error, ApiError::Stopped);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept()).await.is_err(),
            "stopped complete_until must not open a connection"
        );

        // `stopped() == false` succeeds normally.
        let (port, server) = serve_once(reply("200 OK", r#"{"choices":[]}"#));
        let answer = client.complete(&loopback(port), &body(), &|| false).await.unwrap();
        assert_eq!(answer, serde_json::json!({"choices": []}));
        let request = server.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("post /v1/chat/completions "), "{request}");
    }
}
