//! `tskr serve`: owns the store, relays the commands of other invocations, listens for peers
//! (Iroh, Veilid, sockets, stdio), keeps the configured peers connected and syncs.
//!
//! Threads, each holding the shared [`ServerInfo`]:
//! - the store socket's accept loop ([`crate::relay`]): relayed commands run one at a time;
//! - one accept loop per `--listen` socket (sync only);
//! - the peer keeper: re-reads `peers.toml` every few seconds, hands `iroh:`/`veilid:` peers to
//!   [`Repo::keep_peer`] and redials stream peers (`ssh://`, `unix:`, `tcp:`) itself;
//! - the syncer: follows every local project, and syncs everything when a peer connects and
//!   every `serve.sync_interval` seconds;
//! - with `[external] interval` in the config, the external puller: pulls every project's
//!   externals (GitHub, read only) at that interval;
//! - with `--stdio`, the connection over stdin/stdout (its end ends the server).
//!
//! The main thread waits for SIGINT or SIGTERM, then stops the threads, removes the sockets and
//! closes the store (Iroh and Veilid endpoints included).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;
use taskr_model::{DocUrl, Project};
use taskr_sync::{MAX_FRAME_BYTES, PeerAddr, PeerTransport, Repo, RepoEvent, StreamTransport};
use tokio::sync::watch;

use crate::cli::{Cli, Command, ServeArgs};
use crate::config::{self, Config, Peers};
use crate::context::Ctx;
use crate::error::{CliError, Result};
use crate::relay::{self, CommandRequest, Hello, Outcome};
use crate::{commands, net, output};

/// How long `serve` waits for a short-lived command to release the store.
const LOCK_WAIT: Duration = Duration::from_secs(3);
/// How often the peer keeper re-reads `peers.toml`.
const PEERS_POLL: Duration = Duration::from_secs(2);
/// Default seconds between full syncs.
const SYNC_INTERVAL: u64 = 300;
/// How long one background sync may take.
const SYNC_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a connection to a socket may take to say what it wants.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long shutdown waits for the threads.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// What relayed commands and the server's threads share.
pub struct ServerInfo {
    pub repo: Arc<Repo>,
    pub config: Config,
    pub socket: PathBuf,
    /// Relayed commands run one at a time (they also set the process-wide color switch).
    commands: Mutex<()>,
    /// Documents already checked for being a project (and followed if one).
    seen: Mutex<HashSet<DocUrl>>,
    /// Lines for stdout (none in `--stdio` mode, where stdout is the protocol).
    events: Option<EventSink>,
    stop: watch::Receiver<bool>,
}

impl std::fmt::Debug for ServerInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerInfo")
            .field("socket", &self.socket)
            .finish_non_exhaustive()
    }
}

/// Where the server reports what happens: JSON lines or text on stdout.
#[derive(Debug, Clone, Copy)]
struct EventSink {
    json: bool,
}

impl EventSink {
    fn emit(&self, json: serde_json::Value, human: &str) {
        let mut out = std::io::stdout().lock();
        let _ = if self.json {
            writeln!(out, "{json}")
        } else {
            writeln!(out, "{human}")
        };
        let _ = out.flush();
    }
}

impl ServerInfo {
    fn emit(&self, json: serde_json::Value, human: &str) {
        if let Some(sink) = &self.events {
            sink.emit(json, human);
        }
    }

    fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    /// Sleeps up to `d`, waking early on shutdown; returns whether the server is stopping.
    fn sleep(&self, d: Duration) -> bool {
        let mut stop = self.stop.clone();
        self.repo.runtime().block_on(async move {
            let _ = tokio::time::timeout(d, stop.wait_for(|s| *s)).await;
        });
        self.stopped()
    }

    /// Follows every local project not followed yet, so its tasks and boards stay fetched.
    fn follow_projects(&self) {
        let Ok(urls) = self.repo.list() else {
            return;
        };
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        for url in urls {
            if seen.contains(&url) {
                continue;
            }
            match self.repo.get::<Project>(url) {
                Ok(Some(_)) => {
                    if let Err(e) = self.repo.follow_project(url) {
                        tracing::warn!(project = %url, error = %e, "following failed");
                        continue;
                    }
                    seen.insert(url);
                }
                Ok(None) => {}
                // Not a project (a task or a board).
                Err(_) => {
                    seen.insert(url);
                }
            }
        }
    }
}

