//! TLS setup and the accept loop of the team listener: rustls (aws-lc-rs, TLS 1.2 and 1.3,
//! ALPN `http/1.1`, no client certificates) and hyper HTTP/1.1 with every limit explicit.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::{Service, service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use super::auth::peer_key;
use crate::{DRAIN, HttpError};

/// A TLS handshake that takes longer is dropped (stalled and slowloris clients).
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Time to send a whole request head, and the idle time allowed between requests.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// Open connections at once; further ones wait in the kernel backlog.
pub(crate) const MAX_CONNECTIONS: usize = 256;
/// Open connections per peer (an IPv4 address or an IPv6 /64); more are closed at once. A
/// reverse proxy on the same host is one peer: 32 is twice the in-flight request cap.
pub(crate) const MAX_PER_PEER: usize = 32;
/// Bounds the request head (hyper answers 431 past it).
const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 100;

fn team(msg: impl Into<String>) -> HttpError {
    HttpError::Team(msg.into())
}

/// The rustls server config for `cert` (PEM chain) and `key` (PEM private key). On Unix the
/// key file must not be readable or writable by group or others. Errors never quote the
/// files' contents.
pub fn load_tls(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>, HttpError> {
    key_file_private(key)?;
    let certs = CertificateDer::pem_file_iter(cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|_| team(format!("{} is not a PEM certificate chain", cert.display())))?;
    if certs.is_empty() {
        return Err(team(format!("{} holds no certificate", cert.display())));
    }
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|_| team(format!("{} is not a PEM private key", key.display())))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|b| b.with_no_client_auth().with_single_cert(certs, key))
        .map_err(|e| team(format!("TLS setup failed: {e}")))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

#[cfg(unix)]
fn key_file_private(key: &Path) -> Result<(), HttpError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(key)
        .map_err(|e| team(format!("cannot read {}: {}", key.display(), e.kind())))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(team(format!(
            "{} is open to group or others; run chmod 600 on it",
            key.display()
        )));
    }
    Ok(())
}

/// Windows keeps access in ACLs, which this check does not read.
#[cfg(not(unix))]
fn key_file_private(_key: &Path) -> Result<(), HttpError> {
    Ok(())
}

/// TLS when a certificate is configured; plaintext only on a loopback bind without one.
pub(crate) fn acceptor(
    cert: Option<&Path>,
    key: Option<&Path>,
    bind: IpAddr,
) -> Result<Option<TlsAcceptor>, HttpError> {
    match (cert, key) {
        (Some(cert), Some(key)) => Ok(Some(TlsAcceptor::from(load_tls(cert, key)?))),
        (None, None) if bind.is_loopback() => Ok(None),
        (None, None) => Err(team(
            "a team.bind off loopback needs team.tls_cert and team.tls_key",
        )),
        _ => Err(team("team.tls_cert and team.tls_key must be set together")),
    }
}

/// Accepts until `shutdown`, then lets open connections finish for at most [`DRAIN`].
pub(crate) async fn serve(
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    app: Router,
    shutdown: CancellationToken,
) -> Result<(), HttpError> {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let peers = PeerSlots::default();
    let mut conns = JoinSet::new();
    loop {
        while conns.try_join_next().is_some() {}
        let Some(Ok(slot)) = shutdown
            .run_until_cancelled(Arc::clone(&slots).acquire_owned())
            .await
        else {
            break;
        };
        let Some(accepted) = shutdown.run_until_cancelled(listener.accept()).await else {
            break;
        };
        let (tcp, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(_) => {
                // Out of descriptors and the like: do not spin.
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(peer_slot) = peers.take(peer.ip()) else {
            drop(tcp);
            continue;
        };
        let (tls, app, stop) = (tls.clone(), app.clone(), shutdown.clone());
        conns.spawn(async move {
            let _slots = (slot, peer_slot);
            match tls {
                Some(tls) => {
                    let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, tls.accept(tcp));
                    if let Some(Ok(Ok(stream))) = stop.run_until_cancelled(handshake).await {
                        serve_conn(stream, peer, app, stop).await;
                    }
                }
                None => serve_conn(tcp, peer, app, stop).await,
            }
        });
    }
    // Free the port at once; open connections drain on their own sockets.
    drop(listener);
    let _ = tokio::time::timeout(DRAIN, async { while conns.join_next().await.is_some() {} }).await;
    // Dropping the set aborts connections still open after the drain.
    Ok(())
}

/// Open connections per peer key; an entry lives while its peer has a connection.
#[derive(Clone, Default)]
struct PeerSlots(Arc<Mutex<HashMap<IpAddr, usize>>>);

/// One open connection of a peer; dropping it frees the slot.
struct PeerSlot {
    slots: PeerSlots,
    key: IpAddr,
}

impl PeerSlots {
    fn take(&self, ip: IpAddr) -> Option<PeerSlot> {
        let key = peer_key(ip);
        let mut open = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let n = open.entry(key).or_insert(0);
        if *n >= MAX_PER_PEER {
            return None;
        }
        *n += 1;
        Some(PeerSlot {
            slots: self.clone(),
            key,
        })
    }
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        let mut open = self.slots.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = open.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.key);
            }
        }
    }
}

/// One HTTP/1.1 connection, with the peer address in every request's extensions.
async fn serve_conn<I>(io: I, peer: SocketAddr, app: Router, stop: CancellationToken)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let app = TowerToHyperService::new(app);
    let svc = service_fn(move |mut req: hyper::Request<Incoming>| {
        req.extensions_mut().insert(ConnectInfo(peer));
        app.call(req)
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .max_header_size(MAX_HEAD_BYTES)
        .max_headers(MAX_HEADERS);
    let conn = builder.serve_connection(TokioIo::new(io), svc);
    tokio::pin!(conn);
    if stop.run_until_cancelled(conn.as_mut()).await.is_none() {
        conn.as_mut().graceful_shutdown();
        let _ = conn.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_peer_slots() {
        let slots = PeerSlots::default();
        let a: IpAddr = "2001:db8::1".parse().unwrap();
        let same_64: IpAddr = "2001:db8::ffff".parse().unwrap();
        let held: Vec<_> = (0..MAX_PER_PEER).map(|_| slots.take(a).unwrap()).collect();
        assert!(slots.take(same_64).is_none(), "one /64 is one peer");
        assert!(slots.take("10.0.0.1".parse().unwrap()).is_some());
        drop(held);
        assert!(
            slots.0.lock().unwrap().is_empty(),
            "entries go with their connections"
        );
        assert!(slots.take(same_64).is_some());
    }
}
