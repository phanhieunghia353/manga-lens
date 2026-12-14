//! HTTP to the workers on 127.0.0.1: per-launch secret, no proxy, no redirects,
//! bounded response size and time. Worker replies are untrusted until the
//! contract checks in [`crate::contracts`] pass.

use crate::i18n::Msg;
use crate::text::{Text, arg, say};
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::{Secret, WorkerId, proof};
use crate::translator::{ChatBackend, TranslateError};

pub const SECRET_HEADER: &str = "X-Manga-Worker-Secret";
const HEALTH_LIMIT: usize = 256 * 1024;
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
/// llama-server's answer limit for one page.
const CHAT_LIMIT: usize = 2 * 1024 * 1024;
/// Timeout for one translation request (at most 3 per page).
const CHAT_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Error)]
pub enum HttpError {
    #[error("{}", say(&Text::TimedOut))]
    Timeout,
    #[error("{}", say(&Text::CouldNotConnect))]
    Connect,
    #[error("HTTP {status}{}", message.as_deref().map(|m| format!(": {m}")).unwrap_or_default())]
    Status { status: u16, message: Option<String> },
    #[error("{}", say(&Text::ReplyOverBytes { e0: arg(&.0) }))]
    TooLarge(usize),
    #[error("{}", say(&Text::ReplyNotJson))]
    Json,
    #[error("{}", say(&Text::ProgramPortNotOneAppS))]
    Unproven,
    #[error("{}", say(&Text::CouldNotVerifyWhichProgramHolds))]
    OwnerUnknown,
    #[error("{}", say(&Text::WorkerNotRunningRestartingSoNothing))]
    NotRunning,
    #[error("{}", say(&Text::Cancelled2))]
    Stopped,
    #[error("{}", say(&Text::HttpError { e0: arg(&.0) }))]
    Other(String),
}

fn classify(error: &reqwest::Error) -> HttpError {
    if error.is_timeout() {
        HttpError::Timeout
    } else if error.is_connect() {
        HttpError::Connect
    } else {
        HttpError::Other(error.to_string())
    }
}

/// Where a JSON `POST` goes and its limits: worker, port, path, response size, timeout.
pub struct PostTarget<'a> {
    pub worker: WorkerId,
    pub port: u16,
    pub path: &'a str,
    pub limit: usize,
    pub timeout: Duration,
}

pub struct WorkerClient {
    http: reqwest::Client,
    secret: Secret,
    /// llama-server's API key, written to its key file at each start.
    llama_key: Secret,
    /// Port → process id of the worker this app started on it.
    owners: std::sync::Mutex<std::collections::HashMap<u16, u32>>,
}

impl WorkerClient {
    /// # Errors
    /// The HTTP client cannot be built. Workers speak plain HTTP on loopback;
    /// the TLS part of [`crate::tls::builder`] is only there because reqwest
    /// needs one to build any client.
    pub fn new(secret: Secret, llama_key: Secret) -> Result<Self, HttpError> {
        let http = crate::tls::builder()
            .map_err(|error| HttpError::Other(error.to_string()))?
            .connect_timeout(Duration::from_secs(2))
            .build()
            .map_err(|error| HttpError::Other(error.to_string()))?;
        Ok(Self { http, secret, llama_key, owners: std::sync::Mutex::default() })
    }

    #[must_use]
    pub fn secret(&self) -> &Secret {
        &self.secret
    }

    #[must_use]
    pub fn llama_key(&self) -> &Secret {
        &self.llama_key
    }

    /// Records the process that serves `port`; requests then go there only while
    /// that process is the one listening.
    pub fn register(&self, port: u16, pid: u32) {
        self.owners().insert(port, pid);
    }

    pub fn unregister(&self, port: u16) {
        self.owners().remove(&port);
    }