pub fn already_serving() -> CliError {
    CliError::store(
        "already_serving",
        "`taskr serve` is already running for this store",
    )
}

/// `taskr serve`: returns the exit code.
pub fn main(cli: Cli) -> u8 {
    let json = cli.json;
    let Some(Command::Serve(args)) = cli.command else {
        unreachable!("serve::main runs `taskr serve`");
    };
    init_tracing("warn");
    // In `--stdio` mode stdout is the protocol, so errors go to stderr even with `--json`.
    let json_errors = json && !args.stdio;
    let result = config::data_dir().and_then(|dir| match relay::connect(&dir) {
        // A server owns the store: carry this pipe's sync connection to it.
        Some(stream) if args.stdio => net::pipe_stdio(stream),
        Some(_) => Err(already_serving()),
        None => run(args, json, &dir),
    });
    match result {
        Ok(()) => 0,
        Err(e) => crate::render(Err(e), json_errors).print(),
    }
}

pub fn init_tracing(default: &str) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("TASKR_LOG").unwrap_or_else(|_| EnvFilter::new(default));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

/// On, off, or the config's choice, else the default.
fn choose(on: bool, off: bool, configured: Option<bool>, default: bool) -> bool {
    if on {
        true
    } else if off {
        false
    } else {
        configured.unwrap_or(default)
    }
}

