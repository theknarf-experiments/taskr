//! Where taskr keeps its data, and the per-machine config file.

use std::path::PathBuf;

use serde::Deserialize;

use crate::error::{CliError, Result};

/// The per-machine config: `$TASKR_CONFIG`, else `<config dir>/taskr/config.toml`.
///
/// ```toml
/// name = "frank"   # who you are in task history (overridden by --as / TASKR_AS)
/// ```
///
/// Unknown keys are ignored, so a config written for a newer taskr (peers, …) still loads.
#[derive(Debug, Default, Deserialize)]
pub struct Config {
    /// Display name recorded as `by` in task history.
    pub name: Option<String>,
}

impl Config {
    /// Reads the config file; a missing file is an empty config.
    pub fn load() -> Result<Self> {
        let Some(path) = config_path() else {
            return Ok(Self::default());
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(CliError::user(
                    "config",
                    format!("cannot read config {}: {e}", path.display()),
                ));
            }
        };
        toml::from_str(&text).map_err(|e| {
            CliError::user("config", format!("invalid config {}: {e}", path.display()))
        })
    }
}

fn config_path() -> Option<PathBuf> {
    match std::env::var_os("TASKR_CONFIG") {
        Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
        _ => dirs::config_dir().map(|d| d.join("taskr").join("config.toml")),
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
