//! Dialling by [`PeerAddr`], keeping configured peers connected, and adopting connections that
//! a transport crate (`subduction_iroh`, `subduction_veilid`) has already authenticated.

use std::{
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use subduction_core::peer::id::PeerId;
use tokio::task::JoinHandle;

use crate::{
    Error, Repo,
    addr::PeerAddr,
    repo::{Shared, lock},
    transport::PeerTransport,
};

/// First redial delay of a kept peer.
const REDIAL_MIN: Duration = Duration::from_secs(1);
/// Upper bound of the (doubling) redial delay.
const REDIAL_MAX: Duration = Duration::from_secs(60);
/// A connection that lived at least this long resets the redial delay.
const STABLE_CONNECTION: Duration = Duration::from_secs(60);

impl Repo {
    /// Dials `addr` (Iroh or Veilid; the transport must be started) and adds the connection.
    /// With `expected`, a peer with any other key is refused. Returns the peer's key.
    ///
    /// `ssh://`, `unix:` and `ws(s)://` addresses are dialled by their own code and fail here
    /// with [`Error::Unsupported`], as do addresses of transports not compiled in.
    pub fn dial_addr(&self, addr: &PeerAddr, expected: Option<PeerId>) -> Result<PeerId, Error> {
        let shared = self.shared.clone();
        let addr = addr.clone();
        self.block_on(async move { Ok(shared.dial_addr(&addr, expected).await?.0) })
    }

    /// Keeps `addr` connected until [`Repo::forget_peer`] or the repo closes: dials it now (once
    /// its transport is up) and again with backoff (1 s doubling to 60 s) whenever the connection
    /// closes or a dial fails. Replaces an earlier supervisor of the same address. Connections
    /// show up as [`crate::RepoEvent::PeerConnected`] and `PeerDisconnected`.
    ///
    /// A Veilid address is dialled once [`Repo::start_veilid`] has the endpoint ready (it waits
    /// for that); an Iroh one needs [`Repo::start_iroh`], and fails and retries until then.
    pub fn keep_peer(&self, addr: PeerAddr, expected: Option<PeerId>) {
        let weak = Arc::downgrade(&self.shared);
        let task = self
            .runtime()
            .spawn(supervise(weak, addr.clone(), expected));
        if let Some(old) = lock(&self.shared.kept).insert(addr, task) {
            old.abort();
        }
    }

    /// Stops keeping `addr` connected (an open connection stays until it closes).
    pub fn forget_peer(&self, addr: &PeerAddr) {
        if let Some(task) = lock(&self.shared.kept).remove(addr) {
            task.abort();
        }
    }

    /// The addresses [`Repo::keep_peer`] keeps connected.
    pub fn kept_peers(&self) -> Vec<PeerAddr> {
        let mut addrs: Vec<_> = lock(&self.shared.kept).keys().cloned().collect();
        addrs.sort();
        addrs
    }
}

impl Shared {
    /// Dials `addr` and adds the connection; returns the peer and the connection.
    pub(crate) async fn dial_addr(
        self: &Arc<Self>,
        addr: &PeerAddr,
        expected: Option<PeerId>,
    ) -> Result<(PeerId, PeerTransport), Error> {
        #[cfg(not(any(feature = "iroh", feature = "veilid")))]
        let _ = expected;
        match addr {
            #[cfg(feature = "iroh")]
            PeerAddr::Iroh(a) => self.dial_iroh(a, expected).await,
            #[cfg(feature = "veilid")]
            PeerAddr::Veilid(a) => self.dial_veilid(a, expected).await,
            #[cfg(not(feature = "iroh"))]
            PeerAddr::Iroh(_) => Err(Error::Unsupported(
                "this build has no Iroh transport (feature `iroh`)".to_owned(),
            )),
            #[cfg(not(feature = "veilid"))]
            PeerAddr::Veilid(_) => Err(Error::Unsupported(
                "this build has no Veilid transport (feature `veilid`)".to_owned(),
            )),
            PeerAddr::Ssh(_) | PeerAddr::Unix(_) | PeerAddr::Tcp(_) | PeerAddr::Ws(_) => {
                Err(Error::Unsupported(format!(
                    "{addr} is dialled by its own transport code, not by address"
                )))
            }
        }
    }

    /// Aborts every supervisor (on close).
    pub(crate) fn forget_all_peers(&self) {
        for (_, task) in lock(&self.kept).drain() {
            task.abort();
        }
    }
}

/// Keeps one address connected (see [`Repo::keep_peer`]).
async fn supervise(shared: Weak<Shared>, addr: PeerAddr, expected: Option<PeerId>) {
    let mut backoff = Backoff::default();
    loop {
        #[cfg(feature = "veilid")]
        if matches!(addr, PeerAddr::Veilid(_)) {
            // Without holding the repo: it may close meanwhile.
            let Some(ready) = shared.upgrade().map(|s| s.veilid_ready()) else {
                break;
            };
            if !ready.await {
                break;
            }
        }
        let Some(strong) = shared.upgrade() else {
            break;
        };
        let dialled = strong.dial_addr(&addr, expected).await;
        drop(strong);
        match dialled {
            Ok((peer, transport)) => {
                tracing::info!(%addr, %peer, "connected to kept peer");
                let since = Instant::now();
                let why = transport.closed().await;
                let lived = since.elapsed();
                tracing::info!(%addr, %peer, ?lived, %why, "connection to kept peer closed");
                backoff.connection_closed(lived);
            }
            Err(e) => tracing::warn!(%addr, error = %e, "dialling kept peer failed"),
        }
        let delay = backoff.next_delay();
        tracing::debug!(%addr, ?delay, "redialling kept peer");
        tokio::time::sleep(delay).await;
    }
    tracing::debug!(%addr, "peer supervisor stopped");
}

/// Redial delays: [`REDIAL_MIN`], doubling after every wait up to [`REDIAL_MAX`]; a connection
/// that lived [`STABLE_CONNECTION`] resets it (after subduction_cli's Veilid supervisor).
#[derive(Debug, Clone, Copy)]
struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { next: REDIAL_MIN }
    }
}

