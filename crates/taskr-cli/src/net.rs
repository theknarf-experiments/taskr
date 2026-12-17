//! Reaching peers: starting the transport an address needs, and dialling it.
//!
//! `iroh:` and `veilid:` go through taskr-sync's endpoints; `unix:`, `tcp:` and `ssh://` are
//! byte streams made here (a socket of a `taskr serve`, or `ssh host taskr serve --stdio`)
//! that carry the sync protocol.

use std::io::Write as _;
use std::time::Duration;

use taskr_sync::{MAX_FRAME_BYTES, PeerAddr, PeerId, PeerTransport, Repo, StreamTransport};

use crate::config::Config;
#[cfg(feature = "iroh")]
use crate::config::IrohRelayMode;
use crate::error::{CliError, Result};
use crate::relay::{self, Hello};

/// A connection we dialled. Dropping it closes a stream connection (and ends its ssh); an
/// Iroh or Veilid connection stays until [`Repo::disconnect`].
#[derive(Debug)]
pub struct Connection {
    pub peer: PeerId,
    transport: Option<PeerTransport>,
    _child: Option<tokio::process::Child>,
}

impl Connection {
    /// The stream transport, if this is a stream connection (to wait on its closing).
    pub fn transport(&self) -> Option<&PeerTransport> {
        self.transport.as_ref()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(t) = &self.transport {
            t.close();
        }
    }
}

/// A sync-layer error met while reaching or syncing with a peer: the peer's problem (exit 1),
/// not the store's.
pub fn peer_error(e: taskr_sync::Error) -> CliError {
    match e {
        taskr_sync::Error::Locked(_) | taskr_sync::Error::Storage(_) => e.into(),
        other => CliError::user("peer", other.to_string()),
    }
}

/// The Iroh options for this config (`bind` only where asked: serve binds the configured
/// socket; one-shot commands take any port).
#[cfg(feature = "iroh")]
pub fn iroh_options(relay: IrohRelayMode, bind: Option<&str>) -> Result<taskr_sync::IrohOptions> {
    let bind = bind
        .map(|b| {
            b.parse().map_err(|_| {
                CliError::user(
                    "config",
                    format!("invalid Iroh bind address `{b}` (ip:port)"),
                )
            })
        })
        .transpose()?;
    Ok(taskr_sync::IrohOptions {
        relay: match relay {
            IrohRelayMode::Default => taskr_sync::IrohRelay::Default,
            IrohRelayMode::Disabled => taskr_sync::IrohRelay::Disabled,
        },
        bind,
    })
}

/// Dials `addr`, starting the Iroh or Veilid endpoint first if it needs one. Veilid may take
/// minutes to attach; it waits up to `timeout` for that.
pub fn dial(
    repo: &Repo,
    config: &Config,
    addr: &PeerAddr,
    expected: Option<PeerId>,
    timeout: Duration,
) -> Result<Connection> {
    let peer = match addr {
        PeerAddr::Iroh(_) => {
            #[cfg(feature = "iroh")]
            if repo.iroh_address().is_none() {
                repo.start_iroh(iroh_options(config.iroh.relay, None)?)
                    .map_err(peer_error)?;
            }
            repo.dial_addr(addr, expected).map_err(peer_error)?
        }
        PeerAddr::Veilid(_) => {
            #[cfg(feature = "veilid")]
            if matches!(repo.veilid_status(), taskr_sync::VeilidStatus::Stopped) {
                repo.start_veilid(taskr_sync::VeilidOptions::default())
                    .map_err(peer_error)?;
            }
            #[cfg(feature = "veilid")]
            repo.wait_veilid(timeout).map_err(peer_error)?;
            repo.dial_addr(addr, expected).map_err(peer_error)?
        }
        PeerAddr::Unix(path) => {
            let mut stream = std::os::unix::net::UnixStream::connect(path).map_err(|e| {
                CliError::user(
                    "peer",
                    format!("cannot connect to unix:{}: {e}", path.display()),
                )
            })?;
            say_sync(&mut stream, addr)?;
            stream.set_nonblocking(true)?;
            let transport = {
                let _rt = repo.runtime().enter();
                let stream = tokio::net::UnixStream::from_std(stream)?;
                stream_transport(repo, stream)
            };
            return finish(repo, transport, None, expected);
        }
        PeerAddr::Tcp(sock) => {
            let mut stream = std::net::TcpStream::connect_timeout(sock, timeout.min(CONNECT))
                .map_err(|e| {
                    CliError::user("peer", format!("cannot connect to tcp:{sock}: {e}"))
                })?;
            stream.set_nodelay(true)?;
            say_sync(&mut stream, addr)?;
            stream.set_nonblocking(true)?;
            let transport = {
                let _rt = repo.runtime().enter();
                let stream = tokio::net::TcpStream::from_std(stream)?;
                stream_transport(repo, stream)
            };
            return finish(repo, transport, None, expected);
        }
        PeerAddr::Ssh(url) => {
            let (transport, child) = ssh(repo, config, url)?;
            return finish(repo, transport, Some(child), expected);
        }
        PeerAddr::Ws(url) => {
            return Err(CliError::user(
                "unsupported",
                format!("{url}: WebSocket peers are not supported yet"),
            ));
        }
    };
    Ok(Connection {
        peer,
        transport: None,
        _child: None,
    })
}

/// How long connecting a TCP socket may take.
const CONNECT: Duration = Duration::from_secs(10);

fn say_sync(stream: &mut impl std::io::Write, addr: &PeerAddr) -> Result<()> {
    relay::write_frame(stream, &Hello::Sync)
        .map_err(|e| CliError::user("peer", format!("{addr}: {e}")))
}

