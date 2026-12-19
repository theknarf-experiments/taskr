//! taskr's externals (design §10): issue trackers (GitHub issues, Jira) mirrored into a project.
//!
//! Two rules shape everything here:
//!
//! 1. **Sync is one way: external → local.** [`pull::sync`] only *reads* the tracker (every
//!    request it makes is a `GET`) and updates local documents. Nothing in this crate writes to a
//!    tracker except [`Tracker::push`], [`Tracker::publish`] and [`Tracker::comment`] (and the
//!    GitHub and Jira functions behind them), which the CLI calls only from explicit commands
//!    (`taskr external publish | push | comment`), each with a dry run.
//! 2. **Credentials never go in documents or config files.** [`auth`] borrows them from the
//!    environment, the GitHub CLI (`gh auth token`), `~/.netrc` or jira-cli's config; every API
//!    call is our own REST request ([`http::Client`]).
//!
//! The pieces:
//!
//! - [`config`]: what an external mirrors ([`GithubConfig`]: repo, query, status labels…;
//!   [`JiraConfig`]: site, project key, JQL, status map…), stored in the project document as
//!   `externals.<name> = {kind: "github" | "jira", config: {…}}`.
//! - [`item::Item`]: an upstream issue as pulling sees it, whatever the service.
//! - [`mirror`]: the mapped field values ([`mirror::Values`]) and the per-field three-way merge
//!   against a link's `base` ([`mirror::merge`]). Pure: no I/O.
//! - [`github`], [`jira`]: each service's JSON, how it maps to [`mirror::Values`], its endpoints
//!   and (Jira) its writes; [`write`](mod@write) has GitHub's writes and the generic link/unlink/diff.
//! - [`tracker`]: [`Tracker`], one external whatever its service: list, fetch, plan and write.
//! - [`derive`](mod@derive): the derived document URL of an imported issue, and the deterministic first
//!   change that lets two machines import the same issue concurrently and still end with one task.
//! - [`pull`]: `taskr external sync` against a [`taskr_sync::Repo`].
//! - [`cache`]: the machine-local ETag and `since` cache (never in documents).
//! - `mock`, `mock_jira` (feature `mock`, tests only): local fakes of the GitHub and Jira
//!   endpoints used.

pub mod auth;
pub mod cache;
pub mod config;
pub mod derive;
pub mod github;
pub mod http;
pub mod item;
pub mod jira;
pub mod mirror;
pub mod pull;
pub mod tracker;
pub mod write;

#[cfg(feature = "mock")]
pub mod mock;
#[cfg(feature = "mock")]
pub mod mock_jira;

pub use config::{ExternalConfig, GithubConfig, JiraConfig};
pub use item::Item;
pub use tracker::Tracker;

/// The `kind` of a GitHub external in the project document.
pub const GITHUB: &str = "github";
/// The `kind` of a Jira external in the project document.
pub const JIRA: &str = "jira";

/// What `by` says in a task's history when an external changed a field: `external:<name>`.
pub fn actor(external: &str) -> String {
    format!("external:{external}")
}

/// The service an external talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Service {
    Github,
    Jira,
}

impl Service {
    /// The service's name for people.
    pub fn name(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Jira => "Jira",
        }
    }

    /// The external `kind` in the project document.
    pub fn kind(self) -> &'static str {
        match self {
            Self::Github => GITHUB,
            Self::Jira => JIRA,
        }
    }

    /// The service of an external `kind`, if this taskr knows it.
    pub fn of_kind(kind: &str) -> Option<Self> {
        match kind {
            GITHUB => Some(Self::Github),
            JIRA => Some(Self::Jira),
            _ => None,
        }
    }
}

impl std::fmt::Display for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

fn no_credentials(service: Service, host: &str) -> String {
    match service {
        Service::Github => format!(
            "no GitHub token for {host}: run `gh auth login --hostname {host}`, or set GH_TOKEN \
             (or TASKR_GITHUB_TOKEN)"
        ),
        Service::Jira => format!(
            "no Jira credentials for {host}: set JIRA_API_TOKEN (or TASKR_JIRA_TOKEN) and, for Jira \
             Cloud, JIRA_USER to your account's email; or add `machine {host} login <email> \
             password <token>` to ~/.netrc"
        ),
    }
}

/// Everything that can go wrong talking to an external or applying what it says.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No credentials anywhere we look.
    #[error("{}", no_credentials(*service, host))]
    NoToken { service: Service, host: String },
    /// The API refused the credentials (401), or they lack access (403 without a rate limit).
    #[error("{service} refused the request ({status}): {message}")]
    Auth {
        service: Service,
        status: u16,
        message: String,
    },
    /// A rate limit was hit and waiting it out would take too long.
    #[error("{0}")]
    RateLimited(RateLimit),
    /// 404 for something that should exist.
    #[error("not found on {service}: {what}")]
    NotFound { service: Service, what: String },
    /// 410: the issue was deleted (or issues are disabled).
    #[error("gone from {service}: {what}")]
    Gone { service: Service, what: String },
    /// Any other HTTP error status.
    #[error("{service} answered {status} for {what}: {message}")]
    Http {
        service: Service,
        status: u16,
        what: String,
        message: String,
    },
    /// The request didn't get an answer (DNS, TLS, connection, timeout).
    #[error("cannot reach {service}: {message}")]
    Network { service: Service, message: String },
    /// The answer wasn't the JSON we expected.
    #[error("unexpected answer from {service} for {what}: {message}")]
    Decode {
        service: Service,
        what: String,
        message: String,
    },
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
        use Service::{Github as G, Jira as J};
        match self {
            Self::NoToken { .. } => "no_token",
            Self::Auth { service: G, .. } => "github_auth",
            Self::Auth { service: J, .. } => "jira_auth",
            Self::RateLimited(_) => "rate_limited",
            Self::NotFound { service: G, .. } => "github_not_found",
            Self::NotFound { service: J, .. } => "jira_not_found",
            Self::Gone { service: G, .. } => "github_gone",
            Self::Gone { service: J, .. } => "jira_gone",
            Self::Http { service: G, .. } => "github",
            Self::Http { service: J, .. } => "jira",
            Self::Network { .. } => "network",
            Self::Decode { service: G, .. } => "github_decode",
            Self::Decode { service: J, .. } => "jira_decode",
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

    /// The item is gone upstream (404 or 410).
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::NotFound { .. } | Self::Gone { .. })
    }
}

/// Details of a rate limit a service reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimit {
    pub service: Service,
    /// GitHub's secondary (abuse) limit rather than the hourly quota.
    pub secondary: bool,
    /// Seconds the service asked us to wait (`Retry-After`).
    pub retry_after: Option<u64>,
    /// When the quota resets, in seconds since the Unix epoch (`x-ratelimit-reset`).
    pub reset: Option<i64>,
}

impl std::fmt::Display for RateLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let service = self.service;
        if self.secondary {
            write!(f, "{service}'s secondary rate limit was hit")?;
        } else if service == Service::Jira {
            write!(f, "Jira's rate limit was hit")?;
        } else {
            write!(f, "{service}'s API rate limit is used up")?;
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
