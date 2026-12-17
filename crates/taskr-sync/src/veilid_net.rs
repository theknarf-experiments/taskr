//! The Veilid transport (feature `veilid`): a Veilid node whose state lives in
//! `<store>/veilid`, started in the background (attaching can take minutes on a cold start),
//! with a stable DHT address, an accept loop, and dialling by [`VeilidAddr`].
//!
//! Veilid private routes are anonymous: the Subduction handshake that `subduction_veilid` runs
//! over each session is the only authentication of the peer (design §9.3).

use std::{
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use future_form::Sendable;
use futures::future::BoxFuture;
use subduction_core::{
    handshake::{self, MAX_PLAUSIBLE_DRIFT, audience::Audience},
    peer::id::PeerId,
    timestamp::TimestampSeconds,
};
use subduction_veilid::{
    VeilidAddress,
    address::AddressKeyStore,
    data_dir::prepare_data_dir,
    endpoint::{EndpointConfig, VeilidEndpoint, node_config},
    error::{EndpointError, RunError},
    handshake::VeilidHandshake,
    session::Session,
    transport::VeilidTransport,
};
use tokio::{
    sync::{oneshot, watch},
    task::JoinHandle,
};

use crate::{
    Error, Repo, SERVICE_NAME,
    addr::VeilidAddr,
    net::adopt,
    repo::{Shared, lock, transport_err},
    transport::{PeerTransport, VeilidConnection},
};

/// The Veilid `program_name` of every taskr node.
const PROGRAM_NAME: &str = "taskr";

/// The store subdirectory holding Veilid's state.
pub const VEILID_DIR: &str = "veilid";

/// The file (in [`VEILID_DIR`]) holding the keys of our DHT address record.
const ADDRESS_KEY_FILE: &str = "address.key";

/// How long stopping the node may take.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// Options for [`Repo::start_veilid`].
#[derive(Debug, Clone, Default)]
pub struct VeilidOptions {
    /// The Veilid namespace: `program_name` ("taskr") plus this must be unique among Veilid
    /// nodes running in one process, and names the node's tables. Default: derived from the
    /// store's peer id (stores are locked, so that is unique and stable).
    pub namespace: Option<String>,
    /// The endpoint's limits and timeouts. Its address key store is set to a file in the store
    /// directory (`veilid/address.key`), so the DHT address survives restarts.
    pub endpoint: EndpointConfig,
    /// Accept veilid-core's in-process mock network (feature `veilid-mock`, tests only). Off,
    /// an endpoint on the mock fails to start: such a build can never reach real peers.
    pub allow_mock_network: bool,
}

/// Where the Veilid endpoint is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VeilidStatus {
    /// Not started (or stopped).
    Stopped,
    /// Starting: attaching to the network and allocating a private route.
    Attaching,
    /// Running and accepting. `address` is our stable DHT address once its record is set up
    /// (shortly after start); see [`Repo::wait_veilid_address`].
    Ready { address: Option<VeilidAddr> },
    /// Starting failed.
    Failed(String),
}

/// The endpoint's lifecycle, as a [`watch`] value so supervisors can wait on it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Stopped,
    Attaching,
    Ready,
    Failed(String),
}

pub(crate) struct VeilidSlot {
    phase: Mutex<Phase>,
    state: watch::Sender<State>,
}

impl Default for VeilidSlot {
    fn default() -> Self {
        Self {
            phase: Mutex::new(Phase::Stopped),
            state: watch::Sender::new(State::Stopped),
        }
    }
}

enum Phase {
    Stopped,
    Starting {
        cancel: oneshot::Sender<()>,
        task: JoinHandle<()>,
    },
    Ready {
        endpoint: VeilidEndpoint,
        accept: JoinHandle<()>,
    },
}