    fn owners(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<u16, u32>> {
        // A plain map updated in single statements: nothing half-written to recover from.
        self.owners.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The process listening on `port` is the registered worker. This is the only
    /// identity check llama-server gets; Python workers also prove the secret.
    /// A port with no registration gets nothing: a job still running while the
    /// workers stop or restart must not send the key or a page to whatever binds
    /// the port meanwhile. On Windows a table that cannot be read fails closed
    /// too: a program flooding it must not get the key. Elsewhere the system
    /// cannot tell and the other checks stand alone.
    fn check_owner(&self, port: u16) -> Result<(), HttpError> {
        let Some(expected) = self.owners().get(&port).copied() else { return Err(HttpError::NotRunning) };
        match super::listener(port, expected) {
            super::Listener::Ours => Ok(()),
            super::Listener::Other => Err(HttpError::Unproven),
            super::Listener::Unknown => Err(HttpError::OwnerUnknown),
        }
    }

    fn url(port: u16, path: &str) -> String {
        format!("http://127.0.0.1:{port}{path}")
    }

    /// `GET /health`. A Python worker must prove it holds this run's secret
    /// (`proof.rs`); the secret itself is never sent here. llama-server cannot
    /// prove anything: its port is trusted from the start check on.
    ///
    /// # Errors
    /// Connection, status, size or JSON errors, or [`HttpError::Unproven`].
    pub async fn health(&self, worker: WorkerId, port: u16) -> Result<Value, HttpError> {
        // Here, not in each caller: the translator's request below carries its key.
        self.check_owner(port)?;
        let request = self.http.get(Self::url(port, "/health")).timeout(HEALTH_TIMEOUT);
        if worker == WorkerId::Translator {
            return read(request.header(AUTHORIZATION, format!("Bearer {}", self.llama_key.expose())), HEALTH_LIMIT, None, None).await;
        }
        let nonce = Secret::new();
        let expected = proof::proof(&self.secret, nonce.expose());
        read(request.header(proof::NONCE_HEADER, nonce.expose()), HEALTH_LIMIT, Some(&expected), None).await
    }

    /// A JSON `POST` with a response limit. Before a Python worker gets the
    /// secret and the page, it proves again that it is the worker this app
    /// started: the port may have changed hands if the worker died.
    ///
    /// Sends nothing once `stop` is cancelled: checked right before sending,
    /// after a Python worker's `/health` proof. A request already sent runs to
    /// its end. There is no `POST` without `stop`.
    ///
    /// # Errors
    /// Connection, status, size or JSON errors, [`HttpError::Unproven`], or
    /// [`HttpError::Stopped`].
    pub async fn post(&self, target: &PostTarget<'_>, body: &impl Serialize, stop: &CancellationToken) -> Result<Value, HttpError> {
        let bytes = serde_json::to_vec(body).map_err(|_| HttpError::Json)?;
        let request = self.http.post(Self::url(target.port, target.path)).header(CONTENT_TYPE, "application/json").body(bytes).timeout(target.timeout);
        self.check_owner(target.port)?;
        let request = if target.worker == WorkerId::Translator {
            request.header(AUTHORIZATION, format!("Bearer {}", self.llama_key.expose()))
        } else {
            self.health(target.worker, target.port).await?;
            request.header(SECRET_HEADER, self.secret.expose())
        };
        read(request, target.limit, None, Some(stop)).await
    }
}

/// Sends `request`; with `proof`, the answer must carry that proof header.
/// If `stop` is cancelled before sending, returns [`HttpError::Stopped`]
/// without sending; once sent, the request runs to its end.
async fn read(request: reqwest::RequestBuilder, limit: usize, proof: Option<&str>, stop: Option<&CancellationToken>) -> Result<Value, HttpError> {
    if stop.is_some_and(CancellationToken::is_cancelled) {
        return Err(HttpError::Stopped);
    }
    let mut response = request.send().await.map_err(|error| classify(&error))?;
    if let Some(expected) = proof {
        let given = response.headers().get(proof::PROOF_HEADER).and_then(|value| value.to_str().ok()).unwrap_or_default();
        if !proof::matches(expected, given) {
            return Err(HttpError::Unproven);
        }
    }
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| classify(&error))? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(HttpError::TooLarge(limit));
        }
        body.extend_from_slice(&chunk);
    }
    let value: Result<Value, _> = serde_json::from_slice(&body);
    if !status.is_success() {
        // Python workers answer {"error": "..."}; llama-server answers
        // {"error": {"code": N, "message": "...", "type": "..."}}.
        let message = value.ok().and_then(|v| {
            let err = v.get("error")?;
            let text = err.as_str().or_else(|| err.get("message").and_then(Value::as_str))?;
            Some(text.chars().take(500).collect())
        });
        tracing::warn!(status = status.as_u16(), "worker answered with an error status");
        return Err(HttpError::Status { status: status.as_u16(), message });
    }
    value.map_err(|_| HttpError::Json)
}

