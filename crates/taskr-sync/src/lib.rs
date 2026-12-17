//! taskr's sync layer: the local document store and an embedded
//! [Subduction](https://github.com/inkandswitch/subduction) node (design §9).
//!
//! A [`Repo`] owns a store directory (locked while open) holding every project, task and board
//! document as a sedimentree in Subduction's file storage, plus the store's Ed25519 identity,
//! which is its peer id. Every taskr is both client and server: [`Repo::dial`] and
//! [`Repo::accept`] run Subduction's handshake over any [`transport::PeerTransport`] and add
//! the connection, after which open documents stay live with the peer in both directions.
//!
//! - **Documents** are named by [`DocUrl`]; a document's sedimentree id is its 16 id bytes
//!   zero-padded to 32. [`Repo::create`], [`Repo::load`], [`Repo::save`], [`Repo::edit`] (the
//!   safe load → change → save of [`taskr_model::Document::edit`]), [`Repo::list`].
//! - **Changes** are reported on [`Repo::subscribe`] as [`RepoEvent`]s: local saves and changes
//!   received from peers (found through Subduction's `load_and_watch` on each open document).
//! - **Sync until done**: [`Repo::sync_doc`] and [`Repo::sync_all`] run rounds until the peers'
//!   heads cover every local change; [`Repo::fetch_project`] fetches a project and every task
//!   and board it links to.
//! - **Peers by address** ([`PeerAddr`]: `iroh:…`, `veilid:…`, design §9.2):
//!   [`Repo::dial_addr`], and [`Repo::keep_peer`] to stay connected with backoff.
//! - **Iroh** (feature `iroh`): [`Repo::start_iroh`], `iroh_address`, `dial_iroh`; the
//!   endpoint key is kept in the store, so the address is stable.
//! - **Veilid** (feature `veilid`): [`Repo::start_veilid`] in the background (attaching can take
//!   minutes), `veilid_status`, `veilid_address` (a stable DHT address), `dial_veilid`.
//!   veilid-core is MPL-2.0. Tests use its mock network through the test-only feature
//!   `veilid-mock`.
//!
//! Endpoints and peer supervisors close with the repo.

mod addr;
mod convert;
mod data_dir;
#[cfg(feature = "iroh")]
mod iroh_net;
mod net;
mod repo;
mod rt;
mod sync;
pub mod transport;
#[cfg(feature = "veilid")]
mod veilid_net;

pub use addr::{AddrParseError, IrohAddr, PeerAddr, VeilidAddr};
pub use automerge;
#[cfg(feature = "iroh")]
pub use iroh_net::{IROH_KEY_FILE, IrohOptions, IrohRelay};
pub use repo::{Error, HANDSHAKE_TIMEOUT, Origin, Repo, RepoEvent, SERVICE_NAME, parse_peer_id};
pub use subduction_core::peer::id::PeerId;
#[cfg(feature = "veilid")]
pub use subduction_veilid::endpoint::EndpointConfig as VeilidEndpointConfig;
pub use sync::{ProjectFetch, SyncReport};
pub use taskr_model::DocUrl;
#[cfg(feature = "iroh")]
pub use transport::IrohConnection;
#[cfg(feature = "veilid")]
pub use transport::VeilidConnection;
pub use transport::{
    ChannelTransport, MAX_FRAME_BYTES, PeerTransport, StreamTransport, TransportError,
};
#[cfg(feature = "veilid")]
pub use veilid_net::{VEILID_DIR, VeilidOptions, VeilidStatus};