fn stream_transport<S>(repo: &Repo, stream: S) -> PeerTransport
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    repo.runtime()
        .block_on(async { PeerTransport::from(StreamTransport::new(stream, MAX_FRAME_BYTES)) })
}

fn finish(
    repo: &Repo,
    transport: PeerTransport,
    child: Option<tokio::process::Child>,
    expected: Option<PeerId>,
) -> Result<Connection> {
    let peer = repo
        .dial_transport(transport.clone(), expected)
        .map_err(peer_error)?;
    Ok(Connection {
        peer,
        transport: Some(transport),
        _child: child,
    })
}

/// The parts of `ssh://[user@]host[:port][/data-dir]`.
#[derive(Debug, PartialEq, Eq)]
struct SshUrl {
    /// `[user@]host`.
    destination: String,
    port: Option<u16>,
    /// The remote store directory, if given.
    path: Option<String>,
}

fn parse_ssh(url: &str) -> Result<SshUrl> {
    let invalid = |why: &str| CliError::user("invalid_address", format!("{url}: {why}"));
    let rest = url
        .strip_prefix("ssh://")
        .ok_or_else(|| invalid("not an ssh:// address"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], Some(&rest[i..])),
        None => (rest, None),
    };
    let (user, hostport) = match authority.rsplit_once('@') {
        Some((user, hp)) => (Some(user), hp),
        None => (None, authority),
    };
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (host, after) = v6.split_once(']').ok_or_else(|| invalid("unclosed `[`"))?;
        match after.strip_prefix(':') {
            Some(p) => (host, Some(p)),
            None if after.is_empty() => (host, None),
            None => return Err(invalid("junk after `]`")),
        }
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostport, None),
        }
    };
    if host.is_empty() {
        return Err(invalid("missing host"));
    }
    let port = port
        .map(|p| p.parse::<u16>().map_err(|_| invalid("invalid port")))
        .transpose()?;
    let destination = match user {
        Some(user) => format!("{user}@{host}"),
        None => host.to_owned(),
    };
    let path = path.filter(|p| *p != "/").map(str::to_owned);
    Ok(SshUrl {
        destination,
        port,
        path,
    })
}

/// Quotes `s` for a POSIX shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The command line run for an `ssh://` peer: `ssh -o BatchMode=yes [-p port] dest remote`.
fn ssh_command(config: &Config, url: &SshUrl) -> (String, Vec<String>) {
    let program = config
        .ssh
        .program
        .clone()
        .unwrap_or_else(|| "ssh".to_owned());
    let remote = config
        .ssh
        .remote_command
        .clone()
        .unwrap_or_else(|| "taskr serve --stdio".to_owned());
    let remote = match &url.path {
        Some(path) => format!("TASKR_DATA_DIR={} {remote}", shell_quote(path)),
        None => remote,
    };
    let mut args = vec!["-o".to_owned(), "BatchMode=yes".to_owned()];
    if let Some(port) = url.port {
        args.extend(["-p".to_owned(), port.to_string()]);
    }
    args.extend([url.destination.clone(), remote]);
    (program, args)
}

fn ssh(repo: &Repo, config: &Config, url: &str) -> Result<(PeerTransport, tokio::process::Child)> {
    let (program, args) = ssh_command(config, &parse_ssh(url)?);
    let mut child = {
        let _rt = repo.runtime().enter();
        tokio::process::Command::new(&program)
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| CliError::user("peer", format!("{url}: cannot run {program}: {e}")))?
    };
    let (Some(stdout), Some(stdin)) = (child.stdout.take(), child.stdin.take()) else {
        return Err(CliError::user(
            "peer",
            format!("{url}: no pipes to {program}"),
        ));
    };
    let transport = repo.runtime().block_on(async {
        PeerTransport::from(StreamTransport::from_halves(stdout, stdin, MAX_FRAME_BYTES))
    });
    Ok((transport, child))
}

/// For `serve --stdio` while a server runs: send the server's socket a [`Hello::Sync`], then
/// copy bytes both ways between it and stdin/stdout until either side closes.
pub fn pipe_stdio(mut stream: std::os::unix::net::UnixStream) -> Result<()> {
    relay::write_frame(&mut stream, &Hello::Sync)?;
    let mut to_server = stream.try_clone()?;
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut to_server);
        let _ = to_server.shutdown(std::net::Shutdown::Write);
    });
    let mut out = std::io::stdout().lock();
    // Unbuffered both ways: each frame goes through as soon as it is read.
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = match std::io::Read::read(&mut stream, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
            break;
        }
    }
    drop(up);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_urls() {
        let u = parse_ssh("ssh://me@box.local:2222/home/me/.local/share/taskr").unwrap();
        assert_eq!(u.destination, "me@box.local");
        assert_eq!(u.port, Some(2222));
        assert_eq!(u.path.as_deref(), Some("/home/me/.local/share/taskr"));
        let u = parse_ssh("ssh://box").unwrap();
        assert_eq!(
            (u.destination.as_str(), u.port, u.path),
            ("box", None, None)
        );
        let u = parse_ssh("ssh://[::1]:22/").unwrap();
        assert_eq!(
            (u.destination.as_str(), u.port, u.path),
            ("::1", Some(22), None)
        );
        assert!(parse_ssh("ssh://box:notaport").is_err());

        let (program, args) = ssh_command(
            &Config::default(),
            &parse_ssh("ssh://me@box:2222/it's here").unwrap(),
        );
        assert_eq!(program, "ssh");
        assert_eq!(
            args,
            [
                "-o",
                "BatchMode=yes",
                "-p",
                "2222",
                "me@box",
                r"TASKR_DATA_DIR='/it'\''s here' taskr serve --stdio"
            ]
        );
    }
}
