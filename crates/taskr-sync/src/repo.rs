//! The [`Repo`]: a locked store directory, its documents, and the embedded Subduction node.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};

use automerge::AutoCommit;
use future_form::Sendable;
use futures::{StreamExt, future::BoxFuture};
use sedimentree_core::{depth::CountLeadingZeroBytes, loose_commit::id::CommitId};
use sedimentree_fs_storage::FsStorage;
use subduction_core::{
    authenticated::Authenticated,
    effects::config::Config,
    handler::sync::SyncHandler,
    handshake::{self, MAX_PLAUSIBLE_DRIFT, audience::Audience},
    peer::id::PeerId,
    policy::open::OpenPolicy,
    storage::traits::Storage,
    subduction::{Subduction, builder::SubductionBuilder},
    timeout::call::CallTimeout,
    timestamp::TimestampSeconds,
    transport::message::MessageTransport,
    watch::{StoredItem, WatchEvent},
};
use subduction_crypto::{nonce::Nonce, signer::memory::MemorySigner};
use taskr_model::{DocUrl, Document, Project};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    runtime::Runtime,
    task::JoinHandle,
};

use crate::{
    convert::{NewItems, doc_url, new_items, sedimentree_id},
    data_dir::{DirLock, load_or_create_identity},
    rt::{TokioSpawn, TokioTimeout},
    transport::{MAX_FRAME_BYTES, PeerTransport, StreamTransport},
};

pub(crate) type Conn = MessageTransport<PeerTransport>;
/// The node's effects: storage, storage policy, signer, timer and spawner (and the default
/// in-memory minimized tree store).
type Effects = Config<FsStorage, OpenPolicy, MemorySigner, TokioTimeout, TokioSpawn>;
type Handler = SyncHandler<Sendable, Effects, Conn, CountLeadingZeroBytes>;
pub(crate) type Node =
    Arc<Subduction<'static, Sendable, Effects, Conn, Handler, CountLeadingZeroBytes>>;

/// The name a dial without an expected peer key addresses its handshake to, and that every
/// taskr node answers to besides its own key.
pub const SERVICE_NAME: &str = "taskr";

/// How long a handshake may take.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a store write may take before the repo gives up waiting on it.
const STORE_TIMEOUT: Duration = Duration::from_secs(60);

