//! The API client ignores proxy settings from the environment:
//! a proxy set in `HTTPS_PROXY` and the
//! like would see every request. Setting variables in this process would race
//! the other tests (and is `unsafe` since Rust 2024), so the requests run in a
//! child process started with them. A control client without `no_proxy`
//! must reach the fake proxy, which proves the variables are in force there.
//! Everything listens on 127.0.0.1.
#![expect(clippy::unwrap_used, reason = "test harness: a broken socket must abort the test at once")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use manga_lens_core::api_client::{ApiClient, Endpoint};
use manga_lens_core::api_key::ApiUrl;

const TARGET: &str = "MANGA_LENS_TEST_TARGET";
const PROXY: &str = "MANGA_LENS_TEST_PROXY";

/// A server on 127.0.0.1 that answers every request with `{}` and counts them.
fn counting() -> (u16, Arc<AtomicUsize>, Arc<AtomicBool>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (hits, stop) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let (count, done) = (Arc::clone(&hits), Arc::clone(&stop));
    let server = std::thread::spawn(move || {
        while !done.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    count.fetch_add(1, Ordering::SeqCst);
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut buffer = [0_u8; 8192];
                    let _read = stream.read(&mut buffer);
                    let _written = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });
    (port, hits, stop, server)
}

#[test]
fn proxy_variables_in_the_environment_are_ignored() {
    let (target, target_hits, target_stop, target_server) = counting();
    let (proxy, proxy_hits, proxy_stop, proxy_server) = counting();
    let proxy_url = format!("http://127.0.0.1:{proxy}");
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", "child_sends_both_requests", "--ignored", "--test-threads=1"]).env(TARGET, target.to_string()).env(PROXY, &proxy_url);
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
        child.env(name, &proxy_url);
    }
    let status = child.env_remove("NO_PROXY").env_remove("no_proxy").status().unwrap();
    target_stop.store(true, Ordering::SeqCst);
    proxy_stop.store(true, Ordering::SeqCst);
    target_server.join().unwrap();
    proxy_server.join().unwrap();
    assert!(status.success(), "the child test failed: {status}");
    assert_eq!(target_hits.load(Ordering::SeqCst), 1, "the app's client went straight to the provider");
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1, "the control client used the proxy: the variables were in force");
}

#[test]
#[ignore = "run by proxy_variables_in_the_environment_are_ignored in a child process with proxy variables set"]
fn child_sends_both_requests() {
    let target: u16 = std::env::var(TARGET).unwrap().parse().unwrap();
    assert!(std::env::var("HTTPS_PROXY").unwrap() == std::env::var(PROXY).unwrap(), "started by the parent test");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let ApiUrl::Loopback(url) = ApiUrl::parse(&format!("http://127.0.0.1:{target}/v1/chat/completions")).unwrap() else { panic!("an http address") };
        let answer = ApiClient::new().unwrap().complete(&Endpoint::Loopback { url }, &serde_json::json!({"model": "m"}), &|| false).await.unwrap();
        assert_eq!(answer, serde_json::json!({}));

        // The control: the same TLS setup but proxies from the environment left on.
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        #[expect(clippy::disallowed_methods, reason = "a client that honours proxy variables, as the control")]
        let control = reqwest::Client::builder().tls_backend_preconfigured(tls).build().unwrap();
        let status = control.get(format!("http://127.0.0.1:{target}/control")).send().await.unwrap().status();
        assert_eq!(status, 200);
    });
}