fn run(args: ServeArgs, json: bool, data_dir: &Path) -> Result<()> {
    let config = Config::load()?;
    // `[external] interval`: checked before anything starts.
    let external_interval = match &config.external.interval {
        Some(text) => Some(commands::claim::parse_duration(text).map_err(|e| {
            CliError::user(
                "config",
                format!("invalid [external] interval in the config: {}", e.message),
            )
        })?),
        None => None,
    };
    let repo = Arc::new(Repo::open_wait(data_dir, LOCK_WAIT)?);
    let socket = relay::socket_path(data_dir);
    let (stop_tx, stop_rx) = watch::channel(false);
    let events = (!args.stdio).then_some(EventSink { json });

    let store_listener = bind_unix(&socket, true)?;
    let mut sockets = vec![socket.clone()];
    let mut listeners = Vec::new();
    let mut listen_addrs = Vec::new();
    for spec in args.listen.iter().chain(&config.serve.listen) {
        let addr: PeerAddr = spec.parse().map_err(|e: taskr_sync::AddrParseError| {
            CliError::user("invalid_address", e.to_string())
        })?;
        match &addr {
            PeerAddr::Unix(path) => {
                listeners.push(Listener::Unix(bind_unix(path, false)?));
                sockets.push(path.clone());
            }
            PeerAddr::Tcp(sock) => {
                let l = std::net::TcpListener::bind(sock).map_err(|e| {
                    CliError::user("listen", format!("cannot listen on tcp:{sock}: {e}"))
                })?;
                l.set_nonblocking(true)?;
                let bound = l.local_addr()?;
                listeners.push(Listener::Tcp(l));
                listen_addrs.push(PeerAddr::Tcp(bound).to_string());
                continue;
            }
            _ => {
                return Err(CliError::user(
                    "invalid_address",
                    format!("can only listen on unix:<path> or tcp:<ip:port>, not {addr}"),
                ));
            }
        }
        listen_addrs.push(addr.to_string());
    }

    let info = Arc::new(ServerInfo {
        repo: repo.clone(),
        config: config.clone(),
        socket: socket.clone(),
        commands: Mutex::new(()),
        seen: Mutex::default(),
        events,
        stop: stop_rx.clone(),
    });
    info.follow_projects();

    // Endpoints.
    let iroh_on = choose(
        args.iroh,
        args.no_iroh,
        config.serve.iroh,
        cfg!(feature = "iroh") && !args.stdio,
    );
    let veilid_on = choose(
        args.veilid,
        args.no_veilid,
        config.serve.veilid,
        cfg!(feature = "veilid") && !args.stdio,
    );
    let (iroh, iroh_direct) = start_iroh(&repo, &config, &args, iroh_on)?;
    let veilid = start_veilid(&repo, veilid_on)?;

    let mut threads: Vec<JoinHandle<()>> = Vec::new();
    {
        let info = info.clone();
        threads.push(std::thread::spawn(move || {
            accept_loop(&info, Listener::Unix(store_listener), true);
        }));
    }
    for listener in listeners {
        let info = info.clone();
        threads.push(std::thread::spawn(move || {
            accept_loop(&info, listener, false);
        }));
    }
    if args.stdio {
        serve_stdio(&info, stop_tx.clone())?;
    }
    {
        let info = info.clone();
        threads.push(std::thread::spawn(move || keep_peers(&info)));
    }
    {
        let info = info.clone();
        let events = repo.subscribe();
        threads.push(std::thread::spawn(move || sync_loop(&info, &events)));
    }
    if let Some(every) = external_interval {
        let info = info.clone();
        threads.push(std::thread::spawn(move || external_loop(&info, every)));
    }
    if veilid_on {
        let info = info.clone();
        threads.push(std::thread::spawn(move || report_veilid(&info)));
    }

    let mut human = format!(
        "taskr serve: ready\n  store    {}\n  peer id  {}\n  socket   {}",
        data_dir.display(),
        repo.peer_id(),
        socket.display()
    );
    if let Some(id) = &iroh {
        human.push_str(&format!("\n  iroh     {id}"));
        if let Some(direct) = iroh_direct.as_ref().filter(|d| *d != id) {
            human.push_str(&format!("\n           {direct}"));
        }
    }
    if veilid.is_some() {
        human.push_str("\n  veilid   attaching (its address follows when ready)");
    }
    for l in &listen_addrs {
        human.push_str(&format!("\n  listen   {l}"));
    }
    info.emit(
        json!({
            "event": "ready",
            "store": data_dir.display().to_string(),
            "peer_id": repo.peer_id().to_string(),
            "socket": socket.display().to_string(),
            "iroh": iroh,
            "iroh_direct": iroh_direct,
            "veilid": veilid,
            "listen": listen_addrs,
        }),
        &human,
    );

    let why = wait_for_shutdown(&repo, stop_rx)?;
    info.emit(
        json!({"event": "stopping", "reason": why}),
        &format!("taskr serve: stopping ({why})"),
    );
    let _ = stop_tx.send(true);
    for path in &sockets {
        let _ = std::fs::remove_file(path);
    }
    let deadline = Instant::now() + SHUTDOWN_WAIT;
    while Instant::now() < deadline && threads.iter().any(|t| !t.is_finished()) {
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(info);
    if threads.iter().all(|t| t.is_finished())
        && let Ok(repo) = Arc::try_unwrap(repo)
    {
        repo.close();
    }
    Ok(())
}

/// Binds a socket, replacing a stale one (we hold the store lock, so no server uses it).
fn bind_unix(path: &Path, private: bool) -> Result<std::os::unix::net::UnixListener> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        use std::os::unix::fs::FileTypeExt;
        if meta.file_type().is_socket() {
            let _ = std::fs::remove_file(path);
        }
    }
    let listener = std::os::unix::net::UnixListener::bind(path).map_err(|e| {
        CliError::store(
            "listen",
            format!(
                "cannot listen on {} ({e}); Unix socket paths are limited to about 100 bytes",
                path.display()
            ),
        )
    })?;
    if private {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[cfg(feature = "iroh")]
fn start_iroh(
    repo: &Repo,
    config: &Config,
    args: &ServeArgs,
    on: bool,
) -> Result<(Option<String>, Option<String>)> {
    if !on {
        return Ok((None, None));
    }
    let relay = args.iroh_relay.unwrap_or(config.iroh.relay);
    let bind = args.iroh_bind.as_deref().or(config.iroh.bind.as_deref());
    let id = repo
        .start_iroh(net::iroh_options(relay, bind)?)
        .map_err(|e| CliError::user("iroh", format!("starting Iroh failed: {e}")))?;
    let full = repo.iroh_full_address().map(|a| a.to_string());
    Ok((Some(id.to_string()), full))
}

#[cfg(not(feature = "iroh"))]
fn start_iroh(
    _: &Repo,
    _: &Config,
    args: &ServeArgs,
    on: bool,
) -> Result<(Option<String>, Option<String>)> {
    if on && args.iroh {
        return Err(CliError::user(
            "unsupported",
            "this taskr is built without Iroh (feature `iroh`)",
        ));
    }
    Ok((None, None))
}

#[cfg(feature = "veilid")]
fn start_veilid(repo: &Repo, on: bool) -> Result<Option<&'static str>> {
    if !on {
        return Ok(None);
    }
    repo.start_veilid(taskr_sync::VeilidOptions::default())
        .map_err(|e| CliError::user("veilid", format!("starting Veilid failed: {e}")))?;
    Ok(Some("attaching"))
}