/// Everything that can go wrong in the sync layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage: {0}")]
    Storage(String),
    #[error("automerge: {0}")]
    Automerge(#[from] automerge::AutomergeError),
    #[error(transparent)]
    Model(#[from] taskr_model::Error),
    /// Another [`Repo`] (in this or another process) has the directory open.
    #[error("store {} is locked by another open repo", .0.display())]
    Locked(PathBuf),
    #[error("document {0} not found")]
    NotFound(DocUrl),
    #[error("document {0} already exists")]
    Exists(DocUrl),
    /// A sync needs a connected peer, and there is none.
    #[error("not connected to any peer")]
    NotConnected,
    /// The Subduction handshake failed (or the peer rejected it).
    #[error("handshake failed: {0}")]
    Handshake(String),
    /// The peer authenticated as a different key than the one expected.
    #[error("expected peer {expected}, but the peer is {actual}")]
    PeerMismatch { expected: PeerId, actual: PeerId },
    #[error("invalid peer id {0:?} (expected 64 hex digits)")]
    InvalidPeerId(String),
    /// A sync exchange failed.
    #[error("sync: {0}")]
    Sync(String),
    #[error("did not finish within {0:?}")]
    Timeout(Duration),
    #[error(transparent)]
    InvalidAddress(#[from] crate::addr::AddrParseError),
    /// A transport (its endpoint, or connecting over it) failed.
    #[error("{transport}: {message}")]
    Transport {
        transport: &'static str,
        message: String,
    },
    /// The transport needed is not started ([`Repo::start_iroh`], [`Repo::start_veilid`]).
    #[error("the {0} transport is not started")]
    NotStarted(&'static str),
    /// Not possible in this build or with this kind of address.
    #[error("unsupported: {0}")]
    Unsupported(String),
}

/// A [`Error::Transport`] from `transport`.
#[cfg(any(feature = "iroh", feature = "veilid"))]
pub(crate) fn transport_err(transport: &'static str, e: impl std::fmt::Display) -> Error {
    Error::Transport {
        transport,
        message: e.to_string(),
    }
}

pub(crate) fn storage_err(e: impl std::fmt::Display) -> Error {
    Error::Storage(e.to_string())
}

/// Parses a peer id from its 64 hex digits (as [`PeerId`] displays).
pub fn parse_peer_id(hex_id: &str) -> Result<PeerId, Error> {
    hex::decode(hex_id.trim())
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .map(PeerId::new)
        .ok_or_else(|| Error::InvalidPeerId(hex_id.to_owned()))
}

/// Where a document change came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Origin {
    /// Saved through this repo.
    Local,
    /// Received from a peer.
    Remote,
}

/// What [`Repo::subscribe`] reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoEvent {
    /// A document's heads changed.
    DocChanged { url: DocUrl, origin: Origin },
    /// A connection to `peer` was authenticated and added.
    PeerConnected { peer: PeerId },
    /// A connection to `peer` closed.
    PeerDisconnected { peer: PeerId, reason: String },
}

/// The local store of taskr documents, and the Subduction node that syncs them.
///
/// Every document is an Automerge document stored as a sedimentree in Subduction's file store,
/// so the store is both the local database and what syncs. The repo keeps the documents it has
/// opened (created, saved, loaded or fetched) in memory and live: each is watched through
/// Subduction's `load_and_watch`, which subscribes to it on every connected peer, so a peer's
/// changes are stored, folded into the in-memory document and reported as
/// [`RepoEvent::DocChanged`] with [`Origin::Remote`].
///
/// Every method is synchronous and safe to call from any thread, except from inside a tokio
/// runtime (they block on the repo's own). The directory is locked while the repo is open.
pub struct Repo {
    pub(crate) shared: Arc<Shared>,
    dir: PathBuf,
    runtime: Option<Runtime>,
    // Released only after the runtime is shut down (see `Drop`): nothing touches the store then.
    _lock: DirLock,
}

impl std::fmt::Debug for Repo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repo")
            .field("dir", &self.dir)
            .field("peer_id", &self.peer_id())
            .finish_non_exhaustive()
    }
}

pub(crate) struct Shared {
    pub(crate) node: Node,
    pub(crate) signer: MemorySigner,
    store: FsStorage,
    pub(crate) docs: Mutex<HashMap<DocUrl, Arc<OpenDoc>>>,
    /// Projects whose task and board links are opened (and so fetched) as they appear.
    pub(crate) followed: Mutex<HashSet<DocUrl>>,
    listeners: Mutex<Vec<crossbeam_channel::Sender<RepoEvent>>>,
    /// Supervisors keeping peers connected ([`Repo::keep_peer`]).
    pub(crate) kept: Mutex<crate::net::Kept>,
    /// The Iroh endpoint, once started.
    #[cfg(feature = "iroh")]
    pub(crate) iroh: Mutex<Option<crate::iroh_net::IrohRuntime>>,
    /// The Veilid endpoint and its status.
    #[cfg(feature = "veilid")]
    pub(crate) veilid: crate::veilid_net::VeilidSlot,
}

/// A document the repo has open: its in-memory state and the task watching it.
pub(crate) struct OpenDoc {
    url: DocUrl,
    state: Mutex<DocState>,
    watch: Mutex<Option<JoinHandle<()>>>,
}

struct DocState {
    doc: AutoCommit,
    /// Heads of the history items already in storage (or applied from it), so a save only
    /// writes what is new and stored data is not applied twice.
    known: HashSet<[u8; 32]>,
}

