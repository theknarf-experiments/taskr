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

mod convert;
mod data_dir;
mod repo;
mod rt;
mod sync;
pub mod transport;

pub use automerge;
pub use repo::{Error, HANDSHAKE_TIMEOUT, Origin, Repo, RepoEvent, SERVICE_NAME, parse_peer_id};
pub use subduction_core::peer::id::PeerId;
pub use sync::{ProjectFetch, SyncReport};
pub use taskr_model::DocUrl;
pub use transport::{
    ChannelTransport, MAX_FRAME_BYTES, PeerTransport, StreamTransport, TransportError,
};
