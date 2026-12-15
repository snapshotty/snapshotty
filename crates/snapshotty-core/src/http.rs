//! HTTP client construction shared by every crate.
//!
//! `ureq` is built without its default TLS backend and with the `native-tls` feature. That feature
//! does nothing by itself: an agent only speaks HTTPS once a connector is installed with
//! `AgentBuilder::tls_connector`, otherwise every `https://` request fails with "no TLS backend is
//! configured". All agents must therefore be created through [`agent_builder`].

use std::sync::{Arc, OnceLock};

fn connector() -> Option<Arc<native_tls::TlsConnector>> {
    static CONNECTOR: OnceLock<Option<Arc<native_tls::TlsConnector>>> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| native_tls::TlsConnector::new().ok().map(Arc::new))
        .clone()
}

/// A `ureq` agent builder that can make HTTPS requests with the system's TLS library (OpenSSL).
/// If that library cannot be initialised, HTTPS requests fail with a clear error instead.
pub fn agent_builder() -> ureq::AgentBuilder {
    let builder = ureq::AgentBuilder::new();
    match connector() {
        Some(tls) => builder.tls_connector(tls),
        None => builder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Duration;

    /// A local server that accepts a connection and closes it: the client gets as far as the TLS
    /// handshake (which cannot succeed) without needing a network.
    fn https_error_kind(agent: ureq::Agent) -> ureq::ErrorKind {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let _ = listener.accept();
        });
        let err = agent
            .get(&format!("https://127.0.0.1:{port}/"))
            .call()
            .expect_err("the handshake with a server that is not TLS must fail");
        let _ = server.join();
        match err {
            ureq::Error::Transport(t) => t.kind(),
            other => panic!("expected a transport error, got {other:?}"),
        }
    }

    #[test]
    fn https_requests_reach_the_tls_handshake() {
        let agent = agent_builder().timeout(Duration::from_secs(5)).build();
        assert_ne!(
            https_error_kind(agent),
            ureq::ErrorKind::UnknownScheme,
            "no TLS backend is configured: https:// requests cannot work"
        );
    }

    #[test]
    fn a_plain_ureq_agent_has_no_tls_backend_which_is_why_the_helper_exists() {
        // Documents the pitfall this module avoids. If ureq ever enables TLS by default this
        // assertion can simply be dropped.
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();
        assert_eq!(https_error_kind(agent), ureq::ErrorKind::UnknownScheme);
    }
}
