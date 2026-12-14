//! Attacks on the extension API, over raw TCP so every
//! header is exactly what a hostile page, extension or process could send.
#![expect(clippy::unwrap_used, reason = "test harness: a broken socket or reply must abort the test at once")]

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use base64::Engine as _;
use manga_lens_core::api::PageRequest;
use manga_lens_core::cache::Key;
use manga_lens_core::jobs::{Generation, JobError, Jobs, Pipeline, StageId, Stages, TranslatorView};
use manga_lens_core::language::Language;
use manga_lens_core::pairing::{Answer, MAX_WRONG, Pairing, client_of, hello_proof, id_of, pair_app_proof, pair_client_proof, request_tag};
use manga_lens_core::preferences::{PreferencesError, Store};
use manga_lens_core::seal;
use manga_lens_core::server::{self, Identity};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const SESSION: &str = "s1";
const NONCE: &str = "7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f";

/// Client keys (SHA-256 of each extension's secret) of two paired browsers
/// (say Edge and Firefox) and of two that are not.
fn paired() -> String {
    client_of(&"a1".repeat(32))
}
fn paired_too() -> String {
    client_of(&"b2".repeat(32))
}
fn new() -> String {
    client_of(&"c3".repeat(32))
}
fn other_new() -> String {
    client_of(&"d4".repeat(32))
}

#[derive(Serialize, Deserialize)]
struct Page {
    width: u32,
}

struct Fake(Option<TranslatorView>);

impl Pipeline for Fake {
    type Input = PageRequest;
    type Output = Page;
    type Config = TranslatorView;

    fn config(&self) -> Option<TranslatorView> {
        self.0.clone()
    }

    fn translator_view(&self, translator: &TranslatorView) -> TranslatorView {
        translator.clone()
    }

    fn cache_key(&self, _: &TranslatorView, _: &PageRequest) -> Option<Key> {
        None
    }

    fn usable(&self, _: &PageRequest, _: &Page) -> bool {
        true
    }

    fn weight(&self, _: &Page) -> usize {
        0
    }

    async fn run(&self, _: TranslatorView, input: PageRequest, stages: &Stages) -> Result<Page, JobError> {
        stages.run(StageId::Detect, manga_lens_core::i18n::Msg::capture(|| "Đang tìm vùng chữ…".to_owned()), async { Ok(()) }).await?;
        Ok(Page { width: input.width })
    }
}

struct Server {
    port: u16,
    ready: Arc<AtomicBool>,
    pairing: Arc<Pairing>,
    shutdown: CancellationToken,
    _folder: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// A valid pairing code that is not `code`.
fn wrong(code: &str) -> String {
    let first = if code.starts_with('2') { '3' } else { '2' };
    std::iter::once(first).chain(code.chars().skip(1)).collect()
}

/// Pairs `client` the way a browser does, with the code the window shows.
fn pair(pairing: &Pairing, client: &str) {
    let request = match pairing.ask(client, Instant::now()) { Answer::Pending { request } => Some(request), _ => None }.unwrap();
    let code = pairing.view(Instant::now()).code.unwrap();
    pairing.confirm(client, &request, NONCE, SESSION, &pair_client_proof(client, &code, NONCE, SESSION), Instant::now()).unwrap();
}

async fn start(ready: bool) -> Server {
    start_with_translator(ready, Some(TranslatorView::Local)).await
}

async fn start_with_translator(ready: bool, translator: Option<TranslatorView>) -> Server {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let identity = Identity { version: "0.24.0", installation_id: "i".repeat(32), session_id: SESSION.to_owned() };
    let folder = tempfile::tempdir().unwrap();
    // Paired through the real path: the list on disk is sealed for this account.
    let first = Pairing::load(folder.path());
    pair(&first, &paired());
    pair(&first, &paired_too());
    let pairing = Arc::new(Pairing::load(folder.path()));
    let ready = Arc::new(AtomicBool::new(ready));
    let shutdown = CancellationToken::new();
    let jobs = Jobs::new(Fake(translator), None, Generation::default(), CancellationToken::new());
    let (preferences, _) = Store::load(folder.path().join("preferences.json"));
    tokio::spawn(server::serve(listener, identity, Arc::clone(&pairing), Arc::new(preferences), jobs, Arc::clone(&ready), shutdown.clone()));
    Server { port, ready, pairing, shutdown, _folder: folder }
}

async fn start_with_closing(closing: CancellationToken) -> (Server, Arc<Store>) {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let identity = Identity { version: "0.24.0", installation_id: "i".repeat(32), session_id: SESSION.to_owned() };
    let folder = tempfile::tempdir().unwrap();
    let first = Pairing::load(folder.path());
    pair(&first, &paired());
    pair(&first, &paired_too());
    let pairing = Arc::new(Pairing::load(folder.path()));
    let ready = Arc::new(AtomicBool::new(true));
    let shutdown = CancellationToken::new();
    let jobs = Jobs::new(Fake(Some(TranslatorView::Local)), None, Generation::default(), closing);
    let (preferences, _) = Store::load(folder.path().join("preferences.json"));
    let preferences = Arc::new(preferences);
    tokio::spawn(server::serve(listener, identity, Arc::clone(&pairing), Arc::clone(&preferences), jobs, Arc::clone(&ready), shutdown.clone()));
    (Server { port, ready, pairing, shutdown, _folder: folder }, preferences)
}

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    /// The bytes on the wire.
    raw: Vec<u8>,
    /// The JSON of the answer: opened first when it came sealed.
    body: Value,
    sealed: bool,
}