impl Repo {
    /// Starts the Veilid node in the background, or does nothing if it is starting or running.
    /// Watch [`Repo::veilid_status`], or wait with [`Repo::wait_veilid`]; [`Repo::stop_veilid`]
    /// cancels a start. Incoming sessions are accepted once it is ready.
    pub fn start_veilid(&self, options: VeilidOptions) -> Result<(), Error> {
        let shared = &self.shared;
        let mut phase = lock(&shared.veilid.phase);
        if !matches!(*phase, Phase::Stopped) {
            return Ok(());
        }
        let dir = self.dir().join(VEILID_DIR);
        // Veilid refuses stores not owned by our effective user *and* group (on macOS a new
        // directory inherits its parent's group).
        prepare_data_dir(&dir).map_err(|e| {
            transport_err(
                "veilid",
                format!(
                    "preparing {} (it must be ours, user and group): {e}",
                    dir.display()
                ),
            )
        })?;
        let namespace = options
            .namespace
            .clone()
            .unwrap_or_else(|| format!("store-{}", &self.peer_id().to_string()[..16]));
        let config = node_config(PROGRAM_NAME, &namespace, &dir);
        let mut endpoint_config = options.endpoint.clone();
        endpoint_config.address_key_store = AddressKeyStore::File(dir.join(ADDRESS_KEY_FILE));

        let (cancel, cancelled) = oneshot::channel::<()>();
        let weak = Arc::downgrade(shared);
        let allow_mock = options.allow_mock_network;
        let task = self.runtime().spawn(async move {
            let cancelled = async {
                // A dropped sender cancels too.
                let _ = cancelled.await;
            };
            let started =
                VeilidEndpoint::start_until(config, endpoint_config, None, cancelled).await;
            finish_start(weak, started, allow_mock).await;
        });
        *phase = Phase::Starting { cancel, task };
        shared.veilid.state.send_replace(State::Attaching);
        tracing::info!(%namespace, dir = %dir.display(), "starting veilid (attaching can take minutes)");
        Ok(())
    }

    /// Where the Veilid endpoint is.
    pub fn veilid_status(&self) -> VeilidStatus {
        let state = self.shared.veilid.state.borrow().clone();
        match state {
            State::Stopped => VeilidStatus::Stopped,
            State::Attaching => VeilidStatus::Attaching,
            State::Failed(why) => VeilidStatus::Failed(why),
            State::Ready => VeilidStatus::Ready {
                address: self.veilid_address(),
            },
        }
    }

    /// Waits up to `timeout` for a start to finish: [`VeilidStatus::Ready`], or the error it
    /// failed with ([`Error::NotStarted`] if not started, or stopped meanwhile).
    pub fn wait_veilid(&self, timeout: Duration) -> Result<VeilidStatus, Error> {
        let mut rx = self.shared.veilid.state.subscribe();
        let settled = self.block_on(async move {
            let waited = tokio::time::timeout(timeout, rx.wait_for(|s| *s != State::Attaching));
            waited.await.map(|s| s.map(|s| s.clone()))
        });
        match settled {
            Err(_) => Err(Error::Timeout(timeout)),
            Ok(Err(_)) | Ok(Ok(State::Stopped)) => Err(Error::NotStarted("veilid")),
            Ok(Ok(State::Failed(why))) => Err(transport_err("veilid", why)),
            Ok(Ok(_)) => Ok(self.veilid_status()),
        }
    }

    /// Our stable DHT address (`veilid:VLD0:…`), once the endpoint is ready and its address
    /// record is set up. Stays the same across route changes and restarts while the store's
    /// `veilid/` directory is kept.
    pub fn veilid_address(&self) -> Option<VeilidAddr> {
        let address = self.shared.veilid_endpoint()?.address()?;
        Some(VeilidAddr(address.to_string()))
    }