/// The translator's [`ChatBackend`]: llama-server's chat completions endpoint.
///
/// `stop` ends a translation before a request is sent (checked once, in
/// [`read`], after the port ownership check and right before sending): a
/// request already sent runs to its end (matching [`crate::jobs::Stages::run`],
/// so llama-server does not pile up dropped work), and no later pass (repair or
/// wrong-language retry) follows it.
pub struct LlamaBackend<'a> {
    pub client: &'a WorkerClient,
    pub port: u16,
    pub stop: &'a CancellationToken,
}

impl ChatBackend for LlamaBackend<'_> {
    async fn complete(&mut self, body: Value) -> Result<Value, TranslateError> {
        let target = PostTarget {
            worker: WorkerId::Translator,
            port: self.port,
            path: "/v1/chat/completions",
            limit: CHAT_LIMIT,
            timeout: CHAT_TIMEOUT,
        };
        self.client
            .post(&target, &body, self.stop)
            .await
            .map_err(|error| match error {
                HttpError::Stopped => TranslateError::Stopped,
                error => TranslateError::Backend(Msg::capture(|| say(&Text::TranslationModel2 { error: arg(&error) }))),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    // A backend whose stop is already cancelled sends nothing and returns Stopped.
    #[tokio::test]
    async fn local_cancelled_before_complete_sends_nothing() {
        let client = WorkerClient::new(Secret::new(), Secret::new()).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        client.register(port, std::process::id());

        let stop = CancellationToken::new();
        stop.cancel();
        let mut backend = LlamaBackend { client: &client, port, stop: &stop };
        let err = tokio::time::timeout(TEST_TIMEOUT, backend.complete(serde_json::json!({"messages": []}))).await.unwrap().unwrap_err();
        assert!(matches!(err, TranslateError::Stopped));
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    #[tokio::test]
    async fn read_with_cancelled_token_returns_stopped_without_connecting() {
        let client = WorkerClient::new(Secret::new(), Secret::new()).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();

        let stop = CancellationToken::new();
        stop.cancel();
        let request = client.http.get(WorkerClient::url(port, "/health"));
        let err = tokio::time::timeout(TEST_TIMEOUT, read(request, HEALTH_LIMIT, None, Some(&stop))).await.unwrap().unwrap_err();
        assert!(matches!(err, HttpError::Stopped));
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    async fn stub_500(body: String) -> HttpError {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 1024];
            let _read: usize = stream.read(&mut buf).await.unwrap();
            let reply = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });

        let client = WorkerClient::new(Secret::new(), Secret::new()).unwrap();
        let request = client.http.get(WorkerClient::url(port, "/health"));
        let err = tokio::time::timeout(TEST_TIMEOUT, read(request, HEALTH_LIMIT, None, None))
            .await
            .unwrap()
            .unwrap_err();
        server.await.unwrap();
        err
    }

    #[tokio::test]
    async fn read_extracts_plain_and_nested_error_messages_capped_at_500_chars() {
        let nested = stub_500(r#"{"error":{"code":500,"message":"context too long","type":"server_error"}}"#.to_owned()).await;
        assert!(matches!(nested, HttpError::Status { status: 500, message: Some(ref m) } if m == "context too long"), "got {nested:?}");

        let plain = stub_500(r#"{"error":"x"}"#.to_owned()).await;
        assert!(matches!(plain, HttpError::Status { status: 500, message: Some(ref m) } if m == "x"), "got {plain:?}");

        let long_msg = "a".repeat(600);
        let long_body = serde_json::json!({ "error": { "code": 500, "message": long_msg, "type": "server_error" } }).to_string();
        let capped = stub_500(long_body).await;
        let expected = "a".repeat(500);
        assert!(matches!(capped, HttpError::Status { status: 500, message: Some(ref m) } if m == &expected), "got {capped:?}");
    }
}
