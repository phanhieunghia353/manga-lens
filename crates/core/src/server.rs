//! The local API the browser extension calls.
//!
//! Every request passes, in order:
//! 1. `Host` is `127.0.0.1:<port>` or `localhost:<port>` (DNS rebinding).
//! 2. A web page is refused: an `Origin` other than `chrome-extension://` or
//!    `moz-extension://`. Browsers leave `Origin` out of requests an extension
//!    makes with host permissions, so its absence is not an error; who is
//!    calling is settled by the secret below. No CORS header is ever sent, so
//!    a page can neither read an answer nor pass a preflight for our headers.
//! 3. `X-Manga-Client: extension-v5`; an older extension gets a clear version error.
//! 4. Open routes: `GET /v5/hello` (the app proves itself to a paired
//!    browser, [`crate::pairing::hello_proof`]), `POST /v5/pair/start` and
//!    `POST /v5/pair/confirm` (pairing with the code shown in the window).
//! 5. Every other route needs the browser's name (`X-Manga-Id`) and the tag
//!    of this request in this session (`X-Manga-Auth`); no secret travels.
//!    Request bodies and every answer are encrypted ([`crate::seal`]): a
//!    program that took the port after the app closed receives
//!    only ciphertext, and cannot fake an answer.
//!
//! Routes behind 5: `GET /v5/health`, `POST /v5/jobs`,
//! `GET|DELETE /v5/jobs/{id}`, `GET|PUT /v5/preferences`.
//! Health carries the preferences and the current translator view separately.
//! Every text of an answer (error, job label and error, page warnings) is in
//! the language the extension names in `X-Manga-Language` (`vi`/`en`), else
//! the app's interface language ([`request_language`]).
//! The listener binds loopback only; there is no option to open it to the LAN.

use crate::i18n::{self, Lang, Msg};
use crate::text::{Text, arg, say};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::json;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::api::{self, PageRequest};
use crate::jobs::{JobId, Jobs, MAX_PENDING, Owner, Pipeline, SubmitError};
use crate::language::Language;
use crate::pairing::{self, Answer, Pairing, PairingError};
use crate::preferences::{self, Intent, Interface, PreferencesError, Store};
use crate::seal;

pub const PORTS: std::ops::RangeInclusive<u16> = 8767..=8770;
pub const CLIENT_HEADER: &str = "x-manga-client";
/// The language the extension reads its texts in ([`request_language`]).
pub const LANGUAGE_HEADER: &str = "x-manga-language";
pub const CLIENT: &str = "extension-v5";
pub const API_VERSION: u32 = 5;
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Images read at once. Each upload costs about 100 MB at its peak (body,
/// image text, decoded bytes); later uploads wait instead of piling up.
const UPLOADS: usize = 2;
/// Connections held at once. Browsers use a few each. The limit only keeps
/// memory bounded (about 20 KB each) and stays high on purpose: `HEADER_TIMEOUT`
/// ends idle ones, while a low limit would let a program on this computer shut
/// the extension out by holding a handful.
const CONNECTIONS: usize = 8192;
/// A client must send its whole request head within this time.
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// `PUT /v5/preferences` carries two language codes.
const MAX_PREFERENCES_BODY: usize = 4 * 1024;

/// Fixed facts of this app run.
#[derive(Clone, Debug)]
pub struct Identity {
    pub version: &'static str,
    pub installation_id: String,
    /// New on every start: a job id from an earlier run is never valid.
    pub session_id: String,
}

pub struct Api<P: Pipeline<Input = PageRequest>> {
    identity: Identity,
    pairing: Arc<Pairing>,
    preferences: Arc<Store>,
    jobs: Jobs<P>,
    /// Set by the runtime supervisor once every worker reports ready.
    ready: Arc<AtomicBool>,
    port: u16,
    uploads: tokio::sync::Semaphore,
}

#[derive(Debug, Error)]
pub enum BindError {
    #[error("{}", say(&Text::ConnectionPortsBusyCloseOtherManga))]
    Busy,
    #[error("{}", say(&Text::CouldNotOpenConnectionPortExtension { error: arg(&.0) }))]
    Io(std::io::Error),
}

/// The first free port of [`PORTS`] on 127.0.0.1.
///
/// # Errors
/// Every port is taken or forbidden, or another socket error.
pub async fn bind() -> Result<TcpListener, BindError> {
    for port in PORTS {
        match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await {
            Ok(listener) => return Ok(listener),
            Err(error) if matches!(error.kind(), std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied) => {}
            Err(error) => return Err(BindError::Io(error)),
        }
    }
    Err(BindError::Busy)
}

/// Serves the API on `listener` until `shutdown` fires.
///
/// # Errors
/// The listener fails.
pub async fn serve<P>(listener: TcpListener, identity: Identity, pairing: Arc<Pairing>, preferences: Arc<Store>, jobs: Jobs<P>, ready: Arc<AtomicBool>, shutdown: CancellationToken) -> std::io::Result<()>
where
    P: Pipeline<Input = PageRequest>,
{
    let port = loopback_port(listener.local_addr()?)?;
    let api = Arc::new(Api { identity, pairing, preferences, jobs, ready, port, uploads: tokio::sync::Semaphore::new(UPLOADS) });
    let router = Router::new().fallback(handle::<P>).with_state(api);
    // hyper directly rather than axum::serve, which sets no timer and so no
    // header read timeout: a client that never finishes its headers would hold
    // its connection open for ever.
    let mut connections = tokio::task::JoinSet::new();
    let slots = Arc::new(tokio::sync::Semaphore::new(CONNECTIONS));
    loop {
        let stream = tokio::select! {
            () = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    // Out of sockets or handles: wait instead of spinning.
                    tracing::warn!(%error, "extension API: connection not accepted");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        while connections.try_join_next().is_some() {}
        // Over the limit: closed at once, nothing read.
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else { continue };
        let service = hyper_util::service::TowerToHyperService::new(router.clone());
        let shutdown = shutdown.clone();
        connections.spawn(async move {
            let _slot = slot;
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder.timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(HEADER_TIMEOUT);
            let connection = builder.serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            tokio::pin!(connection);
            let result = tokio::select! {
                result = connection.as_mut() => result,
                () = shutdown.cancelled() => {
                    connection.as_mut().graceful_shutdown();
                    connection.await
                }
            };
            if let Err(error) = result {
                tracing::debug!(%error, "extension API connection ended with an error");
            }
        });
    }
    while connections.join_next().await.is_some() {}
    Ok(())
}

/// The port of a loopback address; any other address is refused.
fn loopback_port(address: SocketAddr) -> std::io::Result<u16> {
    if address.ip().is_loopback() {
        Ok(address.port())
    } else {
        Err(std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "the extension API listens on loopback only"))
    }
}

fn host_allowed(headers: &HeaderMap, port: u16) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|value| value.to_str().ok()) else { return false };
    let Some((name, given)) = host.rsplit_once(':') else { return false };
    matches!(name, "127.0.0.1" | "localhost") && given.parse::<u16>().is_ok_and(|given| given == port)
}