impl Drop for OpenDoc {
    fn drop(&mut self) {
        if let Some(task) = lock(&self.watch).take() {
            task.abort();
        }
    }
}

impl OpenDoc {
    pub(crate) fn url(&self) -> DocUrl {
        self.url
    }

    pub(crate) fn with_doc<R>(&self, f: impl FnOnce(&mut AutoCommit) -> R) -> R {
        f(&mut lock(&self.state).doc)
    }

    fn is_empty(&self) -> bool {
        self.with_doc(|d| d.get_heads().is_empty())
    }

    /// Applies a stored item's blob; returns whether the document's heads changed.
    pub(crate) fn apply_blob(&self, head: CommitId, blob: &[u8]) -> bool {
        let mut state = lock(&self.state);
        if !state.known.insert(*head.as_bytes()) {
            return false;
        }
        let before = state.doc.get_heads();
        if let Err(e) = state.doc.load_incremental(blob) {
            tracing::warn!(doc = %self.url, error = %e, "ignoring undecodable blob");
            return false;
        }
        state.doc.get_heads() != before
    }
}

impl Repo {
    /// Opens (creating if needed) the store in `dir`.
    ///
    /// The directory is locked for as long as the repo lives: a second `open` of it, from this
    /// process or another, fails with [`Error::Locked`] (see [`Repo::open_wait`]).
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, Error> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let dir_lock = DirLock::acquire(dir)?;
        let signer = load_or_create_identity(&dir.join("identity.key"))?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("taskr-sync")
            .enable_all()
            .build()?;
        let store = FsStorage::new(dir.join("store")).map_err(storage_err)?;

        let node = runtime.block_on(async {
            let (node, _handler, listener, manager) = SubductionBuilder::new()
                .signer(signer.clone())
                .storage(store.clone(), Arc::new(OpenPolicy))
                .spawner(TokioSpawn)
                .timer(TokioTimeout)
                .build::<Sendable, Conn>();
            tokio::spawn(async move {
                if let Err(e) = listener.await {
                    tracing::debug!(error = %e, "subduction listener stopped");
                }
            });
            tokio::spawn(async move {
                if let Err(e) = manager.await {
                    tracing::debug!(error = %e, "subduction connection manager stopped");
                }
            });
            node
        });

