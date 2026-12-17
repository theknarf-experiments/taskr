//! The Iroh transport (feature `iroh`): an endpoint whose secret key lives in the store
//! directory (so its endpoint id is stable across restarts), an accept loop, and dialling by
//! [`IrohAddr`].
//!
//! The endpoint's key is its own (`iroh.key`), not the store's identity: Iroh's TLS proves the
//! endpoint, and the Subduction handshake that `subduction_iroh` runs over the connection proves
//! the peer, so an `iroh:` address and the expected peer id are two different keys.

use std::{
    net::SocketAddr,
    sync::{Arc, Weak},
    time::Duration,
};

use future_form::Sendable;
use futures::future::BoxFuture;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr,
    endpoint::{Incoming, presets},
};
use subduction_core::{
    handshake::{self, MAX_PLAUSIBLE_DRIFT, audience::Audience},
    peer::id::PeerId,
    timestamp::TimestampSeconds,
};
use subduction_iroh::{ALPN, error::RunError, handshake::IrohHandshake, transport::IrohTransport};
use tokio::task::JoinHandle;

use crate::{
    Error, HANDSHAKE_TIMEOUT, Repo, SERVICE_NAME,
    addr::IrohAddr,
    data_dir::load_or_create_seed,
    net::adopt,
    repo::{Shared, lock, transport_err},
    transport::{IrohConnection, PeerTransport},
};

/// The file in the store directory holding the endpoint's secret key.
pub const IROH_KEY_FILE: &str = "iroh.key";

/// The longest a dial (finding the peer, QUIC, handshake) may take.
const DIAL_TIMEOUT: Duration = Duration::from_secs(60);

/// How long closing the endpoint may take.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// How an Iroh endpoint finds and reaches peers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IrohRelay {
    /// n0's public relays, and n0's address lookup (DNS/pkarr) to find peers by endpoint id
    /// alone and to publish ours: works across NATs.
    #[default]
    Default,
    /// Direct connections only: no relays and no address lookup, so peers are dialled by an
    /// address with their direct addresses (`iroh:<id>@<ip:port>`). For LANs and tests.
    Disabled,
}

/// Options for [`Repo::start_iroh`].
#[derive(Debug, Clone, Default)]
pub struct IrohOptions {
    pub relay: IrohRelay,
    /// The UDP socket to bind (IPv4 or IPv6). Default: every interface, IPv4 and IPv6, on a
    /// port the OS picks; a fixed one keeps direct addresses stable across restarts.
    pub bind: Option<SocketAddr>,
}

pub(crate) struct IrohRuntime {
    endpoint: Endpoint,
    accept: JoinHandle<()>,
}

impl Repo {
    /// Starts the Iroh endpoint, or returns at once if it is running, and accepts connections
    /// on it from then on. Returns our address (the endpoint id, as [`Repo::iroh_address`]).
    pub fn start_iroh(&self, options: IrohOptions) -> Result<IrohAddr, Error> {
        if let Some(addr) = self.iroh_address() {
            return Ok(addr);
        }
        let key = load_or_create_seed(&self.dir().join(IROH_KEY_FILE))?;
        let shared = self.shared.clone();
        self.block_on(async move {
            let mut builder = match options.relay {
                IrohRelay::Default => Endpoint::builder(presets::N0),
                IrohRelay::Disabled => {
                    Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
                }
            }
            .secret_key(SecretKey::from_bytes(&key))
            .alpns(vec![ALPN.to_vec()]);
            if let Some(bind) = options.bind {
                builder = builder
                    .clear_ip_transports()
                    .bind_addr(bind)
                    .map_err(|e| transport_err("iroh", e))?;
            }
            let endpoint = builder.bind().await.map_err(|e| transport_err("iroh", e))?;
            let installed = {
                let mut slot = lock(&shared.iroh);
                let free = slot.is_none();
                if free {
                    let accept =
                        tokio::spawn(accept_loop(Arc::downgrade(&shared), endpoint.clone()));
                    tracing::info!(endpoint = %endpoint.id(), "iroh endpoint started");
                    *slot = Some(IrohRuntime {
                        endpoint: endpoint.clone(),
                        accept,
                    });
                }
                free
            };
            if !installed {
                // Started concurrently; keep that one.
                endpoint.close().await;
            }
            Ok::<(), Error>(())
        })?;
        self.iroh_address().ok_or(Error::NotStarted("iroh"))
    }

