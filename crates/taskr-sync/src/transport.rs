//! The connections a [`crate::Repo`] syncs over.
//!
//! A Subduction node is generic over one connection type, so every way taskr talks to a peer is
//! a variant of [`PeerTransport`], which passes each [`Transport`] (and, for transports where we
//! run Subduction's handshake ourselves, [`Handshake`]) call to the active variant:
//!
//! - [`PeerTransport::Stream`]: length-prefixed frames over any tokio byte stream: an in-memory
//!   `tokio::io::duplex`, a child process's stdin/stdout (`ssh host taskr serve --stdio`), our own
//!   stdin/stdout (`serve --stdio`), a Unix socket or TCP.
//! - [`PeerTransport::Channel`]: frames over in-process channels (tests, in-memory nodes).
//!
//! Transports whose crates hand back an already authenticated connection of their own type
//! (`subduction_iroh`, `subduction_veilid`) get a variant each behind a cargo feature (`iroh`,
//! `veilid`); their `Authenticated<TheirConn>` is `.map()`ped into the enum and added to the node
//! directly, skipping our handshake:
//!
//! - [`PeerTransport::Iroh`]: a QUIC stream of an Iroh connection (`IrohConnection`).
//! - [`PeerTransport::Veilid`]: a session over Veilid private routes (`VeilidConnection`).
//!
//! Both wrap the transport crate's connection with a close signal, set when its listener task
//! ends or the connection is closed, which is what [`PeerTransport::closed`] waits on.
//!
//! Every frame is at most [`MAX_FRAME_BYTES`] (or a transport's own smaller limit), checked when
//! sent and when a length prefix arrives: an oversized incoming frame closes the connection
//! before its body is read.

use std::sync::{Arc, Mutex};

use future_form::Sendable;
use futures::FutureExt;
use futures::future::BoxFuture;
use subduction_core::handshake::Handshake;
use subduction_core::transport::Transport;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The largest frame any transport carries: 64 MiB.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Frames queued for sending or receiving before the sender waits.
const QUEUE: usize = 64;

/// Why a frame could not be sent or received.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// The connection is closed (by either side, or after an error, given here).
    #[error("connection closed: {0}")]
    Closed(String),
    /// A frame over the size limit.
    #[error("frame of {size} bytes exceeds the {max}-byte limit")]
    FrameTooLarge { size: usize, max: usize },
}

/// A connection to a peer, over one of the transports taskr knows.
#[derive(Debug, Clone, PartialEq)]
pub enum PeerTransport {
    /// Length-prefixed frames over a byte stream.
    Stream(StreamTransport),
    /// Frames over in-process channels.
    Channel(ChannelTransport),
    /// An Iroh (QUIC) connection, authenticated by `subduction_iroh`.
    #[cfg(feature = "iroh")]
    Iroh(IrohConnection),
    /// A Veilid private-route session, authenticated by `subduction_veilid`.
    #[cfg(feature = "veilid")]
    Veilid(VeilidConnection),
}

impl PeerTransport {
    /// Resolves once the connection has closed, with why.
    pub async fn closed(&self) -> String {
        match self {
            Self::Stream(t) => t.link.closed().await,
            Self::Channel(t) => t.link.closed().await,
            #[cfg(feature = "iroh")]
            Self::Iroh(t) => t.closed.wait().await,
            #[cfg(feature = "veilid")]
            Self::Veilid(t) => t.closed.wait().await,
        }
    }

    /// Closes the connection.
    pub fn close(&self) {
        self.close_because("closed locally");
    }

    /// Closes the connection, recording `why` (unless it is closed already).
    pub(crate) fn close_because(&self, why: &str) {
        match self {
            Self::Stream(t) => t.link.close(why),
            Self::Channel(t) => t.link.close(why),
            #[cfg(feature = "iroh")]
            Self::Iroh(t) => t.close(why),
            #[cfg(feature = "veilid")]
            Self::Veilid(t) => t.close(why),
        }
    }

