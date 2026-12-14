//! Integration tests for per-request `X-Manga-Language` selection on the
//! extension API.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use manga_lens_core::api::PageRequest;
use manga_lens_core::cache::Key;
use manga_lens_core::i18n::{self, Lang, Msg};
use manga_lens_core::jobs::{Generation, JobError, Jobs, Pipeline, StageId, Stages, TranslatorView};
use manga_lens_core::pairing::Pairing;
use manga_lens_core::preferences::Store;
use manga_lens_core::server::{self, Identity};
use manga_lens_core::text::{self, Text};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const SESSION: &str = "s1";
const CLIENT: &str = "X-Manga-Client: extension-v5";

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
        stages.run(StageId::Detect, Msg::text(&Text::FindingText), async { Ok(()) }).await?;
        Ok(Page { width: input.width })
    }
}

struct Server {
    port: u16,
    shutdown: CancellationToken,
    _folder: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

struct Reply {
    status: u16,
    #[expect(dead_code, reason = "kept for parity with the raw HTTP test harness")]
    headers: HashMap<String, String>,
    body: Value,
}

async fn start() -> Result<Server, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    let port = listener.local_addr()?.port();
    let identity = Identity {
        version: "0.25.21",
        installation_id: "i".repeat(32),
        session_id: SESSION.to_owned(),
    };
    let folder = tempfile::tempdir()?;
    let pairing = Arc::new(Pairing::load(folder.path()));
    let ready = Arc::new(AtomicBool::new(true));
    let shutdown = CancellationToken::new();
    let jobs = Jobs::new(Fake(Some(TranslatorView::Local)), None, Generation::default(), CancellationToken::new());
    let (preferences, _) = Store::load(folder.path().join("preferences.json"));
    tokio::spawn(server::serve(
        listener,
        identity,
        pairing,
        Arc::new(preferences),
        jobs,
        ready,
        shutdown.clone(),
    ));
    Ok(Server { port, shutdown, _folder: folder })
}

async fn send(port: u16, head: &str, body: &[u8]) -> Result<Reply, Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    let mut bytes = format!("{head}\r\nConnection: close\r\n\r\n").into_bytes();
    bytes.extend_from_slice(body);
    stream.write_all(&bytes).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n").ok_or("missing HTTP header separator")?;
    let head_bytes = raw.get(..split).ok_or("missing HTTP head")?;
    let body_bytes = raw.get(split + 4..).ok_or("missing HTTP body")?;
    let head_str = String::from_utf8(head_bytes.to_vec())?;
    let mut lines = head_str.lines();
    let status_line = lines.next().ok_or("missing HTTP status line")?;
    let status: u16 = status_line.split(' ').nth(1).ok_or("missing HTTP status code")?.parse()?;
    let headers = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_owned()))
        .collect();
    Ok(Reply {
        status,
        headers,
        body: serde_json::from_slice(body_bytes).unwrap_or(Value::Null),
    })
}

fn request_with_host(method: &str, path: &str, host: &str, extra: &[&str]) -> String {
    let mut lines = vec![format!("{method} {path} HTTP/1.1"), format!("Host: {host}")];
    lines.extend(extra.iter().filter(|line| !line.is_empty()).map(|line| (*line).to_owned()));
    lines.join("\r\n")
}

#[tokio::test]
async fn request_language_header_selects_error_language_without_changing_app_language() {
    i18n::set(Lang::Vi);
    let server = start().await.unwrap();
    let host = format!("127.0.0.1:{}", server.port);
    let en_not_paired = text::render(Lang::En, &Text::BrowserNotPairedWithAppOpen);
    let vi_not_paired = text::render(Lang::Vi, &Text::BrowserNotPairedWithAppOpen);
    let en_invalid_host = text::render(Lang::En, &Text::InvalidHost);

    // 1. X-Manga-Language: en -> English not-paired error.
    i18n::set(Lang::Vi);
    let reply = send(
        server.port,
        &request_with_host("GET", "/v5/health", &host, &[CLIENT, "X-Manga-Language: en"]),
        b"",
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 403);
    assert_eq!(reply.body["code"], "not-paired");
    assert_eq!(reply.body["error"], en_not_paired);

    // 2. X-Manga-Language: vi -> Vietnamese not-paired error.
    i18n::set(Lang::Vi);
    let reply = send(
        server.port,
        &request_with_host("GET", "/v5/health", &host, &[CLIENT, "X-Manga-Language: vi"]),
        b"",
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 403);
    assert_eq!(reply.body["code"], "not-paired");
    assert_eq!(reply.body["error"], vi_not_paired);

    // 3. Missing X-Manga-Language -> falls back to app interface language (Vi).
    i18n::set(Lang::Vi);
    let reply = send(
        server.port,
        &request_with_host("GET", "/v5/health", &host, &[CLIENT]),
        b"",
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 403);
    assert_eq!(reply.body["code"], "not-paired");
    assert_eq!(reply.body["error"], vi_not_paired);

    // 4. Unknown X-Manga-Language: fr -> falls back to app interface language (Vi).
    i18n::set(Lang::Vi);
    let reply = send(
        server.port,
        &request_with_host("GET", "/v5/health", &host, &[CLIENT, "X-Manga-Language: fr"]),
        b"",
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 403);
    assert_eq!(reply.body["code"], "not-paired");
    assert_eq!(reply.body["error"], vi_not_paired);

    // 5. Repeated X-Manga-Language header (vi and en) -> falls back to app interface language (Vi).
    i18n::set(Lang::Vi);
    let reply = send(
        server.port,
        &request_with_host(
            "GET",
            "/v5/health",
            &host,
            &[CLIENT, "X-Manga-Language: vi", "X-Manga-Language: en"],
        ),
        b"",
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 403);
    assert_eq!(reply.body["code"], "not-paired");
    assert_eq!(reply.body["error"], vi_not_paired);

    // 5b. Repeated X-Manga-Language header (en then vi) -> falls back to app interface language (Vi).
    i18n::set(Lang::Vi);
    let reply = send(
        server.port,
        &request_with_host(
            "GET",
            "/v5/health",
            &host,
            &[CLIENT, "X-Manga-Language: en", "X-Manga-Language: vi"],
        ),
        b"",
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 403);
    assert_eq!(reply.body["code"], "not-paired");
    assert_eq!(reply.body["error"], vi_not_paired);

    // 6. Bad Host header with X-Manga-Language: en -> host error in English.
    i18n::set(Lang::Vi);
    let reply = send(
        server.port,
        &request_with_host(
            "GET",
            "/v5/health",
            &format!("evil.example:{}", server.port),
            &[CLIENT, "X-Manga-Language: en"],
        ),
        b"",
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 403);
    assert_eq!(reply.body["code"], "host");
    assert_eq!(reply.body["error"], en_invalid_host);

    // App interface language must remain unchanged after all requests.
    assert_eq!(i18n::current(), Lang::Vi);
}
