//! taskr's externals (design §10): issue trackers mirrored into a project, GitHub first.
//!
//! Two rules shape everything here:
//!
//! 1. **Sync is one way: external → local.** [`pull::sync`] only *reads* GitHub (every request it
//!    makes is a `GET`) and updates local documents. Nothing in this crate writes to GitHub
//!    except the functions in [`write`], which the CLI calls only from explicit commands
//!    (`taskr external publish | push | comment`), each with a dry run.
//! 2. **Credentials never go in documents or config files.** [`auth::find_token`] borrows a token
//!    from the environment or from the GitHub CLI (`gh auth token`); every API call is our own
//!    REST request ([`http::Client`]).
//!
//! The pieces:
//!
//! - [`config::GithubConfig`]: what an external mirrors (repo, host, query, status labels…),
//!   stored in the project document as `externals.<name> = {kind: "github", config: {…}}`.
//! - [`mirror`]: the mapped field values ([`mirror::Values`]) and the per-field three-way merge
//!   against a link's `base` ([`mirror::merge`]). Pure: no I/O.
//! - [`github`]: GitHub's issue JSON and how it maps to [`mirror::Values`]; the hidden marker.
//! - [`derive`]: the derived document URL of an imported issue, and the deterministic first
//!   change that lets two machines import the same issue concurrently and still end with one task.
//! - [`pull`]: `taskr external sync` against a [`taskr_sync::Repo`].
//! - [`write`]: diff, push, publish, link, unlink and comment.
//! - [`cache`]: the machine-local ETag and `since` cache (never in documents).
//! - `mock` (feature `mock`, tests only): a local fake of the GitHub endpoints used.

pub mod auth;
pub mod cache;
pub mod config;
pub mod derive;
pub mod github;
pub mod http;
pub mod mirror;
pub mod pull;
pub mod write;

#[cfg(feature = "mock")]
pub mod mock;

pub use config::GithubConfig;

/// The `kind` of a GitHub external in the project document.
pub const GITHUB: &str = "github";

/// What `by` says in a task's history when an external changed a field: `external:<name>`.
pub fn actor(external: &str) -> String {
    format!("external:{external}")
}

/// Everything that can go wrong talking to an external or applying what it says.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No token anywhere we look.
    #[error(
        "no GitHub token for {host}: run `gh auth login --hostname {host}`, or set GH_TOKEN \
         (or TASKR_GITHUB_TOKEN)"
    )]
    NoToken { host: String },
    /// The API refused the token (401), or it lacks access (403 without a rate limit).
    #[error("GitHub refused the request ({status}): {message}")]
    Auth { status: u16, message: String },
    /// A rate limit was hit and waiting it out would take too long.
    #[error("{0}")]
    RateLimited(RateLimit),
    /// 404 for something that should exist.
    #[error("not found on GitHub: {0}")]
    NotFound(String),
    /// 410: the issue was deleted (or issues are disabled).
    #[error("gone from GitHub: {0}")]
    Gone(String),
    /// Any other HTTP error status.
    #[error("GitHub answered {status} for {what}: {message}")]
    Http {
        status: u16,
        what: String,
        message: String,
    },
    /// The request didn't get an answer (DNS, TLS, connection, timeout).
    #[error("cannot reach GitHub: {0}")]
    Network(String),
    /// The answer wasn't the JSON we expected.
    #[error("unexpected answer from GitHub for {what}: {message}")]
    Decode { what: String, message: String },
    /// The external's configuration is invalid.
    #[error("{0}")]
    Config(String),
    /// The project has no external of this name.
    #[error("the project has no external named `{0}`")]
    UnknownExternal(String),
    /// The task isn't linked to the external (or the link is detached).
    #[error("{0}")]
    NotLinked(String),
    /// The task, or the issue, is already linked.
    #[error("{0}")]
    AlreadyLinked(String),
    /// Bad input to a command (an issue reference, a field name).
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Model(#[from] taskr_model::Error),
    #[error(transparent)]
    Store(#[from] taskr_sync::Error),
    #[error("cache: {0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    /// A stable, machine-readable name for the error (the CLI's `error.kind`).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NoToken { .. } => "no_token",
            Self::Auth { .. } => "github_auth",
            Self::RateLimited(_) => "rate_limited",
            Self::NotFound(_) => "github_not_found",
            Self::Gone(_) => "github_gone",
            Self::Http { .. } => "github",
            Self::Network(_) => "network",
            Self::Decode { .. } => "github_decode",
            Self::Config(_) => "external_config",
            Self::UnknownExternal(_) => "unknown_external",
            Self::NotLinked(_) => "not_linked",
            Self::AlreadyLinked(_) => "already_linked",
            Self::Invalid(_) => "invalid_input",
            Self::Model(_) => "document",
            Self::Store(_) => "store",
            Self::Io(_) => "io",
        }
    }
}

/// Details of a rate limit GitHub reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimit {
    /// The secondary (abuse) limit rather than the hourly quota.
    pub secondary: bool,
    /// Seconds GitHub asked us to wait (`Retry-After`).
    pub retry_after: Option<u64>,
    /// When the quota resets, in seconds since the Unix epoch (`x-ratelimit-reset`).
    pub reset: Option<i64>,
}

impl std::fmt::Display for RateLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.secondary {
            write!(f, "GitHub's secondary rate limit was hit")?;
        } else {
            write!(f, "GitHub's API rate limit is used up")?;
        }
        if let Some(secs) = self.retry_after {
            write!(f, "; retry in {secs}s")?;
        } else if let Some(reset) = self.reset {
            let when = jiff::Timestamp::from_second(reset)
                .map(|t| t.to_string())
                .unwrap_or_else(|_| reset.to_string());
            write!(f, "; it resets at {when}")?;
        } else if self.secondary {
            write!(f, "; wait a minute before retrying")?;
        }
        Ok(())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