    /// The transport's name, for logs.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Stream(_) => "stream",
            Self::Channel(_) => "channel",
            #[cfg(feature = "iroh")]
            Self::Iroh(_) => "iroh",
            #[cfg(feature = "veilid")]
            Self::Veilid(_) => "veilid",
        }
    }

    /// The link of a transport we frame (and handshake over) ourselves; `None` for those that
    /// bring their own.
    fn link(&self) -> Option<&FrameLink> {
        match self {
            Self::Stream(t) => Some(&t.link),
            Self::Channel(t) => Some(&t.link),
            #[cfg(feature = "iroh")]
            Self::Iroh(_) => None,
            #[cfg(feature = "veilid")]
            Self::Veilid(_) => None,
        }
    }

    /// For [`Handshake`] on a transport that runs its own handshake.
    fn no_handshake(&self) -> TransportError {
        TransportError::Closed(format!(
            "the {} transport runs its own handshake",
            self.kind()
        ))
    }
}

impl From<StreamTransport> for PeerTransport {
    fn from(t: StreamTransport) -> Self {
        Self::Stream(t)
    }
}

impl From<ChannelTransport> for PeerTransport {
    fn from(t: ChannelTransport) -> Self {
        Self::Channel(t)
    }
}

impl Transport<Sendable> for PeerTransport {
    type SendError = TransportError;
    type RecvError = TransportError;
    type DisconnectionError = TransportError;

    fn send_bytes(&self, bytes: &[u8]) -> BoxFuture<'_, Result<(), TransportError>> {
        match self {
            Self::Stream(t) => t.link.send(bytes.to_vec()).boxed(),
            Self::Channel(t) => t.link.send(bytes.to_vec()).boxed(),
            #[cfg(feature = "iroh")]
            Self::Iroh(t) => {
                let send = t.conn.send_bytes(bytes);
                async move { send.await.map_err(|e| t.closed.error(e)) }.boxed()
            }
            #[cfg(feature = "veilid")]
            Self::Veilid(t) => {
                let send = t.conn.send_bytes(bytes);
                async move { send.await.map_err(|e| t.closed.error(e)) }.boxed()
            }
        }
    }

    fn recv_bytes(&self) -> BoxFuture<'_, Result<Vec<u8>, TransportError>> {
        match self {
            Self::Stream(t) => t.link.recv().boxed(),
            Self::Channel(t) => t.link.recv().boxed(),
            #[cfg(feature = "iroh")]
            Self::Iroh(t) => {
                let recv = t.conn.recv_bytes();
                async move { recv.await.map_err(|e| t.closed.error(e)) }.boxed()
            }
            #[cfg(feature = "veilid")]
            Self::Veilid(t) => {
                let recv = t.conn.recv_bytes();
                async move { recv.await.map_err(|e| t.closed.error(e)) }.boxed()
            }
        }
    }

    fn disconnect(&self) -> BoxFuture<'_, Result<(), TransportError>> {
        self.close();
        async { Ok(()) }.boxed()
    }
}

/// Our handshake runs only over transports we frame ourselves; Iroh and Veilid connections
/// arrive authenticated, and refuse it.
impl Handshake<Sendable> for PeerTransport {
    type Error = TransportError;

    fn send(&mut self, bytes: Vec<u8>) -> BoxFuture<'_, Result<(), TransportError>> {
        let sent = match self.link() {
            Some(link) => Ok(link.send(bytes)),
            None => Err(self.no_handshake()),
        };
        async move { sent?.await }.boxed()
    }

    fn recv(&mut self) -> BoxFuture<'_, Result<Vec<u8>, TransportError>> {
        let received = match self.link() {
            Some(link) => Ok(link.recv()),
            None => Err(self.no_handshake()),
        };
        async move { received?.await }.boxed()
    }
}

/// Whether a connection has closed, and why: set once, by whoever notices first (its listener
/// task ending, or a local close). Clones share the state.
#[cfg(any(feature = "iroh", feature = "veilid"))]
#[derive(Clone, Default)]
pub(crate) struct CloseSignal {
    state: Arc<watch::Sender<Option<String>>>,
}

#[cfg(any(feature = "iroh", feature = "veilid"))]
impl CloseSignal {
    /// Records `why` unless already closed.
    pub(crate) fn set(&self, why: &str) {
        self.state.send_if_modified(|state| {
            let first = state.is_none();
            if first {
                *state = Some(why.to_owned());
            }
            first
        });
    }

    pub(crate) async fn wait(&self) -> String {
        let mut rx = self.state.subscribe();
        let why = rx.wait_for(Option::is_some).await.map(|s| s.clone());
        why.ok().flatten().unwrap_or_else(|| "closed".to_owned())
    }