        let shared = Arc::new(Shared {
            node,
            signer,
            store,
            docs: Mutex::default(),
            followed: Mutex::default(),
            listeners: Mutex::default(),
            kept: Mutex::default(),
            #[cfg(feature = "iroh")]
            iroh: Mutex::default(),
            #[cfg(feature = "veilid")]
            veilid: crate::veilid_net::VeilidSlot::default(),
        });
        Ok(Self {
            shared,
            dir: dir.to_path_buf(),
            runtime: Some(runtime),
            _lock: dir_lock,
        })
    }

    /// [`Repo::open`], retrying for up to `timeout` while another repo holds the lock.
    pub fn open_wait(dir: impl AsRef<Path>, timeout: Duration) -> Result<Self, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            match Self::open(dir.as_ref()) {
                Err(Error::Locked(_)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                other => return other,
            }
        }
    }

    /// The store directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// This store's key: its Subduction peer id.
    pub fn peer_id(&self) -> PeerId {
        PeerId::from(self.shared.signer.verifying_key())
    }

    /// The repo's tokio runtime, for making sockets and streams that a [`StreamTransport`]
    /// then reads on.
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        self.rt().handle()
    }

    pub(crate) fn rt(&self) -> &Runtime {
        self.runtime
            .as_ref()
            .expect("the runtime lives as long as the repo")
    }

    pub(crate) fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.rt().block_on(f)
    }

    /// A receiver of every [`RepoEvent`] from now on. Each call makes a new receiver; dropping
    /// it unsubscribes.
    pub fn subscribe(&self) -> crossbeam_channel::Receiver<RepoEvent> {
        let (tx, rx) = crossbeam_channel::unbounded();
        lock(&self.shared.listeners).push(tx);
        rx
    }

    // --- Documents ------------------------------------------------------------------------

    /// Stores `doc` as a new document with a new random id.
    pub fn create(&self, doc: AutoCommit) -> Result<DocUrl, Error> {
        let url = DocUrl::random();
        self.create_with(url, doc)?;
        Ok(url)
    }

    /// Stores `doc` as the new document `url`; fails with [`Error::Exists`] if the repo already
    /// has history for it.
    pub fn create_with(&self, url: DocUrl, doc: AutoCommit) -> Result<(), Error> {
        if self.contains(url)? {
            return Err(Error::Exists(url));
        }
        self.save(url, &doc)
    }

    /// Stores `value` as a new document ([`Document::new_doc`]) with a new random id.
    pub fn create_value<T: Document>(&self, value: &T) -> Result<DocUrl, Error> {
        self.create(value.new_doc()?)
    }

    /// The document `url` as stored (and as received since), or `None` if the repo has no
    /// history for it. Opens it: from now on it is kept live with connected peers.
    pub fn load(&self, url: DocUrl) -> Result<Option<AutoCommit>, Error> {
        if !self.contains(url)? {
            return Ok(None);
        }
        let open = self.block_on(self.shared.open(url))?;
        let doc = open.with_doc(|d| (!d.get_heads().is_empty()).then(|| d.clone()));
        Ok(doc)
    }

    /// The document `url` hydrated as `T`, or `None` if the repo has no history for it.
    pub fn get<T: Document>(&self, url: DocUrl) -> Result<Option<T>, Error> {
        match self.load(url)? {
            Some(doc) => Ok(Some(T::load(&doc)?)),
            None => Ok(None),
        }
    }

    /// Stores whatever of `doc`'s history the repo does not have yet under `url`, merges it into
    /// the repo's copy and pushes it to peers subscribed to the document. Creates the document
    /// if it is new. Durable when this returns.
    ///
    /// `doc` may be behind the repo's copy, or ahead of it, or both: histories merge. Only
    /// committed changes are saved; commit (or use [`Repo::edit`]) first.
    pub fn save(&self, url: DocUrl, doc: &AutoCommit) -> Result<(), Error> {
        let shared = &self.shared;
        self.block_on(async {
            let open = shared.open(url).await?;
            let items = {
                let mut state = lock(&open.state);
                let items =
                    new_items(doc, sedimentree_id(url), &state.known).map_err(Error::Sync)?;
                for blob in items.blobs() {
                    state.doc.load_incremental(blob.as_slice())?;
                }
                state.known.extend(items.heads.iter().copied());
                items
            };
            shared.store_local(&open, items).await
        })
    }

    /// Changes the document `url` safely as a `T` ([`Document::edit`]: load, change, save in one
    /// step against the repo's current copy), then stores and pushes the change.
    pub fn edit<T: Document, R>(
        &self,
        url: DocUrl,
        f: impl FnOnce(&mut T) -> Result<R, taskr_model::Error>,
    ) -> Result<R, Error> {
        if !self.contains(url)? {
            return Err(Error::NotFound(url));
        }
        let shared = &self.shared;
        self.block_on(async {
            let open = shared.open(url).await?;
            let (out, items) = {
                let mut state = lock(&open.state);
                let state = &mut *state;
                let out = T::edit(&mut state.doc, f)?;
                let items = new_items(&state.doc, sedimentree_id(url), &state.known)
                    .map_err(Error::Sync)?;
                state.known.extend(items.heads.iter().copied());
                (out, items)
            };
            shared.store_local(&open, items).await?;
            Ok(out)
        })
    }

    /// Every document stored locally, in id order.
    pub fn list(&self) -> Result<Vec<DocUrl>, Error> {
        let ids = self
            .block_on(Storage::<Sendable>::load_all_sedimentree_ids(
                &self.shared.store,
            ))
            .map_err(storage_err)?;
        let mut urls: Vec<_> = ids.iter().filter_map(doc_url).collect();
        urls.sort();
        urls.dedup();
        Ok(urls)
    }

    /// Whether the repo holds any history for `url`, stored or in memory.
    pub fn contains(&self, url: DocUrl) -> Result<bool, Error> {
        if let Some(open) = self.shared.opened(url)
            && !open.is_empty()
        {
            return Ok(true);
        }
        self.block_on(self.shared.stored(url))
    }

    /// Opens every task and board `project` lists, now and whenever the project changes, so
    /// they are fetched from peers and kept live. [`Repo::fetch_project`] does this.
    pub fn follow_project(&self, project: DocUrl) -> Result<(), Error> {
        lock(&self.shared.followed).insert(project);
        let shared = self.shared.clone();
        self.block_on(async move {
            shared.open(project).await?;
            shared.open_links(project).await;
            Ok(())
        })
    }

    // --- Peers ----------------------------------------------------------------------------

    /// Dials a peer over `stream` (the initiator's side of the handshake) and adds the
    /// connection. With `expected`, the handshake is addressed to that key and a peer with any
    /// other key is refused; without, it is addressed to [`SERVICE_NAME`] and any taskr peer
    /// is accepted. Returns the peer's key.
    pub fn dial<S>(&self, stream: S, expected: Option<PeerId>) -> Result<PeerId, Error>
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let transport = self
            .rt()
            .block_on(async { PeerTransport::from(StreamTransport::new(stream, MAX_FRAME_BYTES)) });
        self.dial_transport(transport, expected)
    }

    /// Accepts a peer dialling over `stream` (the responder's side) and adds the connection.
    pub fn accept<S>(&self, stream: S) -> Result<PeerId, Error>
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let transport = self
            .rt()
            .block_on(async { PeerTransport::from(StreamTransport::new(stream, MAX_FRAME_BYTES)) });
        self.accept_transport(transport)
    }

    /// Accepts a peer dialling over a reader and a writer: for `taskr serve --stdio`,
    /// `accept_io(tokio::io::stdin(), tokio::io::stdout())`.
    pub fn accept_io<R, W>(&self, reader: R, writer: W) -> Result<PeerId, Error>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let transport = self.rt().block_on(async {
            PeerTransport::from(StreamTransport::from_halves(
                reader,
                writer,
                MAX_FRAME_BYTES,
            ))
        });
        self.accept_transport(transport)
    }

    /// Dials a peer over a reader and a writer: for `ssh host taskr serve --stdio`, the child's
    /// stdout and stdin.
    pub fn dial_io<R, W>(
        &self,
        reader: R,
        writer: W,
        expected: Option<PeerId>,
    ) -> Result<PeerId, Error>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let transport = self.rt().block_on(async {
            PeerTransport::from(StreamTransport::from_halves(
                reader,
                writer,
                MAX_FRAME_BYTES,
            ))
        });
        self.dial_transport(transport, expected)
    }

    /// [`Repo::dial`] over a transport already made.
    pub fn dial_transport(
        &self,
        transport: PeerTransport,
        expected: Option<PeerId>,
    ) -> Result<PeerId, Error> {
        let shared = self.shared.clone();
        self.block_on(async move {
            let audience = match expected {
                Some(peer) => Audience::known(peer),
                None => Audience::discover(SERVICE_NAME.as_bytes()),
            };
            let shake = handshake::initiate::<Sendable, _, _, _, _>(
                transport.clone(),
                |t, _| (MessageTransport::new(t), ()),
                &shared.signer,
                audience,
                TimestampSeconds::now(),
                Nonce::random(),
            );
            let result = tokio::time::timeout(HANDSHAKE_TIMEOUT, shake).await;
            let (conn, ()) = match result {
                Ok(Ok(shaken)) => shaken,
                Ok(Err(e)) => {
                    transport.close();
                    return Err(Error::Handshake(e.to_string()));
                }
                Err(_) => {
                    transport.close();
                    return Err(Error::Timeout(HANDSHAKE_TIMEOUT));
                }
            };
            if let Some(expected) = expected
                && conn.peer_id() != expected
            {
                transport.close();
                return Err(Error::PeerMismatch {
                    expected,
                    actual: conn.peer_id(),
                });
            }
            shared.add_connection(conn, transport).await
        })
    }

    /// [`Repo::accept`] over a transport already made.
    pub fn accept_transport(&self, transport: PeerTransport) -> Result<PeerId, Error> {
        let shared = self.shared.clone();
        self.block_on(async move {
            let me = PeerId::from(shared.signer.verifying_key());
            let shake = handshake::respond::<Sendable, _, _, _, _>(
                transport.clone(),
                |t, _| (MessageTransport::new(t), ()),
                &shared.signer,
                shared.node.nonce_cache(),
                me,
                Some(Audience::discover(SERVICE_NAME.as_bytes())),
                TimestampSeconds::now(),
                MAX_PLAUSIBLE_DRIFT,
            );
            let result = tokio::time::timeout(HANDSHAKE_TIMEOUT, shake).await;
            let (conn, ()) = match result {
                Ok(Ok(shaken)) => shaken,
                Ok(Err(e)) => {
                    transport.close();
                    return Err(Error::Handshake(e.to_string()));
                }
                Err(_) => {
                    transport.close();
                    return Err(Error::Timeout(HANDSHAKE_TIMEOUT));
                }
            };
            shared.add_connection(conn, transport).await
        })
    }

    /// The peers connected now.
    pub fn peers(&self) -> Vec<PeerId> {
        let mut peers: Vec<_> = self
            .block_on(self.shared.node.connected_peer_ids())
            .into_iter()
            .collect();
        peers.sort();
        peers
    }

    /// Closes every connection to `peer`.
    pub fn disconnect(&self, peer: PeerId) {
        let _ = self.block_on(self.shared.node.disconnect_from_peer(&peer));
    }
}