    /// Our Iroh address, `iroh:<endpoint-id>`, whether or not the endpoint runs: derived from
    /// the endpoint key in the store (made now if the store has none yet), so it is the address
    /// [`Repo::start_iroh`] will listen on.
    pub fn iroh_id(&self) -> Result<IrohAddr, Error> {
        let key = load_or_create_seed(&self.dir().join(IROH_KEY_FILE))?;
        Ok(IrohAddr {
            endpoint_id: *SecretKey::from_bytes(&key).public().as_bytes(),
            direct: Vec::new(),
            relays: Vec::new(),
        })
    }

    /// Our Iroh address, `iroh:<endpoint-id>` (stable across restarts), while the endpoint
    /// runs. Peers find us by it through address lookup, so only with [`IrohRelay::Default`].
    pub fn iroh_address(&self) -> Option<IrohAddr> {
        let id = *lock(&self.shared.iroh).as_ref()?.endpoint.id().as_bytes();
        Some(IrohAddr {
            endpoint_id: id,
            direct: Vec::new(),
            relays: Vec::new(),
        })
    }

    /// Our Iroh address with our current direct addresses and home relay, for dialling without
    /// address lookup (direct-only mode, LANs). Direct addresses change with the network (and
    /// the port with restarts, unless bound to a fixed one).
    pub fn iroh_full_address(&self) -> Option<IrohAddr> {
        let endpoint = lock(&self.shared.iroh).as_ref()?.endpoint.clone();
        let current = endpoint.addr();
        let mut direct: Vec<SocketAddr> = current.ip_addrs().copied().collect();
        if direct.is_empty() {
            direct = endpoint
                .bound_sockets()
                .into_iter()
                .filter(|a| !a.ip().is_unspecified())
                .collect();
        }
        direct.sort();
        Some(IrohAddr {
            endpoint_id: *endpoint.id().as_bytes(),
            direct,
            relays: current.relay_urls().map(ToString::to_string).collect(),
        })
    }

    /// Waits up to `timeout` until the endpoint is reachable through a relay (only meaningful
    /// with [`IrohRelay::Default`]); returns whether it is.
    pub fn iroh_online(&self, timeout: Duration) -> Result<bool, Error> {
        let endpoint = lock(&self.shared.iroh)
            .as_ref()
            .map(|r| r.endpoint.clone())
            .ok_or(Error::NotStarted("iroh"))?;
        let online =
            self.block_on(async move { tokio::time::timeout(timeout, endpoint.online()).await });
        Ok(online.is_ok())
    }

    /// Dials `addr` over Iroh and adds the connection; see [`Repo::dial_addr`].
    pub fn dial_iroh(&self, addr: &IrohAddr, expected: Option<PeerId>) -> Result<PeerId, Error> {
        let shared = self.shared.clone();
        let addr = addr.clone();
        self.block_on(async move { Ok(shared.dial_iroh(&addr, expected).await?.0) })
    }

    /// Stops the Iroh endpoint: closes its connections and stops accepting.
    pub fn stop_iroh(&self) {
        let shared = self.shared.clone();
        self.block_on(async move { shared.stop_iroh().await });
    }
}