impl Backoff {
    fn connection_closed(&mut self, lived: Duration) {
        if lived >= STABLE_CONNECTION {
            self.next = REDIAL_MIN;
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(REDIAL_MAX);
        delay
    }
}

/// Supervisors of kept peers, by address.
pub(crate) type Kept = std::collections::HashMap<PeerAddr, JoinHandle<()>>;

#[cfg(any(feature = "iroh", feature = "veilid"))]
pub(crate) use adopt::adopt;

#[cfg(any(feature = "iroh", feature = "veilid"))]
mod adopt {
    use future_form::Sendable;
    use futures::future::BoxFuture;
    use subduction_core::{
        authenticated::Authenticated, peer::id::PeerId, transport::message::MessageTransport,
    };

    use crate::{
        Error,
        repo::{Conn, Shared},
        transport::PeerTransport,
    };

    /// Takes a connection a transport crate authenticated: wraps it as `wrap` says, spawns its
    /// reader and writer (whose end closes it, with why), checks the peer is `expected`, and
    /// adds it to the node.
    pub(crate) async fn adopt<T, E1, E2>(
        shared: &std::sync::Arc<Shared>,
        authenticated: Authenticated<T, Sendable>,
        listener: BoxFuture<'static, Result<(), E1>>,
        sender: BoxFuture<'static, Result<(), E2>>,
        expected: Option<PeerId>,
        wrap: impl FnOnce(T) -> PeerTransport,
    ) -> Result<(PeerId, PeerTransport), Error>
    where
        T: Clone,
        E1: std::fmt::Display + Send + 'static,
        E2: std::fmt::Display + Send + 'static,
    {
        let transport = wrap(authenticated.inner().clone());
        let conn: Authenticated<Conn, Sendable> =
            authenticated.map(|_| MessageTransport::new(transport.clone()));

        let reading = transport.clone();
        tokio::spawn(async move {
            let why = match listener.await {
                Ok(()) => "the connection ended".to_owned(),
                Err(e) => format!("receiving failed: {e}"),
            };
            reading.close_because(&why);
        });
        let writing = transport.clone();
        tokio::spawn(async move {
            if let Err(e) = sender.await {
                writing.close_because(&format!("sending failed: {e}"));
            }
        });

        let peer = conn.peer_id();
        if let Some(expected) = expected
            && peer != expected
        {
            transport.close_because("unexpected peer");
            return Err(Error::PeerMismatch {
                expected,
                actual: peer,
            });
        }
        shared.add_connection(conn, transport.clone()).await?;
        Ok((peer, transport))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_a_cap_and_resets_after_a_stable_connection() {
        let mut b = Backoff::default();
        let delays: Vec<u64> = (0..8).map(|_| b.next_delay().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60]);
        b.connection_closed(Duration::from_secs(5));
        assert_eq!(b.next_delay().as_secs(), 60);
        b.connection_closed(STABLE_CONNECTION);
        assert_eq!(b.next_delay().as_secs(), 1);
    }
}