#[cfg(not(feature = "veilid"))]
fn start_veilid(_: &Repo, on: bool) -> Result<Option<&'static str>> {
    if on {
        // Only an explicit `--veilid` (or config) turns it on in a build without it.
        return Err(CliError::user(
            "unsupported",
            "this taskr is built without Veilid (feature `veilid`)",
        ));
    }
    Ok(None)
}

/// Reports the Veilid address once it is published (or that starting failed).
#[cfg(feature = "veilid")]
fn report_veilid(info: &ServerInfo) {
    use taskr_sync::VeilidStatus;
    loop {
        if info.stopped() {
            return;
        }
        match info.repo.veilid_status() {
            VeilidStatus::Failed(why) => {
                info.emit(
                    json!({"event": "veilid_failed", "error": why}),
                    &format!("taskr serve: Veilid failed: {why}"),
                );
                return;
            }
            VeilidStatus::Stopped => return,
            VeilidStatus::Ready { .. } => {
                if let Ok(addr) = info.repo.wait_veilid_address(Duration::from_millis(500)) {
                    info.emit(
                        json!({"event": "veilid", "veilid": addr.to_string()}),
                        &format!("taskr serve: Veilid ready\n  veilid   {addr}"),
                    );
                    return;
                }
            }
            VeilidStatus::Attaching => {
                let _ = info.repo.wait_veilid(Duration::from_millis(500));
            }
        }
    }
}

#[cfg(not(feature = "veilid"))]
fn report_veilid(_: &ServerInfo) {}

fn wait_for_shutdown(repo: &Repo, mut stop: watch::Receiver<bool>) -> Result<&'static str> {
    repo.runtime().block_on(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut int = signal(SignalKind::interrupt())?;
        let mut term = signal(SignalKind::terminate())?;
        Ok(tokio::select! {
            _ = int.recv() => "SIGINT",
            _ = term.recv() => "SIGTERM",
            _ = stop.wait_for(|s| *s) => "the stdio connection closed",
        })
    })
}

// --- Sockets -----------------------------------------------------------------------------

enum Listener {
    Unix(std::os::unix::net::UnixListener),
    Tcp(std::net::TcpListener),
}