impl Repo {
    /// Closes the repo: what dropping it does (stops redialling, closes every connection and
    /// endpoint, shuts the node down and unlocks the store), spelled out.
    pub fn close(self) {
        drop(self);
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        // Stop redialling and watching (aborts the watch tasks), then close connections,
        // endpoints and the node.
        self.shared.forget_all_peers();
        let docs = std::mem::take(&mut *lock(&self.shared.docs));
        drop(docs);
        lock(&self.shared.listeners).clear();
        if let Some(runtime) = self.runtime.take() {
            let shared = self.shared.clone();
            runtime.block_on(async move {
                let node = shared.node.clone();
                let _ = tokio::time::timeout(Duration::from_secs(2), node.disconnect_all()).await;
                #[cfg(feature = "iroh")]
                shared.stop_iroh().await;
                #[cfg(feature = "veilid")]
                shared.stop_veilid().await;
            });
            self.shared.node.shutdown();
            runtime.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

impl Shared {
    pub(crate) fn emit(&self, event: RepoEvent) {
        lock(&self.listeners).retain(|tx| tx.send(event.clone()).is_ok());
    }

    pub(crate) fn opened(&self, url: DocUrl) -> Option<Arc<OpenDoc>> {
        lock(&self.docs).get(&url).cloned()
    }

    /// Whether the store holds any history for `url`.
    pub(crate) async fn stored(&self, url: DocUrl) -> Result<bool, Error> {
        let sid = sedimentree_id(url);
        let commits = Storage::<Sendable>::list_commit_ids(&self.store, sid)
            .await
            .map_err(storage_err)?;
        if !commits.is_empty() {
            return Ok(true);
        }
        let fragments = Storage::<Sendable>::list_fragment_ids(&self.store, sid)
            .await
            .map_err(storage_err)?;
        Ok(!fragments.is_empty())
    }

    /// The open document `url`, opening it from storage (empty if the store has nothing of it)
    /// and starting its watch if needed.
    ///
    /// Boxed: a watch opens the documents a followed project links to, so the future is
    /// recursive through `watch`.
    pub(crate) fn open(
        self: &Arc<Self>,
        url: DocUrl,
    ) -> BoxFuture<'static, Result<Arc<OpenDoc>, Error>> {
        let this = self.clone();
        Box::pin(async move { this.open_inner(url).await })
    }

    async fn open_inner(self: &Arc<Self>, url: DocUrl) -> Result<Arc<OpenDoc>, Error> {
        if let Some(open) = self.opened(url) {
            return Ok(open);
        }
        let (doc, known) = self.read_stored(url).await?;
        let open = Arc::new(OpenDoc {
            url,
            state: Mutex::new(DocState { doc, known }),
            watch: Mutex::new(None),
        });
        let (open, inserted) = {
            let mut docs = lock(&self.docs);
            match docs.get(&url) {
                // Someone opened it while we were reading; theirs wins.
                Some(theirs) => (theirs.clone(), false),
                None => {
                    docs.insert(url, open.clone());
                    (open, true)
                }
            }
        };
        if inserted {
            let task = tokio::spawn(watch(
                Arc::downgrade(self),
                Arc::downgrade(&open),
                self.node.clone(),
                url,
            ));
            *lock(&open.watch) = Some(task);
        }
        Ok(open)
    }

    /// The document as stored: its history and the heads of its items.
    async fn read_stored(&self, url: DocUrl) -> Result<(AutoCommit, HashSet<[u8; 32]>), Error> {
        let sid = sedimentree_id(url);
        let fragments = Storage::<Sendable>::load_fragments(&self.store, sid)
            .await
            .map_err(storage_err)?;
        let commits = Storage::<Sendable>::load_loose_commits(&self.store, sid)
            .await
            .map_err(storage_err)?;
        let mut doc = AutoCommit::new();
        let mut known = HashSet::new();
        for (head, blob) in fragments
            .iter()
            .map(|f| (f.payload().head(), f.blob()))
            .chain(commits.iter().map(|c| (c.payload().head(), c.blob())))
        {
            doc.load_incremental(blob.as_slice())?;
            known.insert(*head.as_bytes());
        }
        Ok((doc, known))
    }

    /// Applies everything stored for `open` that it lacks; reports a change.
    pub(crate) async fn catch_up(self: &Arc<Self>, open: &OpenDoc) -> Result<(), Error> {
        let sid = sedimentree_id(open.url);
        let fragments = Storage::<Sendable>::load_fragments(&self.store, sid)
            .await
            .map_err(storage_err)?;
        let commits = Storage::<Sendable>::load_loose_commits(&self.store, sid)
            .await
            .map_err(storage_err)?;
        let mut changed = false;
        for (head, blob) in fragments
            .iter()
            .map(|f| (f.payload().head(), f.blob()))
            .chain(commits.iter().map(|c| (c.payload().head(), c.blob())))
        {
            changed |= open.apply_blob(head, blob.as_slice());
        }
        if changed {
            self.changed(open.url, Origin::Remote).await;
        }
        Ok(())
    }

    /// Stores items of a local change and pushes them to peers; reports the change.
    async fn store_local(self: &Arc<Self>, open: &OpenDoc, items: NewItems) -> Result<(), Error> {
        if items.is_empty() {
            return Ok(());
        }
        let url = open.url;
        let heads = items.heads.clone();
        let stored = tokio::time::timeout(STORE_TIMEOUT, self.store_items(url, items)).await;
        let result = match stored {
            Ok(result) => result,
            Err(_) => Err(Error::Timeout(STORE_TIMEOUT)),
        };
        if let Err(e) = result {
            // Forget them so the next save retries.
            let mut state = lock(&open.state);
            for head in &heads {
                state.known.remove(head);
            }
            return Err(e);
        }
        self.changed(url, Origin::Local).await;
        Ok(())
    }

    async fn store_items(self: &Arc<Self>, url: DocUrl, items: NewItems) -> Result<(), Error> {
        let sid = sedimentree_id(url);
        if items.fragments.is_empty() {
            // Loose changes alone (an edit's): each stored, then pushed to every peer subscribed
            // to the document, one way, no round trip.
            for (commit, blob) in items.commits {
                self.node
                    .add_commit(sid, commit.head(), commit.parents().clone(), blob)
                    .await
                    .map_err(storage_err)?;
            }
        } else {
            // A bundle among them (a document's history from its start): stored, then synced
            // with every peer in the background (a round trip each).
            self.node
                .store_built_batch(sid, items.commits, items.fragments)
                .await
                .map_err(storage_err)?;
            if self.node.total_connection_count().await > 0 {
                let node = self.node.clone();
                tokio::spawn(async move {
                    if let Err(e) = node
                        .sync_with_all_peers(sid, true, CallTimeout::Default)
                        .await
                    {
                        tracing::debug!(doc = %url, error = %e, "background sync failed");
                    }
                });
            }
        }
        Ok(())
    }

    /// Reports a change to `url`, and opens new links of a followed project.
    async fn changed(self: &Arc<Self>, url: DocUrl, origin: Origin) {
        self.emit(RepoEvent::DocChanged { url, origin });
        if lock(&self.followed).contains(&url) {
            self.open_links(url).await;
        }
    }

    /// Opens every task and board the project `url` lists that is not open yet.
    pub(crate) async fn open_links(self: &Arc<Self>, url: DocUrl) {
        let Some(open) = self.opened(url) else {
            return;
        };
        let Ok(project) = open.with_doc(|d| Project::load(d)) else {
            return;
        };
        for link in project_links(&project) {
            if self.opened(link).is_none()
                && let Err(e) = self.open(link).await
            {
                tracing::warn!(doc = %link, error = %e, "opening a project's document failed");
            }
        }
    }

    pub(crate) async fn add_connection(
        self: &Arc<Self>,
        conn: Authenticated<Conn, Sendable>,
        transport: PeerTransport,
    ) -> Result<PeerId, Error> {
        let peer = conn.peer_id();
        self.node
            .add_connection(conn.clone())
            .await
            .map_err(|e| Error::Sync(e.to_string()))?;
        tracing::info!(%peer, "peer connected");
        self.emit(RepoEvent::PeerConnected { peer });

        let shared = Arc::downgrade(self);
        let node = self.node.clone();
        tokio::spawn(async move {
            let reason = transport.closed().await;
            let _ = node.disconnect(&conn).await;
            tracing::info!(%peer, %reason, "peer disconnected");
            if let Some(shared) = shared.upgrade() {
                shared.emit(RepoEvent::PeerDisconnected { peer, reason });
            }
        });
        Ok(peer)
    }
}

/// The task and board documents a project lists.
pub(crate) fn project_links(project: &Project) -> Vec<DocUrl> {
    project
        .tasks
        .keys()
        .chain(project.boards.keys())
        .copied()
        .collect()
}

/// Folds what lands in the store for `url` (from peers, or replayed) into its open document.
async fn watch(shared: Weak<Shared>, open: Weak<OpenDoc>, node: Node, url: DocUrl) {
    let mut updates = node.load_and_watch(sedimentree_id(url));
    while let Some(event) = updates.next().await {
        let item = match event {
            Ok(WatchEvent::Item(item)) => item,
            Ok(_) => continue,
            Err(e) => {
                tracing::debug!(doc = %url, error = %e, "watch ended");
                break;
            }
        };
        let (Some(shared), Some(open)) = (shared.upgrade(), open.upgrade()) else {
            break;
        };
        let changed = match &item {
            StoredItem::Commit(c) => open.apply_blob(c.payload().head(), c.blob().as_slice()),
            StoredItem::Fragment(f) => open.apply_blob(f.payload().head(), f.blob().as_slice()),
        };
        if changed {
            shared.changed(url, Origin::Remote).await;
        }
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
