//! The machine-local pull cache: ETags and the incremental `since`, per project and external.
//!
//! It lives in the store directory (`<data dir>/external/<hash>.json`), never in a document: it
//! is about what *this machine* has already pulled. Losing it only costs a full pull. It holds no
//! credentials. A cache written for a different scope (repo, query, …) is ignored. It is saved
//! only after a pull applied everything, so an ETag never stands for an answer left unapplied.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use taskr_model::DocUrl;

use crate::Result;

/// The cache directory inside the store directory.
pub const DIR: &str = "external";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullCache {
    /// [`crate::GithubConfig::fingerprint`] of the scope this was written for.
    #[serde(default)]
    pub scope: String,
    /// The newest `updated_at` pulled (RFC 3339): the next incremental pull's `since`.
    #[serde(default)]
    pub since: Option<String>,
    /// When the last full pull finished (ms since the epoch).
    #[serde(default)]
    pub last_full: Option<i64>,
    /// URL → ETag of its last successful answer (listings' first pages, single issues).
    #[serde(default)]
    pub etags: BTreeMap<String, String>,
}

/// Where the cache of `external` in `project` lives under `store_dir`.
pub fn path(store_dir: &Path, project: DocUrl, external: &str) -> PathBuf {
    let digest = Sha256::digest(format!("{project}\0{external}").as_bytes());
    let name: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    store_dir.join(DIR).join(format!("{name}.json"))
}

impl PullCache {
    /// The cache at `path` if it was written for `scope`; else an empty one for it.
    pub fn load(path: &Path, scope: &str) -> Self {
        let cache = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PullCache>(&bytes).ok());
        match cache {
            Some(cache) if cache.scope == scope => cache,
            _ => Self {
                scope: scope.to_owned(),
                ..Self::default()
            },
        }
    }

    /// Writes it whole, through a temporary file.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(
            &tmp,
            serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?,
        )?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}