    /// A transport error after `e`, with the close reason if there is one.
    fn error(&self, e: impl std::fmt::Display) -> TransportError {
        let why = self.state.borrow().clone();
        TransportError::Closed(why.unwrap_or_else(|| e.to_string()))
    }
}

#[cfg(any(feature = "iroh", feature = "veilid"))]
impl std::fmt::Debug for CloseSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CloseSignal")
            .field(&*self.state.borrow())
            .finish()
    }
}

/// An Iroh connection: `subduction_iroh`'s transport plus its close signal.
#[cfg(feature = "iroh")]
#[derive(Debug, Clone)]
pub struct IrohConnection {
    pub(crate) conn: subduction_iroh::transport::IrohTransport,
    pub(crate) closed: CloseSignal,
}

#[cfg(feature = "iroh")]
impl IrohConnection {
    pub(crate) fn new(conn: subduction_iroh::transport::IrohTransport) -> Self {
        Self {
            conn,
            closed: CloseSignal::default(),
        }
    }

    pub(crate) fn close(&self, why: &str) {
        self.closed.set(why);
        self.conn.close();
    }

    /// The remote's Iroh endpoint id (not its peer id: the Subduction key is separate).
    pub fn remote_endpoint_id(&self) -> iroh::EndpointId {
        self.conn.quic_connection().remote_id()
    }
}

#[cfg(feature = "iroh")]
impl PartialEq for IrohConnection {
    fn eq(&self, other: &Self) -> bool {
        self.conn == other.conn
    }
}

/// A Veilid session: `subduction_veilid`'s transport plus its close signal.
#[cfg(feature = "veilid")]
#[derive(Debug, Clone)]
pub struct VeilidConnection {
    pub(crate) conn: subduction_veilid::transport::VeilidTransport,
    pub(crate) closed: CloseSignal,
}

#[cfg(feature = "veilid")]
impl VeilidConnection {
    pub(crate) fn new(conn: subduction_veilid::transport::VeilidTransport) -> Self {
        Self {
            conn,
            closed: CloseSignal::default(),
        }
    }

    pub(crate) fn close(&self, why: &str) {
        self.closed.set(why);
        self.conn.close();
    }
}

#[cfg(feature = "veilid")]
impl PartialEq for VeilidConnection {
    fn eq(&self, other: &Self) -> bool {
        self.conn == other.conn
    }
}

/// Whole frames in and out over channels, and the connection's closed state: what every variant
/// that we frame ourselves shares. Clones are the same connection.
#[derive(Clone)]
struct FrameLink {
    inner: Arc<LinkInner>,
}

struct LinkInner {
    out: async_channel::Sender<Vec<u8>>,
    inc: async_channel::Receiver<Vec<u8>>,
    /// `Some(why)` once closed.
    closed: Arc<watch::Sender<Option<String>>>,
    max_frame: usize,
    /// Tasks that end with the connection (a stream's reader, which may block on a read).
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for LinkInner {
    fn drop(&mut self) {
        close(&self.closed, &self.out, &self.inc, "dropped");
        for task in self.tasks.get_mut().map(std::mem::take).unwrap_or_default() {
            task.abort();
        }
    }
}

fn close(
    closed: &watch::Sender<Option<String>>,
    out: &async_channel::Sender<Vec<u8>>,
    inc: &async_channel::Receiver<Vec<u8>>,
    why: &str,
) {
    closed.send_if_modified(|state| {
        if state.is_none() {
            *state = Some(why.to_owned());
            true
        } else {
            false
        }
    });
    // Frames already queued to send still go out; the writer stops after them.
    out.close();
    inc.close();
}

impl FrameLink {
    fn new(
        out: async_channel::Sender<Vec<u8>>,
        inc: async_channel::Receiver<Vec<u8>>,
        closed: Arc<watch::Sender<Option<String>>>,
        max_frame: usize,
    ) -> Self {
        Self {
            inner: Arc::new(LinkInner {
                out,
                inc,
                closed,
                max_frame,
                tasks: Mutex::default(),
            }),
        }
    }

    async fn send(&self, bytes: Vec<u8>) -> Result<(), TransportError> {
        let max = self.inner.max_frame;
        if bytes.len() > max {
            return Err(TransportError::FrameTooLarge {
                size: bytes.len(),
                max,
            });
        }
        self.inner
            .out
            .send(bytes)
            .await
            .map_err(|_| self.closed_error())
    }