/// A JSON response with the safety headers. Never CORS: the extension's
/// requests are exempt from it, and a page must not read any answer.
fn reply(status: StatusCode, body: &impl Serialize) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

/// An error answer: its text in the requester's language, its code for the extension's logic.
fn error(lang: Lang, status: StatusCode, code: &str, message: &Msg) -> Response {
    reply(status, &json!({"error": message.in_lang(lang), "code": code}))
}

/// The language the extension reads (`X-Manga-Language`: exactly one value,
/// `vi` or `en`); anything else (missing, repeated, unknown) is the app's
/// interface language. It only chooses the language of texts the requester
/// gets anyway, so it is never an error and not part of the request tag.
fn request_language(headers: &HeaderMap) -> Lang {
    let mut values = headers.get_all(LANGUAGE_HEADER).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok().and_then(Lang::from_tag).unwrap_or_else(i18n::current),
        _ => i18n::current(),
    }
}

/// Every `Origin` of a request, when it has any, must be a browser extension's.
fn from_page(headers: &HeaderMap) -> bool {
    headers.get_all(header::ORIGIN).iter().any(|value| {
        value.to_str().map_or(true, |text| !(text.starts_with("chrome-extension://") || text.starts_with("moz-extension://")))
    })
}

async fn handle<P>(State(api): State<Arc<Api<P>>>, request: Request) -> Response
where
    P: Pipeline<Input = PageRequest>,
{
    let (parts, body) = request.into_parts();
    let lang = request_language(&parts.headers);
    if !host_allowed(&parts.headers, api.port) {
        return error(lang, StatusCode::FORBIDDEN, "host", &Msg::text(&Text::InvalidHost));
    }
    if from_page(&parts.headers) || parts.method == Method::OPTIONS {
        return error(lang, StatusCode::FORBIDDEN, "origin", &Msg::text(&Text::OnlyMangaLensExtensionMayUse));
    }
    match parts.headers.get(CLIENT_HEADER).map(HeaderValue::as_bytes) {
        Some(value) if value == CLIENT.as_bytes() => {}
        Some(value) if value.starts_with(b"extension-v") => {
            return error(
                lang,
                StatusCode::FORBIDDEN,
                "client-version",
                &Msg::text(&Text::ExtensionDoesNotMatchVersionApp),
            );
        }
        _ => return error(lang, StatusCode::FORBIDDEN, "client", &Msg::text(&Text::ClientProtocolHeaderMissing)),
    }
    let path = parts.uri.path();
    match (&parts.method, path) {
        (&Method::GET, "/v5/hello") => return hello(&api, &parts.headers, lang),
        (&Method::POST, "/v5/pair/start") => return pair_start(&api, &parts.headers, lang),
        (&Method::POST, "/v5/pair/confirm") => return pair_confirm(&api, &parts.headers, lang).await,
        (_, "/v5/hello" | "/v5/pair/start" | "/v5/pair/confirm") => return error(lang, StatusCode::METHOD_NOT_ALLOWED, "method", &Msg::text(&Text::MethodNotAllowed)),
        _ => {}
    }
    let Some(client) = hex_header(&parts.headers, pairing::ID_HEADER).and_then(|id| api.pairing.find(id)) else {
        return error(lang, StatusCode::FORBIDDEN, "not-paired", &Msg::text(&Text::BrowserNotPairedWithAppOpen));
    };
    let tag = pairing::request_tag(&client, parts.method.as_str(), path, &api.identity.session_id);
    if !hex_header(&parts.headers, pairing::AUTH_HEADER).is_some_and(|given| crate::workers::proof::matches(&tag, given)) {
        // Also what a browser gets right after the app restarted: its tag
        // names the old session, so it says hello again.
        return error(lang, StatusCode::FORBIDDEN, "auth", &Msg::text(&Text::RequestDoesNotMatchAppSession));
    }
    let owner = Owner { session: api.identity.session_id.clone(), client: client.clone() };
    let sealing = Sealing { client: &client, session: &api.identity.session_id, method: parts.method.as_str(), path, lang };
    let response = match (&parts.method, path) {
        (&Method::GET, "/v5/health") => health(&api),
        (&Method::GET, "/v5/preferences") => reply(StatusCode::OK, &api.preferences.get()),
        (&Method::PUT, "/v5/preferences") => put_preferences(&api, &parts.headers, body, &sealing).await,
        (&Method::POST, "/v5/jobs") => submit(&api, &parts.headers, body, owner, &sealing).await,
        // After the app closes, no job's image or text is handed out any more.
        (method, _) if path.starts_with("/v5/jobs/") && matches!(*method, Method::GET | Method::DELETE) && api.jobs.closing() => {
            error(lang, StatusCode::SERVICE_UNAVAILABLE, "closed", &Msg::capture(|| SubmitError::Closed.to_string()))
        }
        (method, _) if path.starts_with("/v5/jobs/") && matches!(*method, Method::GET | Method::DELETE) => {
            let id = path.strip_prefix("/v5/jobs/").and_then(|id| id.parse::<JobId>().ok());
            let snapshot = id.and_then(|id| if *method == Method::GET { api.jobs.get(&owner, id) } else { api.jobs.cancel(&owner, id) });
            match snapshot {
                Some(snapshot) => reply(StatusCode::OK, &snapshot.wire(lang)),
                None => error(lang, StatusCode::NOT_FOUND, "job", &Msg::text(&Text::TaskExpiredAppRestartedTranslateImage)),
            }
        }
        _ => error(lang, StatusCode::NOT_FOUND, "route", &Msg::text(&Text::NoSuchApi)),
    };
    sealed(response, &client, &api.identity.session_id, &tag, lang).await
}