    /// Waits up to `timeout` until our current route is published at our DHT address (so a
    /// peer dialling it now finds us), and returns the address.
    pub fn wait_veilid_address(&self, timeout: Duration) -> Result<VeilidAddr, Error> {
        let endpoint = self
            .shared
            .veilid_endpoint()
            .ok_or(Error::NotStarted("veilid"))?;
        let published = self.block_on(async move {
            tokio::time::timeout(timeout, endpoint.wait_address_published()).await
        });
        match published {
            Ok(Some(address)) => Ok(VeilidAddr(address.to_string())),
            Ok(None) => Err(Error::NotStarted("veilid")),
            Err(_) => Err(Error::Timeout(timeout)),
        }
    }

    /// Dials `addr` over Veilid and adds the connection; see [`Repo::dial_addr`]. A DHT address
    /// is resolved afresh on every dial, so it finds a peer whose route changed.
    pub fn dial_veilid(
        &self,
        addr: &VeilidAddr,
        expected: Option<PeerId>,
    ) -> Result<PeerId, Error> {
        let shared = self.shared.clone();
        let addr = addr.clone();
        self.block_on(async move { Ok(shared.dial_veilid(&addr, expected).await?.0) })
    }

    /// Stops the Veilid node (cancelling a start): closes its sessions, telling peers.
    pub fn stop_veilid(&self) {
        let shared = self.shared.clone();
        self.block_on(async move { shared.stop_veilid().await });
    }
}

/// Settles a start: the endpoint is ready (and accepting), or the start failed or was cancelled.
async fn finish_start(
    shared: Weak<Shared>,
    started: Result<VeilidEndpoint, EndpointError>,
    allow_mock: bool,
) {
    let endpoint =
        match started {
            Ok(endpoint) if endpoint.is_mock_network() && !allow_mock => {
                endpoint.shutdown().await;
                Err("this build links veilid-core's mock network (feature `veilid-mock`, for tests \
                 only, e.g. pulled in by `--all-features`); rebuild without it to use Veilid"
                .to_owned())
            }
            Ok(endpoint) => Ok(endpoint),
            Err(EndpointError::Cancelled) => return,
            Err(e) => Err(e.to_string()),
        };
    let Some(strong) = shared.upgrade() else {
        if let Ok(endpoint) = endpoint {
            endpoint.shutdown().await;
        }
        return;
    };
    // Settled under the lock; an endpoint nobody wants any more is shut down after it.
    let unwanted = settle(&strong.veilid, shared, endpoint);
    if let Some(endpoint) = unwanted {
        endpoint.shutdown().await;
    }
}

/// Records how a start ended, unless it was stopped meanwhile; returns the endpoint then.
fn settle(
    slot: &VeilidSlot,
    shared: Weak<Shared>,
    endpoint: Result<VeilidEndpoint, String>,
) -> Option<VeilidEndpoint> {
    let mut phase = lock(&slot.phase);
    if !matches!(*phase, Phase::Starting { .. }) {
        return endpoint.ok();
    }
    match endpoint {
        Ok(endpoint) => {
            tracing::info!(route = %endpoint.route_address(), "veilid endpoint ready");
            let accept = tokio::spawn(accept_loop(shared, endpoint.clone()));
            *phase = Phase::Ready { endpoint, accept };
            slot.state.send_replace(State::Ready);
        }
        Err(why) => {
            tracing::warn!(error = %why, "veilid failed to start");
            *phase = Phase::Stopped;
            slot.state.send_replace(State::Failed(why));
        }
    }
    None
}

impl Shared {
    fn veilid_endpoint(&self) -> Option<VeilidEndpoint> {
        match &*lock(&self.veilid.phase) {
            Phase::Ready { endpoint, .. } => Some(endpoint.clone()),
            _ => None,
        }
    }