/// Sends `head` (request line and headers, without the blank line) and `body`.
async fn send(port: u16, head: &str, body: impl AsRef<[u8]>) -> Reply {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
    let mut bytes = format!("{head}\r\nConnection: close\r\n\r\n").into_bytes();
    bytes.extend_from_slice(body.as_ref());
    stream.write_all(&bytes).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(raw.get(..split).unwrap().to_vec()).unwrap();
    let body = raw.get(split + 4..).unwrap().to_vec();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers = lines.filter_map(|line| line.split_once(": ")).map(|(k, v)| (k.to_ascii_lowercase(), v.to_owned())).collect();
    Reply { status, headers, body: serde_json::from_slice(&body).unwrap_or(Value::Null), raw: body, sealed: false }
}

/// Opens a sealed answer to `client`'s `method path`, as the extension does;
/// a plain answer (an error before the browser is known) is left as it is.
fn opened(mut reply: Reply, client: &str, method: &str, path: &str) -> Reply {
    if reply.headers.get("content-type").map(String::as_str) == Some(seal::CONTENT_TYPE) {
        let tag = request_tag(client, method, path, SESSION);
        let plain = seal::open(&seal::reply_key(client, SESSION).unwrap(), &seal::reply_aad(&tag, reply.status), &reply.raw).unwrap();
        reply.body = serde_json::from_slice(&plain).unwrap();
        reply.sealed = true;
    }
    reply
}

/// `plain` sealed for `client`'s `method path` in this session.
fn sealed(client: &str, method: &str, path: &str, plain: &[u8]) -> Vec<u8> {
    seal::seal(&seal::request_key(client, SESSION).unwrap(), &seal::request_aad(method, path, SESSION), plain).unwrap()
}

fn request(method: &str, path: &str, port: u16, extra: &[&str]) -> String {
    let mut lines = vec![format!("{method} {path} HTTP/1.1"), format!("Host: 127.0.0.1:{port}")];
    // An empty entry stands for a header left out (a blank line would end the head).
    lines.extend(extra.iter().filter(|line| !line.is_empty()).map(|line| (*line).to_owned()));
    lines.join("\r\n")
}

const CLIENT: &str = "X-Manga-Client: extension-v5";

/// What the extension sends on a request: no `Origin` (Chromium leaves it
/// out), the client header, its name and the tag of this request.
fn from(client: &str, method: &str, path: &str) -> [String; 3] {
    [CLIENT.to_owned(), format!("X-Manga-Id: {}", id_of(client)), format!("X-Manga-Auth: {}", request_tag(client, method, path, SESSION))]
}

async fn get(port: u16, path: &str, client: &str) -> Reply {
    let [a, b, c] = from(client, "GET", path);
    opened(send(port, &request("GET", path, port, &[&a, &b, &c]), "").await, client, "GET", path)
}

async fn hello(port: u16, client: Option<&str>) -> Reply {
    let id = client.map(|client| format!("X-Manga-Id: {}", id_of(client)));
    let nonce = format!("X-Manga-Nonce: {NONCE}");
    let mut extra = vec![CLIENT, &nonce];
    if let Some(id) = &id {
        extra.push(id);
    }
    send(port, &request("GET", "/v5/hello", port, &extra), "").await
}

async fn pair_start(port: u16, key: &str) -> Reply {
    send(port, &request("POST", "/v5/pair/start", port, &[CLIENT, &format!("X-Manga-Key: {key}"), "Content-Length: 0"]), "").await
}

async fn pair_confirm(port: u16, key: &str, request_id: &str, proof: &str) -> Reply {
    let head = request(
        "POST",
        "/v5/pair/confirm",
        port,
        &[
            CLIENT,
            &format!("X-Manga-Key: {key}"),
            &format!("X-Manga-Nonce: {NONCE}"),
            &format!("X-Manga-Pair-Proof: {proof}"),
            &format!("X-Manga-Pair-Request: {request_id}"),
            "Content-Length: 0",
        ],
    );
    send(port, &head, "").await
}