/// A header holding 64 lowercase hex digits (a name, key, nonce or proof).
fn hex_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok()).filter(|text| pairing::is_secret(text))
}

/// A single header holding a 16-lowercase-hex pairing request id.
fn request_id_header(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(pairing::PAIR_REQUEST_HEADER).iter();
    let (Some(value), None) = (values.next(), values.next()) else { return None };
    value.to_str().ok().filter(|text| pairing::is_request_id(text))
}

/// What a route needs to open the sealed body of this request.
struct Sealing<'a> {
    client: &'a str,
    session: &'a str,
    method: &'a str,
    path: &'a str,
    /// The requester's language ([`request_language`]).
    lang: Lang,
}

/// Reads at most `limit` plaintext bytes of a sealed body, within
/// `BODY_TIMEOUT`, and opens it off the async runtime (an image is up to
/// 29 MB). Every failure to open is the same answer.
async fn read_sealed(body: Body, limit: usize, sealing: &Sealing<'_>) -> Result<Vec<u8>, Box<Response>> {
    let lang = sealing.lang;
    let packet = match tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, limit.saturating_add(seal::OVERHEAD))).await {
        Err(_) => return Err(Box::new(error(lang, StatusCode::REQUEST_TIMEOUT, "timeout", &Msg::text(&Text::SendingTookTooLongTryAgain)))),
        Ok(Err(_)) => return Err(Box::new(error(lang, StatusCode::BAD_REQUEST, "body", &Msg::text(&Text::CouldNotReadRequestBody)))),
        Ok(Ok(packet)) => packet,
    };
    let (client, session, aad) = (sealing.client.to_owned(), sealing.session.to_owned(), seal::request_aad(sealing.method, sealing.path, sealing.session));
    match tokio::task::spawn_blocking(move || seal::request_key(&client, &session).and_then(|key| seal::open(&key, &aad, &packet))).await {
        Ok(Ok(plain)) => Ok(plain),
        _ => Err(Box::new(error(lang, StatusCode::BAD_REQUEST, "sealed", &Msg::text(&Text::CouldNotOpenRequestInstallExtension)))),
    }
}

/// Encrypts the body of an answer to `client`'s request `tag`, binding it to
/// its HTTP status. Off the async runtime: a job's result can be many MB.
async fn sealed(response: Response, client: &str, session: &str, tag: &str, lang: Lang) -> Response {
    let (mut parts, body) = response.into_parts();
    // Every body here is JSON already built in memory.
    let Ok(bytes) = to_bytes(body, usize::MAX).await else {
        return error(lang, StatusCode::INTERNAL_SERVER_ERROR, "reply", &Msg::text(&Text::CouldNotBuildReply));
    };
    let (client, session, aad) = (client.to_owned(), session.to_owned(), seal::reply_aad(tag, parts.status.as_u16()));
    match tokio::task::spawn_blocking(move || seal::reply_key(&client, &session).and_then(|key| seal::seal(&key, &aad, &bytes))).await {
        Ok(Ok(packet)) => {
            parts.headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(seal::CONTENT_TYPE));
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(packet))
        }
        _ => error(lang, StatusCode::INTERNAL_SERVER_ERROR, "reply", &Msg::text(&Text::CouldNotBuildReply)),
    }
}

