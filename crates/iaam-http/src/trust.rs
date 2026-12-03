//! The trust anchor is defined here and only here (§14).
//!
//! Trust policy is declared in **one destination table**, not scattered
//! across source crates. “Global” means one place of control, not one merged
//! set of anchors: an embedded root applies exactly to the endpoint it serves.
//!
//! T-Invest has its own anchor because the Ministry of Digital Development
//! root is absent from public stores, and pinning was the only way to connect.
//! MOEX (ZeroSSL) and CBR (HARICA) use public CA certificates; there is
//! nothing to embed, and pinning a public DV CA would break when the issuer
//! changes without buying us anything.
//!
//! Authentication is disabled for no destination. Only the source of the
//! anchor changes.

use reqwest::{Certificate, Client};

use crate::destination::Destination;
use crate::response::HttpError;

/// Ministry of Digital Development root certificate.
///
/// `include_str!`, rather than reading a file at startup: a file beside the
/// program is easier to replace than binary contents, and the trust anchor
/// is exactly what an attacker would replace first.
pub const RUSSIAN_TRUSTED_ROOT_CA_PEM: &str = include_str!("../certs/russian-trusted-root-ca.pem");

/// Count certificates in an arbitrary PEM bundle.
fn certificate_count_in_pem(pem: &str) -> usize {
    pem.matches("BEGIN CERTIFICATE").count()
}

/// Number of certificates in a PEM bundle.
#[must_use]
pub fn certificate_count(pem: &str) -> usize {
    certificate_count_in_pem(pem)
}

/// Source of a destination's trust anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchors {
    /// Public roots. The endpoint is signed by a public CA.
    WebRoots,
    /// Exactly one embedded root; public roots are disabled.
    Pinned(&'static str),
}

/// Client built with the selected trust policy.
#[derive(Clone)]
pub(crate) struct ConfiguredClient(pub(crate) Client);

/// Trust anchor for a destination.
///
/// The `impl` lives here rather than beside `Destination`: the endpoint base
/// is needed to build URLs and is unrelated to trust, while the anchor is
/// needed only when building a client. Different concerns belong in different
/// modules; they are in the same crate, so this additional `impl` is legal.
impl Destination {
    #[must_use]
    pub const fn anchors(self) -> Anchors {
        match self {
            // Both T-Invest gateway environments and MOEX ISS use the Ministry
            // of Digital Development root certificate.
            Self::TinkoffProd | Self::TinkoffSandbox | Self::MoexIss => {
                Anchors::Pinned(RUSSIAN_TRUSTED_ROOT_CA_PEM)
            }
            Self::FinamApi
            | Self::CbrScripts
            | Self::CbrDailyInfo
            // The contract is hosted elsewhere, and the gateway's embedded
            // root does not apply: ordinary roots are the exact trust policy
            // appropriate here.
            | Self::TinvestContract => Anchors::WebRoots,
        }
    }
}

fn client_anchors(destination: Destination) -> Anchors {
    destination.anchors()
}

/// Build a client for a destination's trust anchor.
pub(crate) fn client_for(destination: Destination) -> Result<ConfiguredClient, HttpError> {
    client_with_anchors(client_anchors(destination))
}