fn png(width: u32, height: u32) -> String {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

const SEALED: &str = "Content-Type: application/octet-stream";

async fn post_job(port: u16, client: &str, body: &Value) -> Reply {
    let packet = sealed(client, "POST", "/v5/jobs", body.to_string().as_bytes());
    let length = format!("Content-Length: {}", packet.len());
    let [a, b, c] = from(client, "POST", "/v5/jobs");
    let head = request("POST", "/v5/jobs", port, &[&a, &b, &c, SEALED, &length]);
    opened(send(port, &head, &packet).await, client, "POST", "/v5/jobs")
}

async fn put_preferences(port: u16, client: &str, body: &str) -> Reply {
    let packet = sealed(client, "PUT", "/v5/preferences", body.as_bytes());
    let length = format!("Content-Length: {}", packet.len());
    let [a, b, c] = from(client, "PUT", "/v5/preferences");
    opened(send(port, &request("PUT", "/v5/preferences", port, &[&a, &b, &c, SEALED, &length]), &packet).await, client, "PUT", "/v5/preferences")
}

fn assert_no_cors(reply: &Reply) {
    assert!(!reply.headers.keys().any(|key| key.starts_with("access-control-")), "{:?}", reply.headers);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_proves_the_app_only_to_a_paired_browser() {
    let server = start(true).await;
    let known = hello(server.port, Some(&paired())).await;
    assert_eq!(known.status, 200);
    assert_eq!((known.body["apiVersion"].as_u64(), known.body["paired"].as_bool(), known.body["sessionId"].as_str()), (Some(5), Some(true), Some(SESSION)));
    assert_eq!(known.body["port"].as_u64(), Some(u64::from(server.port)));
    assert_eq!(known.body["proof"].as_str(), Some(hello_proof(&paired(), NONCE, SESSION, server.port).as_str()), "bound to the nonce, the session and this port");
    assert_no_cors(&known);

    for stranger in [hello(server.port, Some(&new())).await, hello(server.port, None).await] {
        assert_eq!((stranger.status, stranger.body["paired"].as_bool()), (200, Some(false)));
        assert!(stranger.body.get("proof").is_none(), "nothing to prove to a stranger: {}", stranger.body);
        assert!(stranger.body.get("preferences").is_none() && stranger.body.get("version").is_none(), "nor anything else");
    }
    let no_nonce = send(server.port, &request("GET", "/v5/hello", server.port, &[CLIENT]), "").await;
    assert_eq!((no_nonce.status, no_nonce.body["code"].as_str()), (400, Some("nonce")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_needs_the_tag_of_this_request_this_session_and_this_browser() {
    let server = start(true).await;
    let path = "/v5/health";
    let id = format!("X-Manga-Id: {}", id_of(&paired()));
    let tag = |method: &str, path: &str, session: &str, client: &str| format!("X-Manga-Auth: {}", request_tag(client, method, path, session));
    for (name, auth) in [
        ("another path", tag("GET", "/v5/preferences", SESSION, &paired())),
        ("another method", tag("DELETE", path, SESSION, &paired())),
        ("an earlier app session", tag("GET", path, "s0", &paired())),
        ("another browser's key", tag("GET", path, SESSION, &paired_too())),
        ("no tag", String::new()),
        ("not hex", "X-Manga-Auth: xyz".to_owned()),
    ] {
        let head = request("GET", path, server.port, &[CLIENT, &id, &auth]);
        let reply = send(server.port, &head, "").await;
        assert_eq!((reply.status, reply.body["code"].as_str()), (403, Some("auth")), "{name}");
        assert_ne!(reply.headers.get("content-type").map(String::as_str), Some(seal::CONTENT_TYPE), "{name}: nothing sealed for an unknown request");
    }
    for (name, who) in [("unknown name", format!("X-Manga-Id: {}", id_of(&new()))), ("the client key itself", format!("X-Manga-Id: {}", paired())), ("no name", String::new())] {
        let head = request("GET", path, server.port, &[CLIENT, &who, &tag("GET", path, SESSION, &paired())]);
        assert_eq!(send(server.port, &head, "").await.body["code"], "not-paired", "{name}");
    }
    let [_, a, b] = from(&paired(), "GET", path);
    let missing = send(server.port, &request("GET", path, server.port, &[&a, &b]), "").await;
    assert_eq!((missing.status, missing.body["code"].as_str()), (403, Some("client")));
    for (old, path) in [("extension-v3", "/v3/health"), ("extension-v4", "/v4/health")] {
        let reply = send(server.port, &request("GET", path, server.port, &[&format!("X-Manga-Client: {old}"), "X-Manga-Secret: 0000"]), "").await;
        assert_eq!((reply.status, reply.body["code"].as_str()), (403, Some("client-version")), "a {old} extension is told to reinstall");
    }
    assert_eq!(get(server.port, path, &paired()).await.status, 200, "the right tag passes");
}

/// Every answer to a known browser, errors included, is sealed to that
/// request and its status: nothing readable on the wire, nothing that opens
/// with another browser's key, for another request or with another status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_answer_is_sealed_to_its_request_and_status() {
    let server = start(true).await;
    let health = get(server.port, "/v5/health", &paired()).await;
    assert_eq!((health.status, health.sealed, health.body["ready"].as_bool()), (200, true, Some(true)));
    let missing_job = get(server.port, "/v5/jobs/00000000-0000-4000-8000-000000000000", &paired()).await;
    assert_eq!((missing_job.status, missing_job.sealed, missing_job.body["code"].as_str()), (404, true, Some("job")));
    let refused = put_preferences(server.port, &paired(), r#"{"theme":"dark"}"#).await;
    assert_eq!((refused.status, refused.sealed), (400, true));
    let job = post_job(server.port, &paired(), &json!({"image": png(10, 10), "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}})).await;
    assert_eq!((job.status, job.sealed), (202, true));
    for reply in [&health, &missing_job, &refused, &job] {
        assert!(!reply.raw.windows(6).any(|window| window == b"status" || window == b"\"ready"), "no plaintext on the wire");
        assert!(!reply.headers.contains_key("x-manga-proof"), "sealed replies must not include x-manga-proof");
    }
    let key = seal::reply_key(&paired(), SESSION).unwrap();
    let tag = request_tag(&paired(), "GET", "/v5/health", SESSION);
    assert!(seal::open(&key, &seal::reply_aad(&tag, 200), &health.raw).is_ok());
    let mut changed = health.raw.clone();
    let last = changed.len() - 1;
    changed[last] ^= 1;
    assert!(seal::open(&key, &seal::reply_aad(&tag, 200), &changed).is_err(), "a changed byte");
    assert!(seal::open(&key, &seal::reply_aad(&tag, 500), &health.raw).is_err(), "another status");
    assert!(seal::open(&key, &seal::reply_aad(&request_tag(&paired(), "GET", "/v5/preferences", SESSION), 200), &health.raw).is_err(), "another request");
    assert!(seal::open(&seal::reply_key(&paired_too(), SESSION).unwrap(), &seal::reply_aad(&tag, 200), &health.raw).is_err(), "another browser");
}

/// What a program holding the port, or anyone else, can do with a body:
/// a plain one, one sealed for another browser, another route or another
/// session, or one changed on the way, is refused; nothing is queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_opens_only_for_its_browser_route_and_session() {
    let server = start(true).await;
    let job = json!({"image": png(10, 10), "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}}).to_string();
    let [a, b, c] = from(&paired(), "POST", "/v5/jobs");
    let mut changed = sealed(&paired(), "POST", "/v5/jobs", job.as_bytes());
    changed[seal::OVERHEAD] ^= 1;
    for (name, body) in [
        ("plain JSON sent as a packet", job.clone().into_bytes()),
        ("sealed for another browser", sealed(&paired_too(), "POST", "/v5/jobs", job.as_bytes())),
        ("sealed for another route", sealed(&paired(), "PUT", "/v5/preferences", job.as_bytes())),
        ("sealed in another session", seal::seal(&seal::request_key(&paired(), "s0").unwrap(), &seal::request_aad("POST", "/v5/jobs", "s0"), job.as_bytes()).unwrap()),
        ("changed on the way", changed),
    ] {
        let head = request("POST", "/v5/jobs", server.port, &[&a, &b, &c, SEALED, &format!("Content-Length: {}", body.len())]);
        let reply = opened(send(server.port, &head, &body).await, &paired(), "POST", "/v5/jobs");
        assert_eq!((reply.status, reply.body["code"].as_str()), (400, Some("sealed")), "{name}");
    }
    let plain = request("POST", "/v5/jobs", server.port, &[&a, &b, &c, "Content-Type: application/json", &format!("Content-Length: {}", job.len())]);
    assert_eq!(opened(send(server.port, &plain, &job).await, &paired(), "POST", "/v5/jobs").status, 415, "plain JSON body must be rejected with 415");
    assert_eq!(get(server.port, "/v5/health", &paired()).await.body["queue"]["pending"], 0, "nothing was queued");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_paired_browser_reads_or_changes_the_preferences() {
    let server = start(true).await;
    for reply in [get(server.port, "/v5/preferences", &new()).await, put_preferences(server.port, &new(), r#"{"target":"en"}"#).await] {
        assert_eq!((reply.status, reply.body["code"].as_str()), (403, Some("not-paired")));
    }
    let health = get(server.port, "/v5/health", &paired()).await;
    assert_eq!(health.body["preferences"], json!({"source": "ja", "target": "vi", "interface": "vi", "theme": "auto", "revision": 1, "changedAt": {"languages": 0, "interface": 0}}));

    let changed = put_preferences(server.port, &paired(), r#"{"target":"en"}"#).await;
    assert_eq!((changed.status, changed.body["target"].as_str(), changed.body["revision"].as_u64()), (200, Some("en"), Some(2)));
    // Another paired browser sees it at its next call.
    assert_eq!(get(server.port, "/v5/health", &paired_too()).await.body["preferences"]["target"], "en");
    assert_no_cors(&changed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_exposes_only_the_translator_view_and_preferences_never_do() {
    let server = start_with_translator(true, Some(TranslatorView::Api { host: "provider.example".to_owned() })).await;
    let client = paired();
    let health = get(server.port, "/v5/health", &client).await;
    let preferences = json!({"source": "ja", "target": "vi", "interface": "vi", "theme": "auto", "revision": 1, "changedAt": {"languages": 0, "interface": 0}});
    assert_eq!((health.status, health.sealed), (200, true));
    assert_eq!(
        health.body,
        json!({
            "service": "manga-lens",
            "apiVersion": 5,
            "version": "0.24.0",
            "installationId": "i".repeat(32),
            "sessionId": SESSION,
            "ready": true,
            "queue": {"pending": 0, "limit": 12},
            "preferences": preferences,
            "translator": {"mode": "api", "host": "provider.example"}
        })
    );

    let read = get(server.port, "/v5/preferences", &client).await;
    assert_eq!((read.status, read.sealed, read.body), (200, true, preferences));
    for body in [r#"{"translator":{"mode":"local"}}"#, r#"{"apiUrl":"https://provider.example/v1"}"#] {
        let refused = put_preferences(server.port, &client, body).await;
        assert_eq!((refused.status, refused.sealed, refused.body["code"].as_str()), (400, true, Some("input")));
    }
    let changed = put_preferences(server.port, &client, r#"{"target":"en"}"#).await;
    assert_eq!((changed.status, changed.sealed), (200, true));
    // A PUT without a stamp (an older extension) is stamped when it arrives.
    let mut body = changed.body.clone();
    let stamps = body.as_object_mut().unwrap().remove("changedAt").unwrap();
    assert_eq!(body, json!({"source": "ja", "target": "en", "interface": "vi", "theme": "auto", "revision": 2}));
    assert!(stamps["languages"].as_u64().unwrap() > 0, "{stamps}");
    assert_eq!(stamps["interface"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_requires_the_translator_the_browser_showed() {
    let server = start_with_translator(true, Some(TranslatorView::Api { host: "provider.example".to_owned() })).await;
    let client = paired();
    let mut job = json!({"image": png(10, 10), "sourceLanguage": "ja", "targetLanguage": "vi"});
    let missing = post_job(server.port, &client, &job).await;
    assert_eq!((missing.status, missing.sealed, missing.body["code"].as_str()), (400, true, Some("input")));
    for view in [json!({"mode": "local"}), json!({"mode": "api", "host": "other.example"})] {
        job["translator"] = view;
        let changed = post_job(server.port, &client, &job).await;
        assert_eq!((changed.status, changed.sealed, changed.body["code"].as_str()), (409, true, Some("translator-changed")));
    }
    assert_eq!(get(server.port, "/v5/health", &client).await.body["queue"]["pending"], 0);
    job["translator"] = json!({"mode": "api", "host": "provider.example"});
    assert_eq!(post_job(server.port, &client, &job).await.status, 202);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_has_a_null_translator_with_no_configuration() {
    let server = start_with_translator(false, None).await;
    let health = get(server.port, "/v5/health", &paired()).await;
    assert_eq!((health.status, health.sealed, health.body.get("translator")), (200, true, Some(&Value::Null)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_cannot_set_the_theme_or_an_unreadable_language() {
    let server = start(true).await;
    for (body, code) in [
        (r#"{"theme":"dark"}"#, "input"),
        (r#"{"interface":"fr"}"#, "input"),
        (r#"{"interface":"EN"}"#, "input"),
        (r#"{"target":"xx"}"#, "language"),
        (r#"{"source":"ko"}"#, "preferences"),
        (r#"{"target":"ja"}"#, "preferences"),
        ("not json", "input"),
    ] {
        let reply = put_preferences(server.port, &paired(), body).await;
        assert_eq!((reply.status, reply.body["code"].as_str()), (400, Some(code)), "{body}");
    }
    assert_eq!(get(server.port, "/v5/preferences", &paired()).await.body["revision"], 1);
    // The interface language chosen on the welcome page reaches the app.
    let changed = put_preferences(server.port, &paired(), r#"{"interface":"en"}"#).await;
    assert_eq!((changed.status, changed.body["interface"].as_str(), changed.body["revision"].as_u64()), (200, Some("en"), Some(2)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_never_finishes_its_headers_is_cut_off() {
    let server = start(true).await;
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).await.unwrap();
    stream.write_all(format!("GET /v5/health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n", server.port).as_bytes()).await.unwrap();
    let started = Instant::now();
    let mut rest = Vec::new();
    let closed = tokio::time::timeout(server::HEADER_TIMEOUT + Duration::from_secs(5), stream.read_to_end(&mut rest)).await;
    assert!(closed.is_ok(), "the connection was closed by the server");
    assert!(started.elapsed() >= server::HEADER_TIMEOUT.saturating_sub(Duration::from_millis(500)), "not before the timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_two_images_are_read_at_once() {
    let server = start(true).await;
    let body = sealed(&paired(), "POST", "/v5/jobs", json!({"image": png(10, 10), "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}}).to_string().as_bytes());
    let [a, b, c] = from(&paired(), "POST", "/v5/jobs");
    let head = |length: usize| request("POST", "/v5/jobs", server.port, &[&a, &b, &c, SEALED, &format!("Content-Length: {length}")]);
    // Two uploads that stop halfway hold both reading slots.
    let mut slow = Vec::new();
    for _ in 0..2 {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).await.unwrap();
        stream.write_all(format!("{}\r\nConnection: close\r\n\r\n", head(body.len())).as_bytes()).await.unwrap();
        stream.write_all(&body[..10]).await.unwrap();
        slow.push(stream);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let third = tokio::spawn({
        let (port, head, body) = (server.port, head(body.len()), body.clone());
        async move { send(port, &head, &body).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!third.is_finished(), "a third image waits while two are being read");
    // One slow upload finishes: the third is read.
    let mut first = slow.remove(0);
    first.write_all(&body[10..]).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), third).await.unwrap().unwrap();
    assert_eq!(reply.status, 202);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dns_rebinding_and_foreign_hosts_are_refused() {
    let server = start(true).await;
    let [a, b, c] = from(&paired(), "GET", "/v5/health");
    for host in ["evil.example", "evil.example:80", &format!("127.0.0.1.evil.example:{}", server.port), "127.0.0.1:1", "[::1]:1"] {
        for path in ["/v5/health", "/v5/hello"] {
            let head = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{a}\r\n{b}\r\n{c}\r\nX-Manga-Nonce: {NONCE}");
            let reply = send(server.port, &head, "").await;
            assert_eq!((reply.status, reply.body["code"].as_str()), (403, Some("host")), "{host} {path}");
            assert_no_cors(&reply);
        }
    }
}

/// A page sends its own `Origin` and cannot remove it; even with a stolen
/// tag it gets nothing, and no CORS to read the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_pages_get_no_access_and_no_cors() {
    let server = start(true).await;
    let [a, b, c] = from(&paired(), "GET", "/v5/health");
    for page in ["https://evil.example", "http://127.0.0.1:8080", "null", "file://", "chrome-extension-evil://x"] {
        for (method, path) in [("GET", "/v5/health"), ("OPTIONS", "/v5/health"), ("GET", "/v5/hello"), ("POST", "/v5/pair/start")] {
            let reply = send(server.port, &request(method, path, server.port, &[&format!("Origin: {page}"), &a, &b, &c, &format!("X-Manga-Nonce: {NONCE}"), "Content-Length: 0"]), "").await;
            assert_eq!((reply.status, reply.body["code"].as_str()), (403, Some("origin")), "{method} {path} from {page}");
            assert_no_cors(&reply);
        }
    }
}

/// The Chromium case found in Edge 158: no `Origin` at all. The tag decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paired_extension_is_served_with_or_without_origin_and_never_gets_cors() {
    let server = start(true).await;
    let health = get(server.port, "/v5/health", &paired()).await;
    assert_eq!(health.status, 200);
    assert_eq!((health.body["apiVersion"].as_u64(), health.body["ready"].as_bool()), (Some(5), Some(true)));
    assert_eq!(health.headers["x-content-type-options"], "nosniff");
    assert_eq!(health.headers["cache-control"], "no-store");
    assert_no_cors(&health);

    let [a, b, c] = from(&paired_too(), "GET", "/v5/health");
    let with_origin = send(server.port, &request("GET", "/v5/health", server.port, &["Origin: moz-extension://2f1c0b3e-0000-4000-8000-000000000001", &a, &b, &c]), "").await;
    assert_eq!(with_origin.status, 200, "Firefox may send its extension origin");
    assert_no_cors(&with_origin);
}

#[tokio::test]
async fn a_page_is_refused_wherever_its_origin_stands() {
    let server = start(true).await;
    let nonce = format!("X-Manga-Nonce: {NONCE}");
    let (extension, page) = ("Origin: chrome-extension://abcdefghijklmnopabcdefghijklmnop", "Origin: https://evil.example");
    for origins in [[extension, page], [page, extension], [page, page]] {
        let reply = send(server.port, &request("GET", "/v5/hello", server.port, &[origins[0], origins[1], CLIENT, &nonce]), "").await;
        assert_eq!((reply.status, reply.body["code"].as_str()), (403, Some("origin")), "{origins:?}");
        assert_no_cors(&reply);
    }
}

/// A new browser pairs only with the code shown in the app window, and the
/// app proves the code only after the browser has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unpaired_extension_pairs_only_with_the_code_from_the_window() {
    let server = start(true).await;
    let health = get(server.port, "/v5/health", &new()).await;
    assert_eq!((health.status, health.body["code"].as_str()), (403, Some("not-paired")));
    let refused = post_job(server.port, &new(), &json!({"image": png(10, 10), "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}})).await;
    assert_eq!((refused.status, refused.body["code"].as_str()), (403, Some("not-paired")), "no job before pairing");

    let pending = pair_start(server.port, &new()).await;
    assert_eq!((pending.status, pending.body["status"].as_str()), (202, Some("pending")));
    assert!(pending.body.get("code").is_none(), "the code is never sent over the API: {}", pending.body);
    let req_id = pending.body["request"].as_str().unwrap().to_owned();
    let code = server.pairing.view(Instant::now()).code.unwrap();
    let wrong = wrong(&code);
    let guessed = pair_confirm(server.port, &new(), &req_id, &pair_client_proof(&new(), &wrong, NONCE, SESSION)).await;
    assert_eq!((guessed.status, guessed.body["code"].as_str()), (403, Some("pair-code")));
    assert!(guessed.body.get("proof").is_none(), "nothing about the code for a wrong guess");
    let late = pair_confirm(server.port, &new(), &req_id, &pair_client_proof(&new(), &code, NONCE, SESSION)).await;
    assert_eq!((late.status, late.body["code"].as_str()), (410, Some("pair-stale")), "one try per code");

    let pending2 = pair_start(server.port, &new()).await;
    assert_eq!(pending2.status, 202);
    let req_id2 = pending2.body["request"].as_str().unwrap().to_owned();
    let code = server.pairing.view(Instant::now()).code.unwrap();
    let confirmed = pair_confirm(server.port, &new(), &req_id2, &pair_client_proof(&new(), &code, NONCE, SESSION)).await;
    assert_eq!((confirmed.status, confirmed.body["status"].as_str()), (200, Some("paired")));
    assert_eq!(confirmed.body["proof"].as_str(), Some(pair_app_proof(&new(), &code, NONCE, SESSION).as_str()));
    assert_eq!(hello(server.port, Some(&new())).await.body["paired"], true);
    assert_eq!(get(server.port, "/v5/health", &new()).await.status, 200);
}

/// A check that started earlier asks for pairing while the
/// typed code is being confirmed. Whichever request arrives first, the
/// browser ends paired and the window shows no code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asking_while_the_code_is_confirmed_never_shows_a_new_code() {
    let server = start(true).await;
    let pending = pair_start(server.port, &new()).await;
    assert_eq!(pending.status, 202);
    let req_id = pending.body["request"].as_str().unwrap().to_owned();
    let code = server.pairing.view(Instant::now()).code.unwrap();
    let (key, proof) = (new(), pair_client_proof(&new(), &code, NONCE, SESSION));
    let (confirmed, asked) = tokio::join!(pair_confirm(server.port, &key, &req_id, &proof), pair_start(server.port, &key));
    assert_eq!((confirmed.status, confirmed.body["status"].as_str()), (200, Some("paired")));
    assert!(matches!((asked.status, asked.body["status"].as_str()), (202, Some("pending")) | (200, Some("paired"))), "{}", asked.body);
    // The ask after the confirm, every time.
    let after = pair_start(server.port, &new()).await;
    assert_eq!((after.status, after.body["status"].as_str()), (200, Some("paired")));
    assert!(after.body.get("proof").is_none(), "the browser trusts only the hello proof");
    let view = server.pairing.view(Instant::now());
    assert_eq!((view.code, view.refused, view.conflict), (None, false, false), "no bar in the window");

    // A paired browser asking leaves another browser's request alone.
    assert_eq!(pair_start(server.port, &other_new()).await.status, 202);
    let waiting = server.pairing.view(Instant::now()).code;
    assert_eq!(pair_start(server.port, &paired()).await.body["status"], "paired");
    let view = server.pairing.view(Instant::now());
    assert_eq!((view.code, view.conflict), (waiting, false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_codes_in_a_row_stop_pairing_until_the_user_reopens_it() {
    let server = start(true).await;
    for _ in 0..MAX_WRONG {
        let pending = pair_start(server.port, &new()).await;
        assert_eq!(pending.status, 202);
        let req_id = pending.body["request"].as_str().unwrap().to_owned();
        let code = server.pairing.view(Instant::now()).code.unwrap();
        let wrong = wrong(&code);
        assert_eq!(pair_confirm(server.port, &new(), &req_id, &pair_client_proof(&new(), &wrong, NONCE, SESSION)).await.status, 403);
    }
    let locked = pair_start(server.port, &other_new()).await;
    assert_eq!((locked.status, locked.body["code"].as_str()), (423, Some("pairing-locked")));
    assert!(server.pairing.view(Instant::now()).locked);
    server.pairing.deny();
    assert_eq!(pair_start(server.port, &other_new()).await.status, 202, "reopened in the app");
    assert_eq!(get(server.port, "/v5/health", &paired()).await.status, 200, "paired browsers were never affected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_extensions_asking_at_once_are_both_refused() {
    let server = start(true).await;
    assert_eq!(pair_start(server.port, &new()).await.status, 202);
    let second = pair_start(server.port, &other_new()).await;
    assert_eq!((second.status, second.body["code"].as_str()), (409, Some("pairing-conflict")));
    let view = server.pairing.view(Instant::now());
    assert!(view.conflict && view.code.is_none(), "nothing left to confirm");
    let malformed = send(server.port, &request("POST", "/v5/pair/start", server.port, &[CLIENT, "X-Manga-Key: ABC", "Content-Length: 0"]), "").await;
    assert_eq!((malformed.status, malformed.body["code"].as_str()), (400, Some("key")));
    let wrong_method = send(server.port, &request("GET", "/v5/pair/start", server.port, &[CLIENT]), "").await;
    assert_eq!(wrong_method.status, 405);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_confirm_checks_request_id_header_and_old_code() {
    let server = start(true).await;
    let pending = pair_start(server.port, &new()).await;
    assert_eq!(pending.status, 202);
    let req_id = pending.body["request"].as_str().unwrap().to_owned();
    assert_eq!(req_id.len(), 16);
    assert!(req_id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "request id must be 16 lowercase hex: {req_id}");

    let code = server.pairing.view(Instant::now()).code.unwrap();
    let proof = pair_client_proof(&new(), &code, NONCE, SESSION);

    let without_req = send(
        server.port,
        &request(
            "POST",
            "/v5/pair/confirm",
            server.port,
            &[
                CLIENT,
                &format!("X-Manga-Key: {}", new()),
                &format!("X-Manga-Nonce: {NONCE}"),
                &format!("X-Manga-Pair-Proof: {proof}"),
                "Content-Length: 0",
            ],
        ),
        "",
    )
    .await;
    assert_eq!((without_req.status, without_req.body["code"].as_str()), (403, Some("client-version")));

    let candidate = "0123456789abcdef".to_owned();
    let old_id = if candidate == req_id { "fedcba9876543210".to_owned() } else { candidate };
    let old = pair_confirm(server.port, &new(), &old_id, &proof).await;
    assert_eq!((old.status, old.body["code"].as_str()), (409, Some("pair-old-code")));

    let ok = pair_confirm(server.port, &new(), &req_id, &proof).await;
    assert_eq!((ok.status, ok.body["status"].as_str()), (200, Some("paired")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_bodies_are_refused_before_they_are_read() {
    let server = start(true).await;
    let [a, b, c] = from(&paired(), "POST", "/v5/jobs");
    let head = request("POST", "/v5/jobs", server.port, &[&a, &b, &c, SEALED, "Content-Length: 30000000"]);
    let reply = opened(send(server.port, &head, "").await, &paired(), "POST", "/v5/jobs");
    assert_eq!((reply.status, reply.sealed, reply.body["code"].as_str()), (413, true, Some("too-large")));

    let chunked = request("POST", "/v5/jobs", server.port, &[&a, &b, &c, SEALED, "Transfer-Encoding: chunked"]);
    assert_eq!(send(server.port, &chunked, "0\r\n\r\n").await.status, 411);

    let form = request("POST", "/v5/jobs", server.port, &[&a, &b, &c, "Content-Type: text/plain", "Content-Length: 2"]);
    assert_eq!(send(server.port, &form, "{}").await.status, 415);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pixel_bombs_and_lying_images_are_refused() {
    let server = start(true).await;
    let bomb = post_job(server.port, &paired(), &json!({"image": png(16_000, 16_000), "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}})).await;
    assert_eq!((bomb.status, bomb.body["error"].as_str()), (400, Some("Ảnh vượt giới hạn 40 triệu pixel.")));
    let fake = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode("<html><script>alert(1)</script>"));
    let lying = post_job(server.port, &paired(), &json!({"image": fake, "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}})).await;
    assert_eq!(lying.status, 400);
    let declared = post_job(server.port, &paired(), &json!({"image": png(10, 10), "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}, "width": 1, "height": 1})).await;
    assert_eq!((declared.status, declared.body["code"].as_str()), (400, Some("input")), "declared sizes are not accepted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_belong_to_the_extension_that_made_them() {
    let server = start(true).await;
    let created = post_job(server.port, &paired(), &json!({"image": png(640, 900), "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}})).await;
    assert_eq!(created.status, 202, "{}", created.body);
    let id = created.body["id"].as_str().unwrap().to_owned();
    let path = format!("/v5/jobs/{id}");

    let peek = get(server.port, &path, &paired_too()).await;
    assert_eq!(peek.status, 404, "another paired extension sees nothing");
    let [a, b, c] = from(&paired_too(), "DELETE", &path);
    let cancel = send(server.port, &request("DELETE", &path, server.port, &[&a, &b, &c]), "").await;
    assert_eq!(cancel.status, 404, "nor cancels");

    let mut done = Value::Null;
    for _ in 0..100 {
        done = get(server.port, &path, &paired()).await.body;
        if done["status"] == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(done["status"], "done", "{done}");
    assert_eq!(done["result"]["width"], 640, "the size came from the image header");
    for bad in ["/v5/jobs/not-a-uuid", "/v5/jobs/../health", &path.to_uppercase()] {
        assert_eq!(get(server.port, bad, &paired()).await.status, 404, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_queued_before_the_models_are_ready() {
    let server = start(false).await;
    let reply = post_job(server.port, &paired(), &json!({"image": png(10, 10), "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}})).await;
    assert_eq!((reply.status, reply.body["code"].as_str()), (503, Some("not-ready")));
    server.ready.store(true, std::sync::atomic::Ordering::Release);
    let reply = post_job(server.port, &paired(), &json!({"image": png(10, 10), "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}})).await;
    assert_eq!(reply.status, 202);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_preferences_is_refused_with_503_after_closing() {
    let closing = CancellationToken::new();
    let (server, preferences) = start_with_closing(closing.clone()).await;
    let rev_before = preferences.get().revision;

    closing.cancel();
    let reply = put_preferences(server.port, &paired(), r#"{"target":"en"}"#).await;
    assert_eq!((reply.status, reply.sealed, reply.body["code"].as_str()), (503, true, Some("preferences")));
    assert_eq!(preferences.get().revision, rev_before);
    assert_eq!(preferences.get().preferences.target, Language::Vi);
}

/// A languages choice stamped with the current time.
#[expect(clippy::unwrap_used, reason = "test clock helper: a clock before 1970 must abort the test")]
fn languages_now() -> manga_lens_core::preferences::Intent {
    manga_lens_core::preferences::Intent { languages: Some(manga_lens_core::preferences::now_ms().unwrap()), ..Default::default() }
}

#[test]
fn store_update_stamped_checks_gate_and_commits_admitted_write_across_concurrent_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preferences.json");
    let (store, problem) = Store::load(path.clone());
    assert!(problem.is_none());

    // 1. Refused by `admit`: returns Closed, leaves file absent and revision at 1.
    assert!(matches!(
        store.update_stamped(|| false, languages_now(), |prefs| prefs.target = Language::En),
        Err(PreferencesError::Closed)
    ));
    assert_eq!(store.get().revision, 1);
    assert!(!path.exists());

    // 2. Admitted by `admit`: applies change, writes file, advances revision to 2.
    let applied = store.update_stamped(|| true, languages_now(), |prefs| prefs.target = Language::En).unwrap();
    assert_eq!(applied.revision, 2);
    assert_eq!(applied.preferences.target, Language::En);
    let (reloaded, _) = Store::load(path);
    assert_eq!(reloaded.get().preferences.target, Language::En);

    // 3. `close` triggered on another thread from inside `admit`: the admitted update still
    // commits its write before the store becomes closed to subsequent updates.
    // (Whether `close(50ms)` itself finishes before timing out is not asserted, as disk write
    // latency can exceed 50ms on a busy runner.)
    let dir2 = tempfile::tempdir().unwrap();
    let path2 = dir2.path().join("preferences.json");
    let (store2, _) = Store::load(path2.clone());
    let store2 = Arc::new(store2);

    let (trigger_tx, trigger_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let store_bg = Arc::clone(&store2);
    let closer = std::thread::spawn(move || {
        trigger_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        store_bg.close(Duration::from_millis(50))
    });

    let committed = store2
        .update_stamped(
            || {
                trigger_tx.send(()).unwrap();
                true
            },
            languages_now(),
            |prefs| prefs.target = Language::En,
        )
        .unwrap();
    assert_eq!(committed.revision, 2);
    assert_eq!(committed.preferences.target, Language::En);

    closer.join().unwrap();
    let (reloaded2, _) = Store::load(path2);
    assert_eq!(reloaded2.get().preferences.target, Language::En);
    assert!(matches!(
        store2.update(|prefs| prefs.target = Language::Vi),
        Err(PreferencesError::Closed)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_preferences_stamps_order_updates_and_reject_invalid_stamps() {
    let server = start(true).await;
    let now_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let t1 = now_ms.saturating_sub(5_000);

    // Seed stored languages stamp at t1.
    let seed = put_preferences(server.port, &paired(), &json!({"target": "en", "languagesAt": t1}).to_string()).await;
    assert_eq!((seed.status, seed.body["target"].as_str()), (200, Some("en")));
    assert_eq!(seed.body["changedAt"]["languages"].as_u64(), Some(t1));

    // Older stamp -> 200, target unchanged, reply has changedAt.
    let older = put_preferences(
        server.port,
        &paired(),
        &json!({"target": "vi", "languagesAt": t1.saturating_sub(1_000)}).to_string(),
    )
    .await;
    assert_eq!((older.status, older.body["target"].as_str()), (200, Some("en")));
    assert_eq!(older.body["changedAt"]["languages"].as_u64(), Some(t1));
    assert_eq!(older.body["changedAt"]["interface"].as_u64(), Some(0));

    // Newer stamp -> applied.
    let t2 = t1 + 1_000;
    let newer = put_preferences(server.port, &paired(), &json!({"target": "vi", "languagesAt": t2}).to_string()).await;
    assert_eq!((newer.status, newer.body["target"].as_str()), (200, Some("vi")));
    assert_eq!(newer.body["changedAt"]["languages"].as_u64(), Some(t2));

    // Unstamped group -> applied (legacy, stamped at arrival).
    let legacy = put_preferences(server.port, &paired(), r#"{"target":"en"}"#).await;
    assert_eq!((legacy.status, legacy.body["target"].as_str()), (200, Some("en")));
    assert!(legacy.body["changedAt"]["languages"].as_u64().unwrap() >= t2);

    // Stamp without its group -> 400 input.
    let orphan = put_preferences(server.port, &paired(), &json!({"interfaceAt": t1}).to_string()).await;
    assert_eq!((orphan.status, orphan.body["code"].as_str()), (400, Some("input")));

    // Zero stamp -> 400 input.
    let zero = put_preferences(server.port, &paired(), r#"{"target":"vi","languagesAt":0}"#).await;
    assert_eq!((zero.status, zero.body["code"].as_str()), (400, Some("input")));

    // Future stamp -> 400 preferences-future and nothing changed.
    let future_stamp = now_ms + 10_000;
    let future = put_preferences(
        server.port,
        &paired(),
        &json!({"target": "vi", "languagesAt": future_stamp}).to_string(),
    )
    .await;
    assert_eq!((future.status, future.body["code"].as_str()), (400, Some("preferences-future")));

    let health = get(server.port, "/v5/health", &paired()).await;
    assert_eq!(health.body["preferences"]["target"].as_str(), Some("en"));
    assert!(health.body["preferences"]["changedAt"]["languages"].as_u64().unwrap() < future_stamp);
}