/// A sealed body: `Content-Type` is [`seal::CONTENT_TYPE`].
fn sealed_body(headers: &HeaderMap) -> bool {
    headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()).is_some_and(|value| value == seal::CONTENT_TYPE)
}

/// `GET /v5/hello`: who answers on this port. A paired browser (by its name)
/// gets the app's proof for its nonce; anyone else learns only that an app
/// is here and whether it knows them.
fn hello<P: Pipeline<Input = PageRequest>>(api: &Api<P>, headers: &HeaderMap, lang: Lang) -> Response {
    let Some(nonce) = hex_header(headers, pairing::NONCE_HEADER) else {
        return error(lang, StatusCode::BAD_REQUEST, "nonce", &Msg::text(&Text::NonceMissing));
    };
    let client = hex_header(headers, pairing::ID_HEADER).and_then(|id| api.pairing.find(id));
    let session = &api.identity.session_id;
    let mut body = serde_json::Map::new();
    body.insert("service".into(), json!("manga-lens"));
    body.insert("apiVersion".into(), json!(API_VERSION));
    body.insert("sessionId".into(), json!(session));
    body.insert("port".into(), json!(api.port));
    body.insert("paired".into(), json!(client.is_some()));
    if let Some(client) = client {
        body.insert("proof".into(), json!(pairing::hello_proof(&client, nonce, session, api.port)));
    }
    reply(StatusCode::OK, &body)
}

/// `POST /v5/pair/start` with a new client key: the window shows a code.
fn pair_start<P: Pipeline<Input = PageRequest>>(api: &Api<P>, headers: &HeaderMap, lang: Lang) -> Response {
    let Some(client) = hex_header(headers, pairing::KEY_HEADER) else {
        return error(lang, StatusCode::BAD_REQUEST, "key", &Msg::text(&Text::PairingKeyMissing));
    };
    match api.pairing.ask(client, Instant::now()) {
        // No proof here: the browser trusts only `GET /v5/hello`'s.
        Answer::Paired => reply(StatusCode::OK, &json!({"status": "paired"})),
        Answer::Pending { request } => reply(StatusCode::ACCEPTED, &json!({"status": "pending", "expiresIn": pairing::PENDING_FOR.as_secs(), "request": request})),
        Answer::Conflict => error(
            lang,
            StatusCode::CONFLICT,
            "pairing-conflict",
            &Msg::text(&Text::TwoExtensionsAskedConnectAtSame),
        ),
        Answer::Locked => error(
            lang,
            StatusCode::LOCKED,
            "pairing-locked",
            &Msg::text(&Text::AppPausedPairingAfterSeveralWrong),
        ),
    }
}

/// `POST /v5/pair/confirm`: the extension proves it has the code; on the
/// right one the app pairs it and proves the code in turn.
async fn pair_confirm<P: Pipeline<Input = PageRequest>>(api: &Api<P>, headers: &HeaderMap, lang: Lang) -> Response {
    let Some(request) = request_id_header(headers) else {
        return error(
            lang,
            StatusCode::FORBIDDEN,
            "client-version",
            &Msg::text(&Text::ExtensionDoesNotMatchVersionApp),
        );
    };
    let (Some(client), Some(nonce), Some(proof)) = (hex_header(headers, pairing::KEY_HEADER), hex_header(headers, pairing::NONCE_HEADER), hex_header(headers, pairing::PAIR_PROOF_HEADER)) else {
        return error(lang, StatusCode::BAD_REQUEST, "key", &Msg::text(&Text::PairingKeyMissing));
    };
    let (client, request, nonce, proof) = (client.to_owned(), request.to_owned(), nonce.to_owned(), proof.to_owned());
    let (pairing, session) = (Arc::clone(&api.pairing), api.identity.session_id.clone());
    // Saving the list writes a file.
    let answer = tokio::task::spawn_blocking(move || pairing.confirm(&client, &request, &nonce, &session, &proof, Instant::now())).await;
    match answer {
        Ok(Ok(proof)) => reply(StatusCode::OK, &json!({"status": "paired", "proof": proof})),
        Ok(Err(problem @ PairingError::OldCode)) => error(lang, StatusCode::CONFLICT, "pair-old-code", &Msg::capture(|| problem.to_string())),
        Ok(Err(problem @ PairingError::WrongCode)) => error(lang, StatusCode::FORBIDDEN, "pair-code", &Msg::capture(|| problem.to_string())),
        Ok(Err(problem @ PairingError::Stale)) => error(lang, StatusCode::GONE, "pair-stale", &Msg::capture(|| problem.to_string())),
        Ok(Err(problem @ PairingError::Io(_))) => error(lang, StatusCode::INTERNAL_SERVER_ERROR, "pair-save", &Msg::capture(|| problem.to_string())),
        Err(_) => error(lang, StatusCode::INTERNAL_SERVER_ERROR, "pair-save", &Msg::text(&Text::CouldNotSaveListPairedBrowsers2)),
    }
}

/// Models loaded and the app not closing: an extension may send an image.
/// Once the app closes, `ready` can still come back true from a finishing
/// load, but the queue's closing state cannot.
fn accepting<P: Pipeline<Input = PageRequest>>(api: &Api<P>) -> bool {
    api.ready.load(Ordering::Acquire) && !api.jobs.closing()
}