impl Shared {
    pub(crate) async fn dial_iroh(
        self: &Arc<Self>,
        addr: &IrohAddr,
        expected: Option<PeerId>,
    ) -> Result<(PeerId, PeerTransport), Error> {
        let endpoint = lock(&self.iroh)
            .as_ref()
            .map(|r| r.endpoint.clone())
            .ok_or(Error::NotStarted("iroh"))?;
        let target = endpoint_addr(addr)?;
        let audience = match expected {
            Some(peer) => Audience::known(peer),
            None => Audience::discover(SERVICE_NAME.as_bytes()),
        };
        let connect = subduction_iroh::client::connect(&endpoint, target, &self.signer, audience);
        let connected = tokio::time::timeout(DIAL_TIMEOUT, connect)
            .await
            .map_err(|_| Error::Timeout(DIAL_TIMEOUT))?
            .map_err(|e| transport_err("iroh", e))?;
        adopt(
            self,
            connected.authenticated,
            connected.listener_task,
            connected.sender_task,
            expected,
            |t| PeerTransport::Iroh(IrohConnection::new(t)),
        )
        .await
    }

    pub(crate) async fn stop_iroh(&self) {
        let Some(runtime) = lock(&self.iroh).take() else {
            return;
        };
        runtime.accept.abort();
        if tokio::time::timeout(CLOSE_TIMEOUT, runtime.endpoint.close())
            .await
            .is_err()
        {
            tracing::debug!("iroh endpoint did not close in time");
        }
    }
}

fn endpoint_addr(addr: &IrohAddr) -> Result<EndpointAddr, Error> {
    let id = EndpointId::from_bytes(&addr.endpoint_id).map_err(|e| transport_err("iroh", e))?;
    let mut parts: Vec<TransportAddr> =
        addr.direct.iter().copied().map(TransportAddr::Ip).collect();
    for relay in &addr.relays {
        let url: RelayUrl = relay.parse().map_err(|e| transport_err("iroh", e))?;
        parts.push(TransportAddr::Relay(url));
    }
    Ok(EndpointAddr::from_parts(id, parts))
}

/// Accepts connections until the endpoint closes, each handshaken on its own task so a slow
/// peer cannot hold up the others.
async fn accept_loop(shared: Weak<Shared>, endpoint: Endpoint) {
    while let Some(incoming) = endpoint.accept().await {
        let shared = shared.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, accept(shared, incoming)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::info!(error = %e, "iroh: refused a connection"),
                Err(_) => tracing::info!("iroh: an incoming connection timed out"),
            }
        });
    }
    tracing::debug!("iroh accept loop stopped");
}

type Tasks = (
    BoxFuture<'static, Result<(), RunError>>,
    BoxFuture<'static, Result<(), RunError>>,
);

/// What `subduction_iroh::server::accept_one` does after `accept()`, with our discovery name.
async fn accept(shared: Weak<Shared>, incoming: Incoming) -> Result<(), Error> {
    let quic = incoming.await.map_err(|e| transport_err("iroh", e))?;
    let (send, recv) = quic
        .accept_bi()
        .await
        .map_err(|e| transport_err("iroh", e))?;
    let Some(shared) = shared.upgrade() else {
        return Ok(());
    };
    let me = PeerId::from(shared.signer.verifying_key());
    let (authenticated, (listener, sender)) = handshake::respond::<Sendable, _, _, _, _>(
        IrohHandshake::new(send, recv),
        move |shaken, peer| -> (IrohTransport, Tasks) {
            let (send, recv) = shaken.into_parts();
            let (conn, outbound) = IrohTransport::new(peer, quic);
            let listener = Box::pin(subduction_iroh::tasks::listener_task(conn.clone(), recv));
            let sender = Box::pin(subduction_iroh::tasks::sender_task(send, outbound));
            (conn, (listener, sender))
        },
        &shared.signer,
        shared.node.nonce_cache(),
        me,
        Some(Audience::discover(SERVICE_NAME.as_bytes())),
        TimestampSeconds::now(),
        MAX_PLAUSIBLE_DRIFT,
    )
    .await
    .map_err(|e| Error::Handshake(e.to_string()))?;
    adopt(&shared, authenticated, listener, sender, None, |t| {
        PeerTransport::Iroh(IrohConnection::new(t))
    })
    .await?;
    Ok(())
}
