//! The HTTPS client of `tls.rs` against a real TLS server on 127.0.0.1.
//! Its certificate (`tests/fixtures/tls`, made with openssl for these tests
//! only) is signed by a test CA that no system trusts. The client must end
//! the handshake over the certificate, even when the builder is told to
//! accept anything: the rustls configuration of `tls::builder` is used as is.
//! A control client that trusts the test CA gets the page, so a refusal comes
//! from the certificate check and not from a broken server.
#![expect(clippy::unwrap_used, reason = "test harness: a broken socket or handshake must abort the test at once")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const CA: &[u8] = include_bytes!("fixtures/tls/ca.der");
const CERT: &[u8] = include_bytes!("fixtures/tls/server.der");
const KEY: &[u8] = include_bytes!("fixtures/tls/server.key.der");

/// A TLS server for one connection on 127.0.0.1. The thread ends with what
/// the handshake ended with: an error naming the client's alert, or Ok.
fn serve_once() -> (u16, JoinHandle<Result<(), String>>) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(CERT.to_vec())], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY.to_vec())))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut tcp, _) = listener.accept().map_err(|error| error.to_string())?;
        tcp.set_read_timeout(Some(Duration::from_secs(15))).map_err(|error| error.to_string())?;
        let mut connection = rustls::ServerConnection::new(Arc::new(config)).map_err(|error| error.to_string())?;
        while connection.is_handshaking() {
            connection.complete_io(&mut tcp).map_err(|error| error.to_string())?;
        }
        let mut stream = rustls::Stream::new(&mut connection, &mut tcp);
        let mut request = [0_u8; 1024];
        stream.read(&mut request).map_err(|error| error.to_string())?;
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").map_err(|error| error.to_string())?;
        Ok(())
    });
    (port, server)
}

/// The request fails to connect, and the server saw the client refuse.
async fn assert_refused(client: &reqwest::Client, port: u16, server: JoinHandle<Result<(), String>>) {
    let error = client.get(format!("https://127.0.0.1:{port}/")).send().await.unwrap_err();
    assert!(error.is_connect(), "{error:?}");
    assert!(format!("{error:?}").contains("InvalidCertificate(UnknownIssuer)"), "refused for its certificate: {error:?}");
    let ended = server.join().unwrap().unwrap_err();
    assert!(ended.contains("alert"), "the client ended the handshake over the certificate: {ended}");
}

/// The control: a client that trusts the test CA gets the page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_test_server_works_for_a_client_that_trusts_it() {
    let (port, server) = serve_once();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(CA.to_vec())).unwrap();
    let trusting = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    #[expect(clippy::disallowed_methods, reason = "a client that trusts the test CA, as a control")]
    let client = reqwest::Client::builder().tls_backend_preconfigured(trusting).no_proxy().timeout(Duration::from_secs(15)).build().unwrap();
    let page = client.get(format!("https://127.0.0.1:{port}/")).send().await.unwrap().text().await.unwrap();
    assert_eq!(page, "ok");
    server.join().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_certificate_from_an_untrusted_ca_is_refused() {
    let (port, server) = serve_once();
    let client = manga_lens_core::tls::builder().unwrap().timeout(Duration::from_secs(15)).build().unwrap();
    assert_refused(&client, port, server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telling_the_builder_to_accept_anything_changes_nothing() {
    let (port, server) = serve_once();
    #[expect(clippy::disallowed_methods, reason = "proves these flags cannot weaken the TLS of tls::builder")]
    let client = manga_lens_core::tls::builder()
        .unwrap()
        .tls_danger_accept_invalid_certs(true)
        .tls_danger_accept_invalid_hostnames(true)
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    assert_refused(&client, port, server).await;
}
