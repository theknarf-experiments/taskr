//! The local relay: how a `taskr` invocation uses the store while `taskr serve` owns it.
//!
//! The store has a single writer, so while `taskr serve` runs, it holds the store's lock and
//! listens on a Unix socket in the store directory ([`socket_path`], mode 0600). Every other
//! invocation first tries that socket. If a server answers, the invocation does not open the
//! store at all: it sends its command line to the server and prints what comes back.
//!
//! Why forward the command line instead of syncing with the server as a peer (design §9.5's
//! first idea): every command then works unchanged and sees exactly the server's state (no
//! settle round trips, no in-memory copy of the documents a command reads, no window where an
//! edit is only half pushed), and `sync`, `clone` and `whoami` naturally use the server's live
//! connections and endpoints. What the server cannot see of the client is sent along: the
//! project (`--project`/`TASKR_PROJECT`), the acting name (already resolved from `--as`,
//! `TASKR_AS` and the client's config), the working directory (for relative paths), whether
//! the client's stdout wants colors, and its GitHub token variables if set (for externals). The
//! client's other environment (its time zone in particular) does not travel: dates are rendered
//! in the server's.
//!
//! Every connection to a server socket (this one, and `serve --listen unix:/tcp:`) opens with
//! one [`Hello`] frame: a 4-byte big-endian length and JSON. `Command` (accepted only on the
//! store's own socket) is answered with one [`Outcome`] frame. After `Sync` the connection
//! carries the sync protocol (Subduction over length-prefixed frames), as `serve --stdio` does
//! over a pipe; that is how `unix:` and `tcp:` peers, and `serve --stdio` next to a running
//! server, sync.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{CliError, Result};

/// The server's socket, in the store directory.
pub const SOCKET_NAME: &str = "taskr.sock";

/// The relay protocol's version, checked by the server.
pub const VERSION: u32 = 1;

/// The largest frame either side accepts.
const MAX_FRAME: usize = 64 << 20;

/// The first frame on a connection to a server socket.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Hello {
    /// Run a command in the server and answer with its [`Outcome`].
    Command(CommandRequest),
    /// From now on, the connection speaks the sync protocol (we dial, the server accepts).
    Sync,
}

#[derive(Serialize, Deserialize)]
pub struct CommandRequest {
    pub version: u32,
    /// The whole command line, program name first.
    pub argv: Vec<String>,
    /// `--project` / `TASKR_PROJECT` as the client saw it.
    pub project: Option<String>,
    /// The acting name, resolved by the client.
    pub actor: String,
    /// The client's working directory.
    pub cwd: Option<PathBuf>,
    /// Whether the client's stdout wants colors.
    pub color: bool,
    /// The client's credential variables for externals, if set (design §10.1), so a token in the
    /// client's environment works while a server runs. Over the store's private socket, held in
    /// memory for the one command, never logged or stored.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub token_env: std::collections::BTreeMap<String, String>,
}

impl std::fmt::Debug for CommandRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandRequest")
            .field("version", &self.version)
            .field("argv", &self.argv)
            .field("project", &self.project)
            .field("actor", &self.actor)
            .field("cwd", &self.cwd)
            .field("color", &self.color)
            .field("token_env", &self.token_env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// What a command printed, and its exit code.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Outcome {
    pub stdout: String,
    pub stderr: String,
    pub exit: u8,
}

impl Outcome {
    /// Prints it; returns the exit code.
    pub fn print(&self) -> u8 {
        // A closed pipe (`taskr list | head`) is not an error worth reporting.
        let _ = std::io::stdout().lock().write_all(self.stdout.as_bytes());
        let _ = std::io::stderr().lock().write_all(self.stderr.as_bytes());
        self.exit
    }
}

pub fn write_frame(w: &mut (impl Write + ?Sized), value: &impl Serialize) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    let len = u32::try_from(bytes.len()).map_err(std::io::Error::other)?;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(&bytes)?;
    w.flush()
}

/// Reads one frame, unbuffered: nothing past it is consumed, so the stream can be handed on.
pub fn read_frame<T: DeserializeOwned>(r: &mut (impl Read + ?Sized)) -> std::io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(std::io::Error::other(format!(
            "frame of {len} bytes is too large"
        )));
    }
    let mut bytes = vec![0u8; len];
    r.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(std::io::Error::other)
}

/// The longest socket path used as is (`sun_path` is 108 bytes on Linux, 104 on macOS).
const MAX_SOCKET_PATH: usize = 100;

/// Where the server for `data_dir` listens: `<data_dir>/taskr.sock`, or, when that path is too
/// long for a Unix socket, `taskr-<hash of data_dir>.sock` in the user's runtime directory
/// (`$XDG_RUNTIME_DIR`, else the temp directory, which is per user on macOS).
pub fn socket_path(data_dir: &Path) -> PathBuf {
    let inside = data_dir.join(SOCKET_NAME);
    if inside.as_os_str().len() <= MAX_SOCKET_PATH {
        return inside;
    }
    use sha2::Digest;
    let absolute = std::path::absolute(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let digest = sha2::Sha256::digest(absolute.as_os_str().as_encoded_bytes());
    let name = format!("taskr-{}.sock", hex16(&digest));
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join(name)
}

fn hex16(bytes: &[u8]) -> String {
    bytes.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The running server's socket for `data_dir`, connected; `None` if no server is running.
/// A socket outside the store directory must belong to the store's owner.
pub fn connect(data_dir: &Path) -> Option<UnixStream> {
    let path = socket_path(data_dir);
    if !path.starts_with(data_dir) {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(data_dir).ok()?.uid();
        if std::fs::symlink_metadata(&path).ok()?.uid() != owner {
            return None;
        }
    }
    UnixStream::connect(path).ok()
}

/// Runs a command in the server behind `stream`.
pub fn forward(mut stream: UnixStream, request: CommandRequest) -> Result<Outcome> {
    let lost = |e: std::io::Error| {
        CliError::store(
            "relay",
            format!("lost the connection to `taskr serve` while relaying the command: {e}"),
        )
    };
    write_frame(&mut stream, &Hello::Command(request)).map_err(lost)?;
    read_frame(&mut stream).map_err(lost)
}