fn health<P: Pipeline<Input = PageRequest>>(api: &Api<P>) -> Response {
    let identity = &api.identity;
    let body = json!({
        "service": "manga-lens",
        "apiVersion": API_VERSION,
        "version": identity.version,
        "installationId": identity.installation_id,
        "sessionId": identity.session_id,
        "ready": accepting(api),
        "queue": {"pending": api.jobs.pending(), "limit": MAX_PENDING},
        "translator": api.jobs.translator(),
        "preferences": api.preferences.get(),
    });
    reply(StatusCode::OK, &body)
}

async fn submit<P>(api: &Api<P>, headers: &HeaderMap, body: Body, owner: Owner, sealing: &Sealing<'_>) -> Response
where
    P: Pipeline<Input = PageRequest>,
{
    let lang = sealing.lang;
    if !sealed_body(headers) {
        return error(lang, StatusCode::UNSUPPORTED_MEDIA_TYPE, "content-type", &Msg::text(&Text::ExtensionDoesNotMatchVersionApp));
    }
    if !accepting(api) {
        return error(lang, StatusCode::SERVICE_UNAVAILABLE, "not-ready", &Msg::text(&Text::ModelsNotReadyOpenMangaLens));
    }
    // Checked before reading up to 29 MB, and again by submit() against races.
    if api.jobs.pending() >= MAX_PENDING {
        return error(lang, StatusCode::TOO_MANY_REQUESTS, "queue-full", &Msg::capture(|| SubmitError::Full.to_string()));
    }
    let length = headers.get(header::CONTENT_LENGTH).and_then(|value| value.to_str().ok()).and_then(|value| value.parse::<usize>().ok());
    let Some(length) = length else {
        return error(lang, StatusCode::LENGTH_REQUIRED, "length", &Msg::text(&Text::ContentLengthMissing));
    };
    if length > api::MAX_BODY.saturating_add(seal::OVERHEAD) {
        return error(lang, StatusCode::PAYLOAD_TOO_LARGE, "too-large", &Msg::text(&Text::ImageOverMbLimitAboutMb));
    }
    let Ok(Ok(_upload)) = tokio::time::timeout(BODY_TIMEOUT, api.uploads.acquire()).await else {
        return error(lang, StatusCode::SERVICE_UNAVAILABLE, "busy", &Msg::text(&Text::AppReceivingOtherImagesTryAgain));
    };
    // The wait for an upload slot may have outlasted the app: read nothing then.
    if api.jobs.closing() {
        return error(lang, StatusCode::SERVICE_UNAVAILABLE, "closed", &Msg::capture(|| SubmitError::Closed.to_string()));
    }
    let bytes = match read_sealed(body, api::MAX_BODY, sealing).await {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    let page = match api::parse(&bytes) {
        Ok(page) => page,
        Err(problem) => return error(lang, StatusCode::BAD_REQUEST, "input", &Msg::capture(|| problem.to_string())),
    };
    match api.jobs.submit(owner, page) {
        Ok(snapshot) => reply(StatusCode::ACCEPTED, &snapshot.wire(lang)),
        Err(SubmitError::Full) => error(lang, StatusCode::TOO_MANY_REQUESTS, "queue-full", &Msg::capture(|| SubmitError::Full.to_string())),
        Err(SubmitError::Closed) => error(lang, StatusCode::SERVICE_UNAVAILABLE, "closed", &Msg::capture(|| SubmitError::Closed.to_string())),
        Err(SubmitError::NotReady) => error(lang, StatusCode::SERVICE_UNAVAILABLE, "not-ready", &Msg::capture(|| SubmitError::NotReady.to_string())),
        Err(problem @ SubmitError::TranslatorChanged) => error(lang, StatusCode::CONFLICT, "translator-changed", &Msg::capture(|| problem.to_string())),
        Err(problem @ SubmitError::RateLimited { .. }) => error(lang, StatusCode::TOO_MANY_REQUESTS, "api-rate-limit", &Msg::capture(|| problem.to_string())),
    }
}

/// Rejects an explicit JSON `null` on an optional stamp field; only an
/// omitted key deserializes to `None`.
fn non_null_stamp<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <u64 as serde::Deserialize>::deserialize(deserializer).map(Some)
}

/// `PUT /v5/preferences`: a browser changes the comic's or the translation's
/// language, or the interface language (chosen on its welcome page, so that a
/// person who starts from the extension picks it once for both). Light or dark
/// is chosen in the app only. Optional `languagesAt` / `interfaceAt` carry the
/// browser click timestamp in unix ms; omitted stamps (older extension) are
/// stamped at arrival.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct PreferencesChange {
    source: Option<String>,
    target: Option<String>,
    #[serde(default, deserialize_with = "non_null_stamp")]
    languages_at: Option<u64>,
    interface: Option<Interface>,
    #[serde(default, deserialize_with = "non_null_stamp")]
    interface_at: Option<u64>,
}

/// A stamp is valid only when its group is present and the stamp is positive.
const fn valid_group_stamp(has_group: bool, stamp: Option<u64>) -> bool {
    match stamp {
        None => true,
        Some(value) => has_group && value > 0,
    }
}