    /// Resolves once the endpoint is ready (`true`), or with `false` once the repo is gone.
    /// Holds no reference to the repo while waiting.
    pub(crate) fn veilid_ready(&self) -> impl Future<Output = bool> + Send + 'static + use<> {
        let mut rx = self.veilid.state.subscribe();
        async move { rx.wait_for(|s| *s == State::Ready).await.is_ok() }
    }

    pub(crate) async fn dial_veilid(
        self: &Arc<Self>,
        addr: &VeilidAddr,
        expected: Option<PeerId>,
    ) -> Result<(PeerId, PeerTransport), Error> {
        let endpoint = self.veilid_endpoint().ok_or(Error::NotStarted("veilid"))?;
        let address: VeilidAddress = addr.0.parse().map_err(|e| transport_err("veilid", e))?;
        let audience = match expected {
            Some(peer) => Audience::known(peer),
            None => Audience::discover(SERVICE_NAME.as_bytes()),
        };
        // Each step is bounded by the transport; this is the backstop.
        let config = endpoint.config();
        let limit = config.resolve_timeout + config.open_timeout + config.handshake_timeout;
        let connect =
            subduction_veilid::client::connect_address(&endpoint, &address, &self.signer, audience);
        let connected = tokio::time::timeout(limit, connect)
            .await
            .map_err(|_| Error::Timeout(limit))?
            .map_err(|e| transport_err("veilid", e))?;
        adopt(
            self,
            connected.authenticated,
            connected.listener_task,
            connected.sender_task,
            expected,
            |t| PeerTransport::Veilid(VeilidConnection::new(t)),
        )
        .await
    }

    pub(crate) async fn stop_veilid(&self) {
        let phase = std::mem::replace(&mut *lock(&self.veilid.phase), Phase::Stopped);
        match phase {
            Phase::Stopped => {}
            Phase::Starting { cancel, task } => {
                // `start_until` shuts the half-started node down cleanly.
                let _ = cancel.send(());
                if tokio::time::timeout(STOP_TIMEOUT, task).await.is_err() {
                    tracing::warn!("veilid did not stop starting in time");
                }
            }
            Phase::Ready { endpoint, accept } => {
                accept.abort();
                if tokio::time::timeout(STOP_TIMEOUT, endpoint.shutdown())
                    .await
                    .is_err()
                {
                    tracing::warn!("veilid did not shut down in time");
                }
            }
        }
        self.veilid.state.send_replace(State::Stopped);
    }
}

/// Accepts sessions until the endpoint shuts down, each handshaken on its own task so a slow
/// peer cannot hold up the others.
async fn accept_loop(shared: Weak<Shared>, endpoint: VeilidEndpoint) {
    let limit = endpoint.config().handshake_timeout;
    while let Some(session) = endpoint.accept().await {
        let shared = shared.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(limit, accept(shared, session)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::info!(error = %e, "veilid: refused a session"),
                Err(_) => tracing::info!("veilid: an incoming session timed out"),
            }
        });
    }
    tracing::debug!("veilid accept loop stopped");
}

type Tasks = (
    BoxFuture<'static, Result<(), RunError>>,
    BoxFuture<'static, Result<(), RunError>>,
);

/// What `subduction_veilid::server::accept_one` does after `accept()`, with our discovery name.
async fn accept(shared: Weak<Shared>, session: Session) -> Result<(), Error> {
    let Some(shared) = shared.upgrade() else {
        session.close();
        return Ok(());
    };
    let me = PeerId::from(shared.signer.verifying_key());
    let (authenticated, (listener, sender)) = handshake::respond::<Sendable, _, _, _, _>(
        VeilidHandshake::new(session),
        |shaken, peer| -> (VeilidTransport, Tasks) {
            let session = shaken.into_session();
            session.mark_established();
            let (conn, outbound) = VeilidTransport::new(peer, session.clone());
            let listener = Box::pin(subduction_veilid::tasks::listener_task(
                conn.clone(),
                session.clone(),
            ));
            let sender = Box::pin(subduction_veilid::tasks::sender_task(session, outbound));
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
        PeerTransport::Veilid(VeilidConnection::new(t))
    })
    .await?;
    Ok(())
}