/// Build a client that trusts exactly `anchors`.
///
/// The destination decides the anchor; this seam exists so a test can hand the
/// same builder a chain of its own and prove what the policy does with it: a
/// chain the pinned root signed is accepted, and one signed by another root is
/// refused. Without it the policy could regress — pinning replaced by merging
/// public roots, say — while every test that only reads the destination table
/// stayed green.
fn client_with_anchors(anchors: Anchors) -> Result<ConfiguredClient, HttpError> {
    let builder = Client::builder()
        .tls_backend_rustls()
        // Redirects and dependency-level retries would turn one gateway
        // reservation into several wire requests.
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    let builder = match anchors {
        Anchors::WebRoots => builder,
        Anchors::Pinned(pem) => {
            let root = Certificate::from_pem(pem.as_bytes())
                .map_err(|error| HttpError::TrustAnchorNotParsed(error.to_string()))?;
            // `only`, not `merge`: `merge` would add our root to public roots,
            // leaving the client trusting the entire public internet for an
            // endpoint that does not need it.
            builder.tls_certs_only([root])
        }
    };
    let client = builder
        .build()
        .map_err(|error| HttpError::ClientNotBuilt(error.to_string()))?;
    Ok(ConfiguredClient(client))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificate_count_counts_each_certificate_in_a_pem_bundle() {
        assert_eq!(certificate_count_in_pem(""), 0);
        assert_eq!(
            certificate_count_in_pem(
                "-----BEGIN CERTIFICATE-----\nfirst\n-----END CERTIFICATE-----"
            ),
            1
        );
        assert_eq!(
            certificate_count_in_pem(
                "-----BEGIN CERTIFICATE-----\nfirst\n-----END CERTIFICATE-----\n\
                 -----BEGIN CERTIFICATE-----\nsecond\n-----END CERTIFICATE-----"
            ),
            2
        );
    }

    #[test]
    fn client_build_uses_the_destination_trust_policy() {
        assert_eq!(
            client_anchors(Destination::TinkoffProd),
            Anchors::Pinned(RUSSIAN_TRUSTED_ROOT_CA_PEM)
        );
        assert_eq!(
            client_anchors(Destination::MoexIss),
            Anchors::Pinned(RUSSIAN_TRUSTED_ROOT_CA_PEM)
        );
        assert_eq!(client_anchors(Destination::CbrScripts), Anchors::WebRoots);
        assert_eq!(client_anchors(Destination::CbrDailyInfo), Anchors::WebRoots);
    }

    /// A synthetic root, its leaf and another root: the trust policy is only
    /// proven by a handshake that succeeds for one chain and fails for another.
    /// The Ministry root's own key is not ours, so the acceptance half is shown
    /// with a root the same builder pins; `MOEX ISS` chooses that builder for
    /// `RUSSIAN_TRUSTED_ROOT_CA_PEM`, which
    /// [`client_build_uses_the_destination_trust_policy`] states.
    const TEST_ROOT_PEM: &str = include_str!("../tests/fixtures/tls/test-ca.pem");
    const OTHER_ROOT_PEM: &str = include_str!("../tests/fixtures/tls/other-ca.pem");
    /// The leaf and its key travel as DER: the fixtures are synthetic, and a PEM
    /// reader is a dependency this test does not need.
    const TEST_SERVER_CERT: &[u8] = include_bytes!("../tests/fixtures/tls/server.der");
    const TEST_SERVER_KEY: &[u8] = include_bytes!("../tests/fixtures/tls/server-key.der");

    /// One loopback TLS server, answering one request with 200 and `ok`.
    ///
    /// Serving the handshake from the test itself is the point: a client that
    /// pinned nothing would still reach it, so the refusal case means the chain,
    /// not the port.
    fn tls_server() -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;

        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

        let certificate = CertificateDer::from(TEST_SERVER_CERT);
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(TEST_SERVER_KEY));
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .expect("server config");
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let address = listener.local_addr().expect("listener address");
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().expect("tls connection");
            let connection =
                rustls::ServerConnection::new(Arc::new(config)).expect("server connection");
            let mut stream = rustls::StreamOwned::new(connection, socket);
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            let _ = stream.flush();
            stream.conn.send_close_notify();
        });
        (address, server)
    }

    /// The pinned client accepts a chain its own root signed and refuses one signed
    /// by another root. A wrong chain on MOEX ISS used to leave every test green
    /// while `POST /v1/market/sync` failed (iaam-6i985).
    #[tokio::test]
    async fn a_pinned_client_accepts_its_root_and_refuses_another() {
        use std::time::Duration;

        let (address, server) = tls_server();
        let client = client_with_anchors(Anchors::Pinned(TEST_ROOT_PEM)).expect("pinned client");
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            client.0.get(format!("https://{address}/quote")).send(),
        )
        .await
        .expect("the handshake completes")
        .expect("the pinned root accepts its own chain");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        server.join().expect("server joined");

        let (address, server) = tls_server();
        let client = client_with_anchors(Anchors::Pinned(OTHER_ROOT_PEM)).expect("pinned client");
        let refused = tokio::time::timeout(
            Duration::from_secs(10),
            client.0.get(format!("https://{address}/quote")).send(),
        )
        .await
        .expect("the handshake is refused without waiting");
        assert!(
            refused.is_err(),
            "a chain the pinned root did not sign must be refused"
        );
        server.join().expect("server joined");
    }

    #[tokio::test]
    async fn configured_client_returns_a_redirect_without_following_it() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let address = listener.local_addr().expect("listener address");
        let (stop_tx, stop_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut first, _) = listener.accept().expect("first request");
            let mut request = [0_u8; 1024];
            let _ = first.read(&mut request).expect("first request read");
            write!(
                first,
                "HTTP/1.1 302 Found\r\nLocation: http://{address}/followed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .expect("redirect response");
            drop(first);

            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            loop {
                match listener.accept() {
                    Ok((mut second, _)) => {
                        let _ = second.read(&mut request).expect("redirected request read");
                        second
                            .write_all(
                                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .expect("redirect target response");
                        return 2;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if stop_rx.try_recv().is_ok() {
                            return 1;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("accept redirect target: {error}"),
                }
            }
        });

        let client = client_for(Destination::MoexIss).expect("configured client");
        let response = client
            .0
            .get(format!("http://{address}/start"))
            .send()
            .await
            .expect("redirect response returned");
        let _ = stop_tx.send(());

        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        assert_eq!(server.join().expect("server joined"), 1);
    }
}
