//! Where taskr keeps its data, the per-machine config file, and the peers file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use taskr_sync::{PeerAddr, PeerId};

use crate::error::{CliError, Result};

/// The per-machine config: `$TASKR_CONFIG`, else `<config dir>/taskr/config.toml`.
///
/// ```toml
/// name = "frank"   # who you are in task history (overridden by --as / TASKR_AS)
///
/// [serve]          # `taskr serve` (each overridden by its flag)
/// iroh = true      # listen on Iroh (default: on when built in)
/// veilid = true    # run a Veilid node (default: on when built in)
/// listen = ["unix:/run/user/1000/taskr-sync.sock", "tcp:127.0.0.1:7420"]
/// sync_interval = 300   # seconds between full syncs with connected peers
///
/// [iroh]
/// relay = "default"     # "default": n0's relays and address lookup; "disabled": direct only
/// bind = "0.0.0.0:7421" # a fixed UDP port keeps direct addresses stable (serve only)
///
/// [ssh]            # `ssh://` peers
/// program = "ssh"
/// remote_command = "taskr serve --stdio"
///
/// [external]       # externals (GitHub)
/// interval = "10m" # `taskr serve` pulls every external this often (default: never)
/// ```
///
/// Unknown keys are ignored, so a config written for a newer taskr still loads. Peers live in
/// their own file, which taskr rewrites ([`Peers`]).
#[derive(Debug, Default, Clone, Deserialize)]
pub struct Config {
    /// Display name recorded as `by` in task history.
    pub name: Option<String>,
    #[serde(default)]
    pub serve: ServeConfig,
    #[serde(default)]
    #[cfg_attr(not(feature = "iroh"), allow(dead_code))]
    pub iroh: IrohConfig,
    #[serde(default)]
    pub ssh: SshConfig,
    #[serde(default)]
    pub external: ExternalConfig,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct ExternalConfig {
    /// How often `taskr serve` pulls every external (`10m`, `1h`; units s m h d w). Unset: never.
    /// Only machines with a GitHub token should set it.
    pub interval: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct ServeConfig {
    pub iroh: Option<bool>,
    pub veilid: Option<bool>,
    #[serde(default)]
    pub listen: Vec<String>,
    /// Seconds between full syncs with every connected peer.
    pub sync_interval: Option<u64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum IrohRelayMode {
    /// n0's public relays and address lookup: peers are found by endpoint id, across NATs.
    #[default]
    Default,
    /// No relays and no lookup: peers are dialled at their direct addresses (LANs, tests).
    Disabled,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[cfg_attr(not(feature = "iroh"), allow(dead_code))]
pub struct IrohConfig {
    #[serde(default)]
    pub relay: IrohRelayMode,
    /// The UDP socket `taskr serve` binds, `ip:port`.
    pub bind: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct SshConfig {
    /// The ssh client to run (default `ssh`).
    pub program: Option<String>,
    /// What to run on the remote host (default `taskr serve --stdio`).
    pub remote_command: Option<String>,
}

impl Config {
    /// Reads the config file; a missing file is an empty config.
    pub fn load() -> Result<Self> {
        let Some(path) = config_path() else {
            return Ok(Self::default());
        };
        let Some(text) = read_optional(&path)? else {
            return Ok(Self::default());
        };
        toml::from_str(&text).map_err(|e| {
            CliError::user("config", format!("invalid config {}: {e}", path.display()))
        })
    }
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliError::user(
            "config",
            format!("cannot read {}: {e}", path.display()),
        )),
    }
}

fn config_path() -> Option<PathBuf> {
    match std::env::var_os("TASKR_CONFIG") {
        Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
        _ => dirs::config_dir().map(|d| d.join("taskr").join("config.toml")),
    }
}

/// The peers file: `peers.toml` next to the config file.
pub fn peers_path() -> Result<PathBuf> {
    config_path()
        .map(|p| p.with_file_name("peers.toml"))
        .ok_or_else(|| {
            CliError::user(
                "config",
                "cannot find a config directory for this user; set TASKR_CONFIG",
            )
        })
}

/// The configured peers (`peers.toml`, written by `taskr peer add` and `remove`):
///
/// ```toml
/// [peers.laptop]
/// address = "iroh:ae58…"
/// expect = "6f1c…"   # the peer's key; recorded on first contact when not given
/// ```
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peers {
    #[serde(default)]
    pub peers: BTreeMap<String, PeerEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerEntry {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
}

impl PeerEntry {
    pub fn addr(&self) -> Result<PeerAddr> {
        self.address
            .parse()
            .map_err(|e: taskr_sync::AddrParseError| {
                CliError::user("invalid_address", e.to_string())
            })
    }

    pub fn expected(&self) -> Result<Option<PeerId>> {
        self.expect
            .as_deref()
            .map(taskr_sync::parse_peer_id)
            .transpose()
            .map_err(|e| CliError::user("invalid_peer_id", e.to_string()))
    }
}

impl Peers {
    pub fn load() -> Result<Self> {
        let path = peers_path()?;
        let Some(text) = read_optional(&path)? else {
            return Ok(Self::default());
        };
        toml::from_str(&text)
            .map_err(|e| CliError::user("config", format!("invalid {}: {e}", path.display())))
    }

    /// Writes the file whole (through a temporary file, so a reader never sees half of it).
    pub fn save(&self) -> Result<()> {
        let path = peers_path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = format!(
            "# taskr peers: managed by `taskr peer add | remove` (and first contact).\n\n{}",
            toml::to_string(self).map_err(|e| CliError::user("config", e.to_string()))?
        );
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}

/// The store directory: `$TASKR_DATA_DIR`, else `<data dir>/taskr`.
pub fn data_dir() -> Result<PathBuf> {
    match std::env::var_os("TASKR_DATA_DIR") {
        Some(path) if !path.is_empty() => Ok(PathBuf::from(path)),
        _ => dirs::data_dir().map(|d| d.join("taskr")).ok_or_else(|| {
            CliError::user(
                "config",
                "cannot find a data directory for this user; set TASKR_DATA_DIR",
            )
        }),
    }
}

/// Who is acting: `--as`/`TASKR_AS`, else the config's `name`, else `$USER`, else `unknown`.
pub fn actor(flag: Option<&str>, config: &Config) -> String {
    let non_empty = |s: &str| {
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_owned())
    };
    flag.and_then(non_empty)
        .or_else(|| config.name.as_deref().and_then(non_empty))
        .or_else(|| std::env::var("USER").ok().as_deref().and_then(non_empty))
        .unwrap_or_else(|| "unknown".to_owned())
}