fn accept_loop(info: &Arc<ServerInfo>, listener: Listener, commands: bool) {
    while !info.stopped() {
        let accepted = match &listener {
            Listener::Unix(l) => l.accept().map(|(s, _)| Conn::Unix(s)),
            Listener::Tcp(l) => l.accept().map(|(s, _)| Conn::Tcp(s)),
        };
        match accepted {
            Ok(conn) => {
                let info = info.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle(&info, conn, commands) {
                        tracing::warn!(error = %e, "serving a connection failed");
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                tracing::warn!(error = %e, "accepting failed");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

enum Conn {
    Unix(std::os::unix::net::UnixStream),
    Tcp(std::net::TcpStream),
}

impl Conn {
    fn io(&mut self) -> &mut dyn ReadWrite {
        match self {
            Conn::Unix(s) => s,
            Conn::Tcp(s) => s,
        }
    }

    fn set_timeouts(&self, t: Option<Duration>) -> std::io::Result<()> {
        match self {
            Conn::Unix(s) => {
                s.set_nonblocking(false)?;
                s.set_read_timeout(t)
            }
            Conn::Tcp(s) => {
                s.set_nonblocking(false)?;
                s.set_nodelay(true)?;
                s.set_read_timeout(t)
            }
        }
    }

    fn into_transport(self, repo: &Repo) -> std::io::Result<PeerTransport> {
        let _rt = repo.runtime().enter();
        Ok(match self {
            Conn::Unix(s) => {
                s.set_nonblocking(true)?;
                let s = tokio::net::UnixStream::from_std(s)?;
                repo.runtime().block_on(async {
                    PeerTransport::from(StreamTransport::new(s, MAX_FRAME_BYTES))
                })
            }
            Conn::Tcp(s) => {
                s.set_nonblocking(true)?;
                let s = tokio::net::TcpStream::from_std(s)?;
                repo.runtime().block_on(async {
                    PeerTransport::from(StreamTransport::new(s, MAX_FRAME_BYTES))
                })
            }
        })
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// Reads a connection's hello frame (within [`HELLO_TIMEOUT`]).
fn read_hello(conn: &mut Conn) -> std::io::Result<Hello> {
    conn.set_timeouts(Some(HELLO_TIMEOUT))?;
    let hello = relay::read_frame(conn.io())?;
    conn.set_timeouts(None)?;
    Ok(hello)
}

/// Whether `e`, before the hello, only means the client hung up: a probe for whether a server is
/// running (`relay::connect` from `taskr board`, a second `taskr serve`) connects and closes at
/// once. Reading then hits EOF, and on macOS even setting the read timeout fails with EINVAL,
/// as BSD sockets refuse `setsockopt` once the peer has closed.
fn closed_before_hello(e: &std::io::Error) -> bool {
    use std::io::ErrorKind as K;
    matches!(
        e.kind(),
        K::UnexpectedEof | K::InvalidInput | K::NotConnected | K::ConnectionReset | K::BrokenPipe
    )
}

fn handle(info: &Arc<ServerInfo>, mut conn: Conn, commands: bool) -> std::io::Result<()> {
    let hello = match read_hello(&mut conn) {
        Ok(hello) => hello,
        Err(e) if closed_before_hello(&e) => {
            tracing::debug!(error = %e, "a connection closed before its hello (a probe)");
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    match hello {
        Hello::Command(request) => {
            let outcome = if commands {
                run_relayed(info, request)
            } else {
                Outcome {
                    stderr: "error: this socket only accepts sync connections\n".to_owned(),
                    exit: crate::error::EXIT_USAGE,
                    ..Outcome::default()
                }
            };
            relay::write_frame(conn.io(), &outcome)
        }
        Hello::Sync => {
            let transport = conn.into_transport(&info.repo)?;
            match info.repo.accept_transport(transport) {
                Ok(peer) => tracing::info!(%peer, "accepted a peer on a socket"),
                Err(e) => tracing::warn!(error = %e, "a peer's handshake failed"),
            }
            Ok(())
        }
    }
}

/// Runs a relayed command in this process and captures what it would have printed.
fn run_relayed(info: &Arc<ServerInfo>, request: CommandRequest) -> Outcome {
    if request.version != relay::VERSION {
        return crate::render(
            Err(CliError::usage(format!(
                "this `taskr serve` speaks relay version {}, the client {}; restart `taskr serve`",
                relay::VERSION,
                request.version
            ))),
            false,
        );
    }
    let argv = crate::cli::protect_negated_terms(request.argv.iter().map(Into::into));
    let mut cli = match <Cli as clap::Parser>::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(e) => {
            let message = e.render().to_string();
            return crate::render(Err(CliError::usage(message.trim())), false);
        }
    };
    let json = cli.json;
    if let (Some(Command::Plan(plan)), Some(cwd)) = (&mut cli.command, &request.cwd)
        && let Some(previous) = &plan.previous
        && previous.is_relative()
    {
        plan.previous = Some(cwd.join(previous));
    }
    let Some(command) = cli.command else {
        return Outcome::default();
    };
    let _one_at_a_time = info.commands.lock().unwrap_or_else(|e| e.into_inner());
    output::set_color(request.color);
    let ctx = Ctx::relayed(
        info.clone(),
        request.project,
        request.actor,
        request.token_env,
    );
    let outcome = crate::render(commands::run(&ctx, command).map(Some), json);
    output::set_color(false);
    drop(ctx);
    info.follow_projects();
    outcome
}

// --- stdio -------------------------------------------------------------------------------

fn serve_stdio(info: &Arc<ServerInfo>, stop: watch::Sender<bool>) -> Result<()> {
    let repo = &info.repo;
    let transport = repo.runtime().block_on(async {
        PeerTransport::from(StreamTransport::from_halves(
            tokio::io::stdin(),
            tokio::io::stdout(),
            MAX_FRAME_BYTES,
        ))
    });
    repo.accept_transport(transport.clone())
        .map_err(|e| CliError::user("peer", format!("the stdio peer's handshake failed: {e}")))?;
    let runtime = repo.runtime().clone();
    std::thread::spawn(move || {
        let why = runtime.block_on(transport.closed());
        tracing::info!(%why, "the stdio connection closed");
        let _ = stop.send(true);
    });
    Ok(())
}

// --- Peers -------------------------------------------------------------------------------

/// How a configured peer is kept.
enum Kept {
    /// By the repo's supervisor ([`Repo::keep_peer`]).
    Repo(PeerAddr),
    /// By our thread (stream peers); dropping the sender stops it.
    Thread(watch::Sender<bool>),
    /// Not kept (its transport is off); retried when its entry changes.
    Not,
}

fn keep_peers(info: &Arc<ServerInfo>) {
    let mut kept: HashMap<String, (String, Kept)> = HashMap::new();
    loop {
        match Peers::load() {
            Ok(peers) => {
                kept.retain(|name, (address, k)| {
                    let current = peers.peers.get(name).map(|e| &e.address);
                    let keep = current == Some(address);
                    if !keep {
                        unkeep(info, k);
                    }
                    keep
                });
                for (name, entry) in &peers.peers {
                    if !kept.contains_key(name) {
                        let k = keep(info, name, entry);
                        kept.insert(name.clone(), (entry.address.clone(), k));
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e.message, "reading the peers failed"),
        }
        if info.sleep(PEERS_POLL) {
            break;
        }
    }
    for (_, k) in kept.values_mut() {
        unkeep(info, k);
    }
}

fn unkeep(info: &ServerInfo, k: &mut Kept) {
    match std::mem::replace(k, Kept::Not) {
        Kept::Repo(addr) => info.repo.forget_peer(&addr),
        Kept::Thread(stop) => {
            let _ = stop.send(true);
        }
        Kept::Not => {}
    }
}

fn keep(info: &Arc<ServerInfo>, name: &str, entry: &config::PeerEntry) -> Kept {
    let (addr, expect) = match (entry.addr(), entry.expected()) {
        (Ok(addr), Ok(expect)) => (addr, expect),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!(peer = name, error = %e.message, "not keeping a peer");
            return Kept::Not;
        }
    };
    match &addr {
        PeerAddr::Iroh(_) | PeerAddr::Veilid(_) => {
            if !transport_running(&info.repo, &addr) {
                info.emit(
                    json!({"event": "peer_skipped", "peer": name, "reason": "transport off"}),
                    &format!("taskr serve: not keeping {name} ({addr}): its transport is off"),
                );
                return Kept::Not;
            }
            info.repo.keep_peer(addr.clone(), expect);
            Kept::Repo(addr)
        }
        PeerAddr::Ws(_) => Kept::Not,
        PeerAddr::Ssh(_) | PeerAddr::Unix(_) | PeerAddr::Tcp(_) => {
            let (tx, rx) = watch::channel(false);
            let info = info.clone();
            let name = name.to_owned();
            std::thread::spawn(move || keep_stream_peer(&info, &name, &addr, expect, rx));
            Kept::Thread(tx)
        }
    }
}

fn transport_running(repo: &Repo, addr: &PeerAddr) -> bool {
    let _ = repo;
    match addr {
        #[cfg(feature = "iroh")]
        PeerAddr::Iroh(_) => repo.iroh_address().is_some(),
        #[cfg(feature = "veilid")]
        PeerAddr::Veilid(_) => !matches!(repo.veilid_status(), taskr_sync::VeilidStatus::Stopped),
        _ => false,
    }
}

/// Keeps a stream peer connected: dial, wait for the connection to close, back off, redial.
fn keep_stream_peer(
    info: &ServerInfo,
    name: &str,
    addr: &PeerAddr,
    expect: Option<taskr_sync::PeerId>,
    mut forget: watch::Receiver<bool>,
) {
    const MIN: Duration = Duration::from_secs(1);
    const MAX: Duration = Duration::from_secs(60);
    let mut delay = MIN;
    while !info.stopped() && !*forget.borrow() {
        match net::dial(&info.repo, &info.config, addr, expect, SYNC_TIMEOUT) {
            Ok(conn) => {
                let since = Instant::now();
                tracing::info!(peer = name, %addr, "connected to kept peer");
                if let Some(transport) = conn.transport() {
                    let mut stop = info.stop.clone();
                    info.repo.runtime().block_on(async {
                        tokio::select! {
                            _ = transport.closed() => {}
                            _ = stop.wait_for(|s| *s) => {}
                            _ = forget.wait_for(|s| *s) => {}
                        }
                    });
                }
                drop(conn);
                if since.elapsed() > MAX {
                    delay = MIN;
                }
            }
            Err(e) => {
                tracing::warn!(peer = name, %addr, error = %e.message, "dialling kept peer failed")
            }
        }
        let mut stop = info.stop.clone();
        let mut forget2 = forget.clone();
        info.repo.runtime().block_on(async {
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = stop.wait_for(|s| *s) => {}
                _ = forget2.wait_for(|s| *s) => {}
            }
        });
        delay = (delay * 2).min(MAX);
    }
}

// --- Externals ---------------------------------------------------------------------------

/// Pulls every external of every local project, now and then every `every` (design §10.2:
/// only when this machine's config asks for it). Reads GitHub only; a failure is reported and
/// retried next time.
fn external_loop(info: &ServerInfo, every: Duration) {
    // Let the endpoints settle first.
    if info.sleep(Duration::from_secs(1)) {
        return;
    }
    loop {
        let projects: Vec<DocUrl> = info
            .repo
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|&url| {
                info.repo
                    .get::<Project>(url)
                    .ok()
                    .flatten()
                    .is_some_and(|p| {
                        p.externals
                            .values()
                            .any(|e| commands::external::is_supported(&e.kind))
                    })
            })
            .collect();
        for project in projects {
            if info.stopped() {
                return;
            }
            let now = taskr_model::Timestamp::now();
            match commands::external::pull_project(&info.repo, project, None, false, now, |var| {
                std::env::var(var).ok()
            }) {
                Ok(reports) => {
                    for r in reports {
                        info.emit(
                            json!({
                                "event": "external_sync",
                                "project": project.to_string(),
                                "external": r.external,
                                "repo": r.repo,
                                "created": r.created,
                                "updated": r.updated,
                                "detached": r.detached,
                                "unchanged": r.unchanged,
                                "not_modified": r.not_modified,
                            }),
                            &format!("taskr serve: {}", commands::external::report_line(&r)),
                        );
                    }
                }
                Err(e) => info.emit(
                    json!({
                        "event": "external_error",
                        "project": project.to_string(),
                        "kind": e.kind,
                        "message": e.message,
                    }),
                    &format!("taskr serve: pulling externals failed: {}", e.message),
                ),
            }
        }
        info.follow_projects();
        if info.sleep(every) {
            return;
        }
    }
}

// --- Syncing -----------------------------------------------------------------------------

fn sync_loop(info: &ServerInfo, events: &crossbeam_channel::Receiver<RepoEvent>) {
    let interval = Duration::from_secs(
        info.config
            .serve
            .sync_interval
            .unwrap_or(SYNC_INTERVAL)
            .max(1),
    );
    let mut next_full = Instant::now() + interval;
    // A peer connected: sync shortly (once the burst of connections settles).
    let mut soon: Option<Instant> = None;
    while !info.stopped() {
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(RepoEvent::PeerConnected { peer }) => {
                info.emit(
                    json!({"event": "peer_connected", "peer_id": peer.to_string()}),
                    &format!("taskr serve: peer {peer} connected"),
                );
                soon = Some(Instant::now() + Duration::from_millis(300));
            }
            Ok(RepoEvent::PeerDisconnected { peer, reason }) => info.emit(
                json!({"event": "peer_disconnected", "peer_id": peer.to_string(), "reason": reason}),
                &format!("taskr serve: peer {peer} disconnected ({reason})"),
            ),
            Ok(RepoEvent::DocChanged { .. }) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
        }
        let now = Instant::now();
        if soon.is_some_and(|t| now >= t) || now >= next_full {
            soon = None;
            next_full = now + interval;
            info.follow_projects();
            if !info.repo.peers().is_empty()
                && let Err(e) = info.repo.sync_all(SYNC_TIMEOUT)
            {
                tracing::warn!(error = %e, "background sync failed");
            }
            info.follow_projects();
        }
    }
}