/// Maps a preferences update error to its HTTP status and error code: invalid
/// language choices and future timestamps are 400 (refusal), while disk write
/// or clock failures (500) and a closing app (503) are temporary so the
/// extension keeps its pending choice.
const fn preferences_error(problem: &PreferencesError) -> (StatusCode, &'static str) {
    match problem {
        PreferencesError::Unreadable | PreferencesError::SameLanguage => (StatusCode::BAD_REQUEST, "preferences"),
        PreferencesError::Future => (StatusCode::BAD_REQUEST, "preferences-future"),
        PreferencesError::Write(_) | PreferencesError::Clock => (StatusCode::INTERNAL_SERVER_ERROR, "preferences"),
        PreferencesError::Closed => (StatusCode::SERVICE_UNAVAILABLE, "preferences"),
    }
}

async fn put_preferences<P>(api: &Api<P>, headers: &HeaderMap, body: Body, sealing: &Sealing<'_>) -> Response
where
    P: Pipeline<Input = PageRequest>,
{
    let lang = sealing.lang;
    if !sealed_body(headers) {
        return error(lang, StatusCode::UNSUPPORTED_MEDIA_TYPE, "content-type", &Msg::text(&Text::ExtensionDoesNotMatchVersionApp));
    }
    let bytes = match read_sealed(body, MAX_PREFERENCES_BODY, sealing).await {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    let Ok(change) = serde_json::from_slice::<PreferencesChange>(&bytes) else {
        return error(lang, StatusCode::BAD_REQUEST, "input", &Msg::text(&Text::InvalidPreferencesChange));
    };
    let has_languages = change.source.is_some() || change.target.is_some();
    let has_interface = change.interface.is_some();
    if !valid_group_stamp(has_languages, change.languages_at) || !valid_group_stamp(has_interface, change.interface_at) {
        return error(lang, StatusCode::BAD_REQUEST, "input", &Msg::text(&Text::InvalidPreferencesChange));
    }
    let (languages_at, interface_at) = (change.languages_at, change.interface_at);
    let language = |code: Option<String>| code.map(|code| Language::from_code(&code).ok_or(()));
    let (Ok(source), Ok(target)) = (language(change.source).transpose(), language(change.target).transpose()) else {
        return error(lang, StatusCode::BAD_REQUEST, "language", &Msg::text(&Text::InvalidLanguage));
    };
    let interface = change.interface;
    // The window accepted a close: no new browser change is admitted (one
    // already inside `update_stamped` finishes before the store closes).
    if api.jobs.closing() {
        let problem = PreferencesError::Closed;
        let (status, code) = preferences_error(&problem);
        return error(lang, status, code, &Msg::capture(|| problem.to_string()));
    }
    // An unstamped group (an older extension) is stamped when it arrives,
    // before the blocking queue: waiting there must not make it look newer
    // than a desktop click made meanwhile.
    let needs_arrival = (has_languages && languages_at.is_none()) || (has_interface && interface_at.is_none());
    let arrival = if needs_arrival {
        match preferences::now_ms() {
            Ok(now) => Some(now),
            Err(problem) => {
                let (status, code) = preferences_error(&problem);
                return error(lang, status, code, &Msg::capture(|| problem.to_string()));
            }
        }
    } else {
        None
    };
    let store = Arc::clone(&api.preferences);
    let jobs = api.jobs.clone();
    let updated = tokio::task::spawn_blocking(move || {
        if jobs.closing() {
            return Err(PreferencesError::Closed);
        }
        let intent = Intent {
            languages: if has_languages { languages_at.or(arrival) } else { None },
            interface: if has_interface { interface_at.or(arrival) } else { None },
        };
        store.update_stamped(|| !jobs.closing(), intent, |preferences| {
            if let Some(source) = source {
                preferences.source = source;
            }
            if let Some(target) = target {
                preferences.target = target;
            }
            if let Some(interface) = interface {
                preferences.interface = interface;
            }
        })
    })
    .await;
    match updated {
        Ok(Ok(shared)) => reply(StatusCode::OK, &shared),
        Ok(Err(problem)) => {
            let (status, code) = preferences_error(&problem);
            error(lang, status, code, &Msg::capture(|| problem.to_string()))
        }
        Err(_) => error(lang, StatusCode::INTERNAL_SERVER_ERROR, "preferences", &Msg::text(&Text::CouldNotSavePreferences2)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    /// Checked on addresses, not by binding one: binding all interfaces in a
    /// test makes Windows Firewall ask the user to open the test program to the network.
    #[test]
    fn only_loopback_addresses_are_served() {
        assert_eq!(loopback_port(SocketAddr::from((Ipv4Addr::LOCALHOST, 8767))).unwrap(), 8767);
        for address in [SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8767)), SocketAddr::from((Ipv4Addr::new(192, 168, 1, 2), 8767)), SocketAddr::from((Ipv6Addr::UNSPECIFIED, 8767))] {
            assert!(loopback_port(address).is_err(), "{address}");
        }
    }

    #[test]
    fn preferences_write_error_is_500_while_invalid_choices_are_400() {
        assert_eq!(preferences_error(&PreferencesError::Unreadable), (StatusCode::BAD_REQUEST, "preferences"));
        assert_eq!(preferences_error(&PreferencesError::SameLanguage), (StatusCode::BAD_REQUEST, "preferences"));
        assert_eq!(preferences_error(&PreferencesError::Future), (StatusCode::BAD_REQUEST, "preferences-future"));
        assert_eq!(
            preferences_error(&PreferencesError::Write(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "disk"))),
            (StatusCode::INTERNAL_SERVER_ERROR, "preferences"),
        );
        assert_eq!(preferences_error(&PreferencesError::Clock), (StatusCode::INTERNAL_SERVER_ERROR, "preferences"));
        assert_eq!(preferences_error(&PreferencesError::Closed), (StatusCode::SERVICE_UNAVAILABLE, "preferences"));
    }

    struct DummyPipeline;

    impl Pipeline for DummyPipeline {
        type Input = PageRequest;
        type Output = serde_json::Value;
        type Config = ();

        fn config(&self) -> Option<()> {
            Some(())
        }

        fn translator_view(&self, (): &()) -> crate::jobs::TranslatorView {
            crate::jobs::TranslatorView::Local
        }

        fn cache_key(&self, (): &(), _: &PageRequest) -> Option<crate::cache::Key> {
            None
        }

        fn usable(&self, _: &PageRequest, _: &serde_json::Value) -> bool {
            true
        }

        fn weight(&self, _: &serde_json::Value) -> usize {
            0
        }

        fn run(
            &self,
            (): (),
            _: PageRequest,
            _: &crate::jobs::Stages,
        ) -> impl Future<Output = Result<serde_json::Value, crate::jobs::JobError>> + Send {
            std::future::ready(Ok(json!({})))
        }
    }

    fn paired_client(dir: &std::path::Path, session_id: &str) -> (Arc<Pairing>, String, String) {
        let pairing = Arc::new(Pairing::load(dir));
        let secret = "1".repeat(64);
        let client = pairing::client_of(&secret);
        let id = pairing::id_of(&client);
        let request = match pairing.ask(&client, Instant::now()) { Answer::Pending { request } => Some(request), _ => None }.expect("expected Pending");
        let code = pairing.view(Instant::now()).code.unwrap();
        let nonce = "2".repeat(64);
        let proof = pairing::pair_client_proof(&client, &code, &nonce, session_id);
        pairing.confirm(&client, &request, &nonce, session_id, &proof, Instant::now()).unwrap();
        (pairing, client, id)
    }

    async fn open_reply(response: Response, client: &str, session_id: &str, tag: &str) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let packet = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let key = seal::reply_key(client, session_id).unwrap();
        let plain = seal::open(&key, &seal::reply_aad(tag, status.as_u16()), &packet).unwrap();
        (status, serde_json::from_slice(&plain).unwrap())
    }

    /// When `ready` is true and the jobs' closing token is cancelled,
    /// `GET /v5/health` reports `ready: false` and `POST /v5/jobs` is refused
    /// with 503 (`not-ready` or `closed`) without consuming/opening the body.
    #[tokio::test(flavor = "current_thread")]
    async fn closing_makes_health_not_ready_and_refuses_jobs_before_reading_body() {
        let dir = tempfile::tempdir().unwrap();
        let identity = Identity {
            version: "0.25.13",
            installation_id: "0".repeat(32),
            session_id: "s".repeat(32),
        };
        let (pairing, client, id) = paired_client(dir.path(), &identity.session_id);
        let (preferences, _) = Store::load(dir.path().join("preferences.json"));
        let closing = CancellationToken::new();
        let jobs = Jobs::new(DummyPipeline, None, crate::jobs::Generation::default(), closing.clone());
        let api = Arc::new(Api {
            identity: identity.clone(),
            pairing,
            preferences: Arc::new(preferences),
            jobs,
            ready: Arc::new(AtomicBool::new(true)),
            port: 8767,
            uploads: tokio::sync::Semaphore::new(UPLOADS),
        });

        closing.cancel();

        let health_tag = pairing::request_tag(&client, "GET", "/v5/health", &identity.session_id);
        let health_req = Request::builder()
            .method(Method::GET)
            .uri("/v5/health")
            .header(header::HOST, "127.0.0.1:8767")
            .header(CLIENT_HEADER, CLIENT)
            .header(pairing::ID_HEADER, &id)
            .header(pairing::AUTH_HEADER, &health_tag)
            .body(Body::empty())
            .unwrap();
        let (status, health_body) = open_reply(
            handle(State(Arc::clone(&api)), health_req).await,
            &client,
            &identity.session_id,
            &health_tag,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(health_body["ready"], false);

        // An empty body with Content-Length: 100 would fail `read_sealed` with
        // 400 `sealed` if the pre-body gate did not refuse it first.
        let post_tag = pairing::request_tag(&client, "POST", "/v5/jobs", &identity.session_id);
        let post_req = Request::builder()
            .method(Method::POST)
            .uri("/v5/jobs")
            .header(header::HOST, "127.0.0.1:8767")
            .header(CLIENT_HEADER, CLIENT)
            .header(pairing::ID_HEADER, &id)
            .header(pairing::AUTH_HEADER, &post_tag)
            .header(header::CONTENT_TYPE, seal::CONTENT_TYPE)
            .header(header::CONTENT_LENGTH, "100")
            .body(Body::empty())
            .unwrap();
        let (status, post_body) = open_reply(
            handle(State(api), post_req).await,
            &client,
            &identity.session_id,
            &post_tag,
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let code = post_body["code"].as_str().unwrap_or_default();
        assert!(matches!(code, "not-ready" | "closed"), "unexpected code: {post_body}");
    }

    /// An upload that waited for an upload slot while the app closed
    /// returns 503 `closed` without reading the body.
    #[tokio::test(flavor = "current_thread")]
    async fn upload_waiting_for_slot_when_closing_returns_closed() {
        let dir = tempfile::tempdir().unwrap();
        let identity = Identity {
            version: "0.25.13",
            installation_id: "0".repeat(32),
            session_id: "s".repeat(32),
        };
        let (pairing, client, id) = paired_client(dir.path(), &identity.session_id);
        let (preferences, _) = Store::load(dir.path().join("preferences.json"));
        let closing = CancellationToken::new();
        let jobs = Jobs::new(DummyPipeline, None, crate::jobs::Generation::default(), closing.clone());
        let api = Arc::new(Api {
            identity: identity.clone(),
            pairing,
            preferences: Arc::new(preferences),
            jobs,
            ready: Arc::new(AtomicBool::new(true)),
            port: 8767,
            uploads: tokio::sync::Semaphore::new(UPLOADS),
        });

        let permits = api.uploads.try_acquire_many(u32::try_from(UPLOADS).unwrap()).unwrap();
        let post_tag = pairing::request_tag(&client, "POST", "/v5/jobs", &identity.session_id);
        let post_req = Request::builder()
            .method(Method::POST)
            .uri("/v5/jobs")
            .header(header::HOST, "127.0.0.1:8767")
            .header(CLIENT_HEADER, CLIENT)
            .header(pairing::ID_HEADER, &id)
            .header(pairing::AUTH_HEADER, &post_tag)
            .header(header::CONTENT_TYPE, seal::CONTENT_TYPE)
            .header(header::CONTENT_LENGTH, "100")
            .body(Body::empty())
            .unwrap();
        let task = tokio::spawn(handle(State(Arc::clone(&api)), post_req));

        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!task.is_finished(), "handler should be waiting for an upload permit");

        closing.cancel();
        drop(permits);
        let response = task.await.unwrap();
        let (status, post_body) = open_reply(response, &client, &identity.session_id, &post_tag).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(post_body["code"].as_str(), Some("closed"), "unexpected body: {post_body}");
    }

    /// After the app closes, a finished job's result is not handed out.
    #[tokio::test(flavor = "current_thread")]
    async fn finished_job_result_is_not_handed_out_after_closing() {
        let dir = tempfile::tempdir().unwrap();
        let identity = Identity {
            version: "0.25.13",
            installation_id: "0".repeat(32),
            session_id: "s".repeat(32),
        };
        let (pairing, client, id) = paired_client(dir.path(), &identity.session_id);
        let (preferences, _) = Store::load(dir.path().join("preferences.json"));
        let closing = CancellationToken::new();
        let jobs = Jobs::new(DummyPipeline, None, crate::jobs::Generation::default(), closing.clone());
        let api = Arc::new(Api {
            identity: identity.clone(),
            pairing,
            preferences: Arc::new(preferences),
            jobs,
            ready: Arc::new(AtomicBool::new(true)),
            port: 8767,
            uploads: tokio::sync::Semaphore::new(UPLOADS),
        });

        let owner = Owner { session: identity.session_id.clone(), client: client.clone() };
        let page = PageRequest {
            image: api::tests::data_url("png", &api::tests::png(10, 10)),
            format: api::Format::Png,
            width: 10,
            height: 10,
            image_sha256: "a".repeat(64),
            source: crate::language::SourceLanguage::Known(Language::Ja),
            target: Language::Vi,
            bypass_cache: false,
            translator: crate::jobs::TranslatorView::Local,
        };
        let job_id = api.jobs.submit(owner.clone(), page).unwrap().id;
        tokio::time::timeout(Duration::from_secs(5), async {
            while api.jobs.get(&owner, job_id).unwrap().status != crate::jobs::Status::Done {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let path = format!("/v5/jobs/{job_id}");
        let get_tag = pairing::request_tag(&client, "GET", &path, &identity.session_id);
        let get_req = Request::builder()
            .method(Method::GET)
            .uri(&path)
            .header(header::HOST, "127.0.0.1:8767")
            .header(CLIENT_HEADER, CLIENT)
            .header(pairing::ID_HEADER, &id)
            .header(pairing::AUTH_HEADER, &get_tag)
            .body(Body::empty())
            .unwrap();
        let (status, body) = open_reply(handle(State(Arc::clone(&api)), get_req).await, &client, &identity.session_id, &get_tag).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"].as_str(), Some("done"));

        closing.cancel();

        for method in [Method::GET, Method::DELETE] {
            let tag = pairing::request_tag(&client, method.as_str(), &path, &identity.session_id);
            let req = Request::builder()
                .method(method.clone())
                .uri(&path)
                .header(header::HOST, "127.0.0.1:8767")
                .header(CLIENT_HEADER, CLIENT)
                .header(pairing::ID_HEADER, &id)
                .header(pairing::AUTH_HEADER, &tag)
                .body(Body::empty())
                .unwrap();
            let (status, body) = open_reply(handle(State(Arc::clone(&api)), req).await, &client, &identity.session_id, &tag).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method}: {body}");
            assert_eq!(body["code"].as_str(), Some("closed"), "{method}: {body}");
            assert!(body.get("result").is_none(), "{method}: {body}");
        }
    }
}