    async fn recv(&self) -> Result<Vec<u8>, TransportError> {
        self.inner.inc.recv().await.map_err(|_| self.closed_error())
    }

    fn closed_error(&self) -> TransportError {
        let why = self.inner.closed.borrow().clone();
        TransportError::Closed(why.unwrap_or_else(|| "closed".to_owned()))
    }

    fn close(&self, why: &str) {
        close(&self.inner.closed, &self.inner.out, &self.inner.inc, why);
    }

    async fn closed(&self) -> String {
        let mut rx = self.inner.closed.subscribe();
        // The sender lives in `self`, so this only waits.
        let why = rx.wait_for(Option::is_some).await.map(|s| s.clone());
        why.ok().flatten().unwrap_or_else(|| "closed".to_owned())
    }
}

impl std::fmt::Debug for FrameLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameLink")
            .field("closed", &*self.inner.closed.borrow())
            .finish_non_exhaustive()
    }
}

impl PartialEq for FrameLink {
    /// A connection is equal only to its clones.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

/// Frames over a byte stream: each a 4-byte big-endian length, then that many bytes.
///
/// Reading and writing run as two tasks on the tokio runtime it was made on. The connection
/// closes when the stream ends or fails, when a frame over the limit arrives, or when it is
/// closed or dropped (the writer then finishes the frames already queued and shuts its half
/// down, so the peer sees the stream end).
#[derive(Debug, Clone, PartialEq)]
pub struct StreamTransport {
    link: FrameLink,
}

impl StreamTransport {
    /// Frames over one bidirectional stream (a socket, a `tokio::io::duplex` end).
    ///
    /// Must be called within a tokio runtime; the repo's own is [`crate::Repo::runtime`].
    pub fn new<S>(stream: S, max_frame: usize) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (reader, writer) = tokio::io::split(stream);
        Self::from_halves(reader, writer, max_frame)
    }

    /// Frames read from `reader` and written to `writer`: a child process's stdout and stdin,
    /// or our own stdin and stdout.
    ///
    /// Must be called within a tokio runtime; the repo's own is [`crate::Repo::runtime`].
    pub fn from_halves<R, W>(reader: R, writer: W, max_frame: usize) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let (out_tx, out_rx) = async_channel::bounded(QUEUE);
        let (inc_tx, inc_rx) = async_channel::bounded(QUEUE);
        let closed = Arc::new(watch::Sender::new(None));
        let link = FrameLink::new(out_tx.clone(), inc_rx.clone(), closed.clone(), max_frame);

        let reader_task = {
            let (closed, out, inc) = (closed.clone(), out_tx, inc_rx);
            tokio::spawn(async move {
                let why = read_frames(reader, &inc_tx, max_frame).await;
                close(&closed, &out, &inc, &why);
            })
        };
        // The writer is not aborted with the connection: it stops on its own once the queue is
        // closed and drained.
        tokio::spawn(async move {
            if let Err(why) = write_frames(writer, out_rx).await {
                tracing::debug!(%why, "stream transport writer stopped");
                closed.send_if_modified(|state| {
                    let first = state.is_none();
                    if first {
                        *state = Some(why);
                    }
                    first
                });
            }
        });
        if let Ok(mut tasks) = link.inner.tasks.lock() {
            tasks.push(reader_task);
        }
        Self { link }
    }
}

/// Reads frames into `inc` until the stream ends or fails; returns why it stopped.
async fn read_frames<R>(
    mut reader: R,
    inc: &async_channel::Sender<Vec<u8>>,
    max_frame: usize,
) -> String
where
    R: AsyncRead + Unpin,
{
    loop {
        let mut len = [0u8; 4];
        match reader.read_exact(&mut len).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return "the peer closed the stream".to_owned();
            }
            Err(e) => return format!("read failed: {e}"),
        }
        let len = u32::from_be_bytes(len) as usize;
        if len > max_frame {
            return TransportError::FrameTooLarge {
                size: len,
                max: max_frame,
            }
            .to_string();
        }
        let mut frame = vec![0u8; len];
        if let Err(e) = reader.read_exact(&mut frame).await {
            return format!("read failed mid-frame: {e}");
        }
        if inc.send(frame).await.is_err() {
            return "closed locally".to_owned();
        }
    }
}

