//! The one way the app builds an HTTP client.
//!
//! reqwest is built with `rustls-no-provider`: TLS is rustls with ring, and a
//! server certificate is checked against the operating system's store
//! (`rustls-platform-verifier`). The configuration is handed to each client
//! here instead of being installed as the process default, so there is no
//! order to get right at start-up: reqwest panics when a client is built with
//! neither. `clippy.toml` (`disallowed-methods`) keeps every other module and
//! test from building a reqwest client itself.
//!
//! There is no way to turn certificate checks off, and no proxy is taken from
//! the environment (`HTTPS_PROXY` and the like would see every request).
//! Redirects are never followed: a 3xx is the caller's error to report.

use crate::i18n::Msg;
use crate::text::{Text, arg, say};
use std::sync::Arc;

use rustls_platform_verifier::BuilderVerifierExt;
use thiserror::Error;


#[derive(Debug, Error)]
pub enum TlsError {
    #[error("{}", say(&Text::CouldNotSetUpHttps2 { e0: arg(&.0) }))]
    Setup(Msg),
}

/// rustls with ring, its safe default TLS versions (1.2 and 1.3), the
/// system's certificate store, no client certificate.
fn config() -> Result<rustls::ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_platform_verifier()?
        .with_no_client_auth())
}

/// A reqwest client builder with the TLS above, no proxy and no redirects.
/// Callers add their own timeouts and limits.
///
/// # Errors
/// The TLS configuration cannot be made (an unusable system store).
pub fn builder() -> Result<reqwest::ClientBuilder, TlsError> {
    let tls = config().map_err(|error| TlsError::Setup(Msg::capture(|| error.to_string())))?;
    #[expect(clippy::disallowed_methods, reason = "the one place a reqwest client builder is made and given its TLS")]
    let builder = reqwest::Client::builder().tls_backend_preconfigured(tls);
    #[expect(clippy::disallowed_methods, reason = "the one place the redirect policy is set: never follow")]
    let builder = builder.no_proxy().redirect(reqwest::redirect::Policy::none());
    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing installs a process-wide provider, and a client builds anyway:
    /// the path where reqwest would panic is never taken.
    #[test]
    fn a_client_builds_without_a_process_default_provider() {
        assert!(rustls::crypto::CryptoProvider::get_default().is_none(), "nothing in the app installs one");
        builder().unwrap().build().unwrap();
        assert!(rustls::crypto::CryptoProvider::get_default().is_none(), "and building a client does not either");
    }

    #[test]
    fn the_configuration_is_ring_with_sni_and_no_client_certificate() {
        let config = config().unwrap();
        let suites = |provider: &rustls::crypto::CryptoProvider| provider.cipher_suites.iter().map(rustls::SupportedCipherSuite::suite).collect::<Vec<_>>();
        assert_eq!(suites(config.crypto_provider()), suites(&rustls::crypto::ring::default_provider()), "ring's suites, nothing else");
        assert!(config.enable_sni);
        assert!(!config.client_auth_cert_resolver.has_certs());
    }
}
