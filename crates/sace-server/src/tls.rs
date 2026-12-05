//! Pure-Rust HTTPS (`tokio-rustls` + `ring`, zero `openssl-sys`), optional mTLS, and graceful shutdown.

use axum::Router;
use hyper::Request;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as ConnBuilder;
use rustls::RootCertStore;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tower_service::Service;

/// PEM paths and transport policy for serving HTTPS (and optional mutual TLS).
///
/// Certificates should use Ed25519 or ECDSA P-384 keys (avoid RSA-2048).
#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub cert_pem: PathBuf,
    pub key_pem: PathBuf,
    /// Optional CA bundle enabling mutual TLS client certificate verification.
    pub client_ca_pem: Option<PathBuf>,
    /// When `true`, accept ONLY NIST FIPS 203 hybrid post-quantum key exchange
    /// (`X25519MLKEM768`) and reject classical-only peers (`--require-pq`).
    pub require_pq: bool,
}

/// Typed, fail-closed errors for TLS material loading and listener setup.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("cannot read {what} PEM `{}`: {source}", path.display())]
    Read {
        what: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("corrupt {what} PEM `{}`: {source}", path.display())]
    Parse {
        what: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("no certificates found in {what} PEM `{}`", path.display())]
    NoCertificates { what: &'static str, path: PathBuf },
    #[error("no private key found in `{}`", path.display())]
    NoPrivateKey { path: PathBuf },
    #[error("invalid client CA certificate in `{}`: {source}", path.display())]
    ClientCa {
        path: PathBuf,
        #[source]
        source: rustls::Error,
    },
    #[error("cannot build mTLS client verifier: {0}")]
    Verifier(#[from] rustls::server::VerifierBuilderError),
    #[error("invalid TLS server configuration (cert/key mismatch?): {0}")]
    Config(#[from] rustls::Error),
    #[error("listener I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Verified mTLS client certificate chain, inserted into every request's extensions on an mTLS
/// connection so auth middleware can bind the caller identity to the certificate.
#[derive(Debug, Clone)]
pub struct PeerCertificates(pub Arc<[CertificateDer<'static>]>);

/// Upper bound on a client's TLS handshake; slow-loris handshakes are dropped.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Upper bound on draining in-flight connections after shutdown is signalled.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// Back-off after a non-fatal `accept()` error (e.g. `EMFILE`) so the loop never spins.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// Shared `aws-lc-rs` crypto provider preferring NIST FIPS 203 hybrid post-quantum key exchange
/// (`X25519MLKEM768`) first, with classical TLS 1.3 fallback (`X25519`, `SECP256R1`, `SECP384R1`)
/// unless `require_pq` is `true`, in which case ONLY `X25519MLKEM768` is permitted.
#[must_use]
pub fn crypto_provider(require_pq: bool) -> CryptoProvider {
    use rustls::crypto::aws_lc_rs::kx_group;
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = if require_pq {
        vec![kx_group::X25519MLKEM768]
    } else {
        vec![
            kx_group::X25519MLKEM768,
            kx_group::X25519,
            kx_group::SECP256R1,
            kx_group::SECP384R1,
        ]
    };
    provider
}

/// Default `aws-lc-rs` crypto provider preferring `X25519MLKEM768` with classical fallback.
#[must_use]
pub fn default_crypto_provider() -> CryptoProvider {
    crypto_provider(false)
}

/// Install `aws-lc-rs` (PQ-preferring) as the process-wide rustls crypto provider
/// (no-op if one is already installed).
pub fn install_crypto_provider() {
    // `Err` only means another provider won the race; either way a provider is installed.
    let _already_installed = default_crypto_provider().install_default();
}

fn read_pem(what: &'static str, path: &Path) -> Result<Vec<u8>, TlsError> {
    std::fs::read(path).map_err(|source| TlsError::Read {
        what,
        path: path.to_path_buf(),
        source,
    })
}

fn load_certs(what: &'static str, path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let bytes = read_pem(what, path)?;
    let certs = rustls_pemfile::certs(&mut bytes.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| TlsError::Parse {
            what,
            path: path.to_path_buf(),
            source,
        })?;
    if certs.is_empty() {
        return Err(TlsError::NoCertificates {
            what,
            path: path.to_path_buf(),
        });
    }
    Ok(certs)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, TlsError> {
    let bytes = read_pem("private key", path)?;
    rustls_pemfile::private_key(&mut bytes.as_slice())
        .map_err(|source| TlsError::Parse {
            what: "private key",
            path: path.to_path_buf(),
            source,
        })?
        .ok_or_else(|| TlsError::NoPrivateKey {
            path: path.to_path_buf(),
        })
}

/// Load the server cert chain + private key (and, for mTLS, the client CA bundle) into a TLS 1.3-only
/// rustls `ServerConfig` advertising ALPN `h2` and `http/1.1` with hybrid PQ (`X25519MLKEM768`)
/// preferred (or required when `cfg.require_pq` is set). Fails closed on any missing or corrupt
/// material; with `client_ca_pem` set, clients without a certificate chaining to it are refused.
pub fn load_server_config(cfg: &TlsConfig) -> Result<Arc<rustls::ServerConfig>, TlsError> {
    install_crypto_provider();
    let provider: Arc<CryptoProvider> = Arc::new(crypto_provider(cfg.require_pq));
    let certs = load_certs("certificate", &cfg.cert_pem)?;
    let key = load_private_key(&cfg.key_pem)?;

    let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?;
    let builder = match &cfg.client_ca_pem {
        Some(ca_path) => {
            let mut roots = RootCertStore::empty();
            for ca in load_certs("client CA", ca_path)? {
                roots.add(ca).map_err(|source| TlsError::ClientCa {
                    path: ca_path.clone(),
                    source,
                })?;
            }
            let verifier =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider).build()?;
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };
    let mut config = builder.with_single_cert(certs, key)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Serve `app` over HTTPS (HTTP/1.1 + HTTP/2 via ALPN) until `shutdown` resolves, then stop
/// accepting, gracefully drain in-flight connections (bounded by [`DRAIN_TIMEOUT`]) and return.
pub async fn serve_https(
    listener: TcpListener,
    tls: Arc<rustls::ServerConfig>,
    app: Router,
    shutdown: impl Future<Output = ()>,
) -> Result<(), TlsError> {
    serve_loop(listener, Some(TlsAcceptor::from(tls)), app, shutdown).await;
    Ok(())
}

/// Serve `app` over plain HTTP (local dev or behind a TLS-terminating reverse proxy) with the
/// same graceful-drain semantics as [`serve_https`].
pub async fn serve_http(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
) -> Result<(), TlsError> {
    serve_loop(listener, None, app, shutdown).await;
    Ok(())
}

async fn serve_loop(
    listener: TcpListener,
    acceptor: Option<TlsAcceptor>,
    app: Router,
    shutdown: impl Future<Output = ()>,
) {
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut conns: JoinSet<()> = JoinSet::new();
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, remote)) => {
                    // Nagle only adds latency to small JSON-RPC responses; failure is harmless.
                    let _nodelay = stream.set_nodelay(true);
                    let app = app.clone();
                    let stop = stop_rx.clone();
                    match acceptor.clone() {
                        Some(acceptor) => {
                            conns.spawn(async move {
                                let Ok(Ok(tls)) =
                                    tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await
                                else {
                                    return;
                                };
                                let peer = tls
                                    .get_ref()
                                    .1
                                    .peer_certificates()
                                    .map(|chain| PeerCertificates(chain.iter().map(|c| c.clone().into_owned()).collect()));
                                serve_connection(tls, app, peer, remote, stop).await;
                            });
                        }
                        None => {
                            conns.spawn(serve_connection(stream, app, None, remote, stop));
                        }
                    }
                }
                // Per-connection (ECONNABORTED) or resource (EMFILE) errors must not kill the
                // listener; back off briefly and keep serving.
                Err(_) => tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await,
            },
            Some(_finished) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
    drop(listener);
    stop_tx.send_replace(true);
    let drain = async { while conns.join_next().await.is_some() {} };
    if tokio::time::timeout(DRAIN_TIMEOUT, drain).await.is_err() {
        conns.abort_all();
        while conns.join_next().await.is_some() {}
    }
}

async fn serve_connection<I>(
    io: I,
    app: Router,
    peer: Option<PeerCertificates>,
    remote: std::net::SocketAddr,
    mut stop: watch::Receiver<bool>,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |mut req: Request<Incoming>| {
        if let Some(peer) = &peer {
            req.extensions_mut().insert(peer.clone());
        }
        // The TCP peer, for `axum::extract::ConnectInfo<SocketAddr>` (client-host display).
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(remote));
        let mut app = app.clone();
        async move { app.call(req).await }
    });
    let builder = ConnBuilder::new(TokioExecutor::new());
    let conn = builder.serve_connection_with_upgrades(TokioIo::new(io), service);
    let mut conn = std::pin::pin!(conn);
    // Connection-level errors (client resets, malformed requests) only end that connection.
    tokio::select! {
        _done = conn.as_mut() => {}
        // Map to `()` so the non-`Send` watch guard is dropped before awaiting the drain.
        () = async { drop(stop.wait_for(|stopping| *stopping).await) } => {
            conn.as_mut().graceful_shutdown();
            let _drained = conn.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{TlsConfig, TlsError, load_server_config, serve_http, serve_https};
    use axum::Router;
    use axum::routing::get;
    use rcgen::{BasicConstraints, CertificateParams, CertifiedKey, IsCa, KeyPair};
    use rustls::RootCertStore;
    use rustls::pki_types::ServerName;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;
    use tokio_rustls::TlsConnector;

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sace-tls-test-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &std::path::Path, name: &str, contents: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn app() -> Router {
        Router::new()
            .route("/healthz", get(|| async { r#"{"ok":true}"# }))
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    "slow-done"
                }),
            )
    }

    struct Pki {
        ca_cert_pem: String,
        server_cert_pem: String,
        server_key_pem: String,
        client: CertifiedKey<KeyPair>,
    }

    fn pki_with_alg(alg: &'static rcgen::SignatureAlgorithm) -> Pki {
        let ca_key = KeyPair::generate_for(alg).unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

        let server_key = KeyPair::generate_for(alg).unwrap();
        let server_cert = CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .signed_by(&server_key, &issuer)
            .unwrap();

        let client_key = KeyPair::generate_for(alg).unwrap();
        let client_cert = CertificateParams::new(vec!["agent-01".to_string()])
            .unwrap()
            .signed_by(&client_key, &issuer)
            .unwrap();

        Pki {
            ca_cert_pem: ca_cert.pem(),
            server_cert_pem: server_cert.pem(),
            server_key_pem: server_key.serialize_pem(),
            client: CertifiedKey {
                cert: client_cert,
                signing_key: client_key,
            },
        }
    }

    fn pki() -> Pki {
        pki_with_alg(&rcgen::PKCS_ED25519)
    }

    fn tls_config(pki: &Pki, mtls: bool) -> TlsConfig {
        tls_config_with_pq(pki, mtls, false)
    }

    fn tls_config_with_pq(pki: &Pki, mtls: bool, require_pq: bool) -> TlsConfig {
        let dir = temp_dir();
        TlsConfig {
            cert_pem: write(&dir, "server.pem", &pki.server_cert_pem),
            key_pem: write(&dir, "server.key", &pki.server_key_pem),
            client_ca_pem: mtls.then(|| write(&dir, "ca.pem", &pki.ca_cert_pem)),
            require_pq,
        }
    }

    fn connector_with_provider(
        pki: &Pki,
        client_cert: bool,
        provider: rustls::crypto::CryptoProvider,
    ) -> TlsConnector {
        let mut roots = RootCertStore::empty();
        for cert in rustls_pemfile::certs(&mut pki.ca_cert_pem.as_bytes()) {
            roots.add(cert.unwrap()).unwrap();
        }
        let builder = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots);
        let config = if client_cert {
            let key =
                rustls_pemfile::private_key(&mut pki.client.signing_key.serialize_pem().as_bytes())
                    .unwrap()
                    .unwrap();
            builder
                .with_client_auth_cert(vec![pki.client.cert.der().clone()], key)
                .unwrap()
        } else {
            builder.with_no_client_auth()
        };
        TlsConnector::from(Arc::new(config))
    }

    fn connector(pki: &Pki, client_cert: bool) -> TlsConnector {
        connector_with_provider(pki, client_cert, super::default_crypto_provider())
    }

    type Server = (
        std::net::SocketAddr,
        oneshot::Sender<()>,
        JoinHandle<Result<(), TlsError>>,
    );

    async fn boot_https(cfg: &TlsConfig) -> Server {
        let tls = load_server_config(cfg).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(serve_https(listener, tls, app(), async {
            let _ = rx.await;
        }));
        (addr, tx, handle)
    }

    async fn get_over<S: AsyncRead + AsyncWrite + Unpin>(
        mut stream: S,
        path: &str,
    ) -> std::io::Result<String> {
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await?;
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    async fn https_get(
        addr: std::net::SocketAddr,
        connector: &TlsConnector,
        path: &str,
    ) -> std::io::Result<String> {
        let tcp = TcpStream::connect(addr).await?;
        let name = ServerName::try_from("localhost").unwrap();
        let tls = connector.connect(name, tcp).await?;
        get_over(tls, path).await
    }

    async fn stop(tx: oneshot::Sender<()>, handle: JoinHandle<Result<(), TlsError>>) {
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server did not shut down gracefully")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn https_handshake_healthz_and_graceful_shutdown() {
        let pki = pki();
        let (addr, tx, handle) = boot_https(&tls_config(&pki, false)).await;
        let resp = https_get(addr, &connector(&pki, false), "/healthz")
            .await
            .unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        assert!(resp.contains(r#"{"ok":true}"#), "{resp}");
        stop(tx, handle).await;
        assert!(
            https_get(addr, &connector(&pki, false), "/healthz")
                .await
                .is_err(),
            "listener must be closed after shutdown"
        );
    }

    #[tokio::test]
    async fn shutdown_drains_in_flight_request() {
        let pki = pki();
        let (addr, tx, handle) = boot_https(&tls_config(&pki, false)).await;
        let connector = connector(&pki, false);
        let in_flight = tokio::spawn(async move { https_get(addr, &connector, "/slow").await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop(tx, handle).await;
        let resp = in_flight.await.unwrap().unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        assert!(resp.contains("slow-done"), "{resp}");
    }

    #[tokio::test]
    async fn shutdown_closes_idle_connection_promptly() {
        let pki = pki();
        let (addr, tx, handle) = boot_https(&tls_config(&pki, false)).await;
        // Handshaken keep-alive connection that never sends a request.
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let mut idle = connector(&pki, false).connect(name, tcp).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        // `stop` allows 5 s, far below DRAIN_TIMEOUT: an idle connection must not hold shutdown.
        stop(tx, handle).await;
        let mut buf = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(2), idle.read_to_end(&mut buf)).await;
        assert!(
            read.is_ok(),
            "idle connection must be closed by graceful shutdown"
        );
    }

    #[tokio::test]
    async fn mtls_requires_client_certificate_from_ca() {
        let pki = pki();
        let (addr, tx, handle) = boot_https(&tls_config(&pki, true)).await;

        let ok = https_get(addr, &connector(&pki, true), "/healthz")
            .await
            .unwrap();
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");

        let refused = https_get(addr, &connector(&pki, false), "/healthz").await;
        assert!(
            refused.as_ref().map_or(true, |r| !r.contains("200 OK")),
            "anonymous client must be refused under mTLS: {refused:?}"
        );
        stop(tx, handle).await;
    }

    #[tokio::test]
    async fn plain_http_dev_mode_serves_and_shuts_down() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(serve_http(listener, app(), async {
            let _ = rx.await;
        }));
        let resp = get_over(TcpStream::connect(addr).await.unwrap(), "/healthz")
            .await
            .unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        stop(tx, handle).await;
    }

    #[test]
    fn load_fails_closed_on_missing_or_corrupt_material() {
        let pki = pki();
        let good = tls_config(&pki, true);
        let dir = temp_dir();
        let garbage = write(&dir, "garbage.pem", "this is not PEM");
        let corrupt = write(
            &dir,
            "corrupt.pem",
            "-----BEGIN CERTIFICATE-----\n!!!not base64!!!\n-----END CERTIFICATE-----\n",
        );

        let missing = TlsConfig {
            cert_pem: dir.join("nope.pem"),
            ..good.clone()
        };
        assert!(matches!(
            load_server_config(&missing),
            Err(TlsError::Read { .. })
        ));

        let no_cert = TlsConfig {
            cert_pem: garbage.clone(),
            ..good.clone()
        };
        assert!(matches!(
            load_server_config(&no_cert),
            Err(TlsError::NoCertificates { .. })
        ));

        let bad_cert = TlsConfig {
            cert_pem: corrupt,
            ..good.clone()
        };
        assert!(matches!(
            load_server_config(&bad_cert),
            Err(TlsError::Parse { .. })
        ));

        let no_key = TlsConfig {
            key_pem: garbage.clone(),
            ..good.clone()
        };
        assert!(matches!(
            load_server_config(&no_key),
            Err(TlsError::NoPrivateKey { .. })
        ));

        let bad_ca = TlsConfig {
            client_ca_pem: Some(garbage),
            ..good.clone()
        };
        assert!(matches!(
            load_server_config(&bad_ca),
            Err(TlsError::NoCertificates { .. })
        ));

        let other_key = KeyPair::generate_for(&rcgen::PKCS_ED25519)
            .unwrap()
            .serialize_pem();
        let mismatched = TlsConfig {
            key_pem: write(&dir, "other.key", &other_key),
            ..good.clone()
        };
        assert!(load_server_config(&mismatched).is_err());

        assert!(load_server_config(&good).is_ok());
    }

    #[tokio::test]
    async fn tls13_negotiates_x25519mlkem768_hybrid_pq() {
        let pki = pki();
        let (addr, tx, handle) = boot_https(&tls_config(&pki, false)).await;
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let stream = connector(&pki, false).connect(name, tcp).await.unwrap();
        let conn = stream.get_ref().1;
        assert_eq!(
            conn.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3),
            "only TLS 1.3 may be negotiated"
        );
        assert_eq!(
            conn.negotiated_key_exchange_group()
                .map(rustls::crypto::SupportedKxGroup::name),
            Some(rustls::NamedGroup::X25519MLKEM768),
            "default loopback handshake must negotiate hybrid PQ X25519MLKEM768"
        );
        drop(stream);
        stop(tx, handle).await;
    }

    #[tokio::test]
    async fn require_pq_rejects_classical_only_client_and_allows_pq_client() {
        let pki = pki();
        let mut classical_provider = rustls::crypto::aws_lc_rs::default_provider();
        classical_provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
        let classical = connector_with_provider(&pki, false, classical_provider);
        let pq = connector_with_provider(&pki, false, super::crypto_provider(true));

        // With `--require-pq`: classical-only client is rejected, PQ client succeeds.
        let (addr, tx, handle) = boot_https(&tls_config_with_pq(&pki, false, true)).await;
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let rejected = classical.connect(name.clone(), tcp).await;
        assert!(
            rejected.is_err(),
            "classical-only X25519 client must be rejected when require_pq=true"
        );
        let tcp = TcpStream::connect(addr).await.unwrap();
        let accepted = pq.connect(name.clone(), tcp).await.unwrap();
        assert_eq!(
            accepted.get_ref().1.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
        assert_eq!(
            accepted
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .map(rustls::crypto::SupportedKxGroup::name),
            Some(rustls::NamedGroup::X25519MLKEM768)
        );
        drop(accepted);
        stop(tx, handle).await;

        // Without `--require-pq`: classical-only X25519 client falls back gracefully on TLS 1.3.
        let (addr, tx, handle) = boot_https(&tls_config_with_pq(&pki, false, false)).await;
        let tcp = TcpStream::connect(addr).await.unwrap();
        let fallback = classical.connect(name, tcp).await.unwrap();
        assert_eq!(
            fallback.get_ref().1.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
        assert_eq!(
            fallback
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .map(rustls::crypto::SupportedKxGroup::name),
            Some(rustls::NamedGroup::X25519)
        );
        drop(fallback);
        stop(tx, handle).await;
    }

    #[tokio::test]
    async fn ecdsa_p384_certificate_works_with_tls13_and_pq() {
        let pki = pki_with_alg(&rcgen::PKCS_ECDSA_P384_SHA384);
        let (addr, tx, handle) = boot_https(&tls_config(&pki, false)).await;
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let stream = connector(&pki, false).connect(name, tcp).await.unwrap();
        let conn = stream.get_ref().1;
        assert_eq!(
            conn.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
        assert_eq!(
            conn.negotiated_key_exchange_group()
                .map(rustls::crypto::SupportedKxGroup::name),
            Some(rustls::NamedGroup::X25519MLKEM768)
        );
        drop(stream);
        stop(tx, handle).await;
    }

    #[test]
    fn cargo_toml_has_zero_tls12_feature_and_uses_aws_lc_rs() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let server_toml = std::fs::read_to_string(manifest_dir.join("Cargo.toml")).unwrap();
        let workspace_toml = std::fs::read_to_string(
            manifest_dir
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("Cargo.toml"),
        )
        .unwrap();
        assert!(
            !server_toml.contains("\"tls12\""),
            "crates/sace-server/Cargo.toml must not enable tls12"
        );
        assert!(
            !workspace_toml.contains("\"tls12\""),
            "workspace Cargo.toml must not enable tls12"
        );
        assert!(
            !server_toml.contains("\"ring\""),
            "crates/sace-server/Cargo.toml must use aws-lc-rs instead of ring"
        );
        assert!(
            server_toml.contains("\"aws-lc-rs\""),
            "crates/sace-server/Cargo.toml must enable aws-lc-rs"
        );
        assert!(
            server_toml.contains("\"prefer-post-quantum\""),
            "crates/sace-server/Cargo.toml must enable prefer-post-quantum"
        );
    }
}