/// Writes the frames queued on `out` until it is closed and drained, then shuts the stream down.
async fn write_frames<W>(mut writer: W, out: async_channel::Receiver<Vec<u8>>) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    while let Ok(frame) = out.recv().await {
        let len = u32::try_from(frame.len()).map_err(|_| "frame too large".to_owned())?;
        let write = async {
            writer.write_all(&len.to_be_bytes()).await?;
            writer.write_all(&frame).await?;
            // Flush only when nothing else is queued, so bursts go out together.
            if out.is_empty() {
                writer.flush().await?;
            }
            Ok::<_, std::io::Error>(())
        };
        write.await.map_err(|e| format!("write failed: {e}"))?;
    }
    let _ = writer.shutdown().await;
    Ok(())
}

/// Frames over in-process channels: [`ChannelTransport::pair`] makes both ends.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelTransport {
    link: FrameLink,
}

impl ChannelTransport {
    /// Two connected ends: what one sends, the other receives. Closing either closes both.
    pub fn pair(max_frame: usize) -> (Self, Self) {
        let (a_tx, a_rx) = async_channel::bounded(QUEUE);
        let (b_tx, b_rx) = async_channel::bounded(QUEUE);
        let closed = Arc::new(watch::Sender::new(None));
        let a = FrameLink::new(a_tx, b_rx, closed.clone(), max_frame);
        let b = FrameLink::new(b_tx, a_rx, closed, max_frame);
        (Self { link: a }, Self { link: b })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn frames_cross_a_duplex_stream_intact() {
        runtime().block_on(async {
            let (a, b) = tokio::io::duplex(1024);
            let a = PeerTransport::from(StreamTransport::new(a, MAX_FRAME_BYTES));
            let b = PeerTransport::from(StreamTransport::new(b, MAX_FRAME_BYTES));
            let big = vec![7u8; 100_000];
            a.send_bytes(b"hello").await.unwrap();
            a.send_bytes(&big).await.unwrap();
            a.send_bytes(b"").await.unwrap();
            assert_eq!(b.recv_bytes().await.unwrap(), b"hello");
            assert_eq!(b.recv_bytes().await.unwrap(), big);
            assert_eq!(b.recv_bytes().await.unwrap(), b"");

            // Closing one end ends the other.
            a.disconnect().await.unwrap();
            assert!(b.recv_bytes().await.is_err());
            tokio::time::timeout(Duration::from_secs(5), b.closed())
                .await
                .unwrap();
        });
    }

    #[test]
    fn oversized_frames_are_refused_both_ways() {
        runtime().block_on(async {
            // Sending: refused before anything is written.
            let (a, b) = tokio::io::duplex(1024);
            let a = PeerTransport::from(StreamTransport::new(a, 16));
            let b = PeerTransport::from(StreamTransport::new(b, 16));
            assert_eq!(
                a.send_bytes(&[0u8; 17]).await,
                Err(TransportError::FrameTooLarge { size: 17, max: 16 })
            );
            a.send_bytes(&[1u8; 16]).await.unwrap();
            assert_eq!(b.recv_bytes().await.unwrap(), vec![1u8; 16]);

            // Receiving: a length prefix over the limit closes the connection unread.
            let (raw, ours) = tokio::io::duplex(1024);
            let ours = PeerTransport::from(StreamTransport::new(ours, 16));
            let (_raw_read, mut raw_write) = tokio::io::split(raw);
            raw_write.write_all(&1000u32.to_be_bytes()).await.unwrap();
            raw_write.write_all(&[0u8; 1000]).await.unwrap();
            let err = ours.recv_bytes().await.unwrap_err();
            assert!(
                matches!(&err, TransportError::Closed(why) if why.contains("exceeds")),
                "{err}"
            );
            assert!(ours.closed().await.contains("1000 bytes"));
        });
    }

    #[test]
    fn channel_pairs_carry_frames_and_enforce_the_limit() {
        runtime().block_on(async {
            let (a, b) = ChannelTransport::pair(8);
            let (a, b) = (PeerTransport::from(a), PeerTransport::from(b));
            a.send_bytes(b"ping").await.unwrap();
            assert_eq!(b.recv_bytes().await.unwrap(), b"ping");
            assert!(matches!(
                b.send_bytes(&[0; 9]).await,
                Err(TransportError::FrameTooLarge { .. })
            ));
            b.close();
            assert!(a.recv_bytes().await.is_err());
        });
    }
}
