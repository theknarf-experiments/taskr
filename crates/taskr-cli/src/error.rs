//! The CLI's error: a stable machine-readable `kind`, a human message, optional structured
//! details, and the exit code.
//!
//! With `--json` an error prints as `{"error": {"kind": …, "message": …, …details}}`. The kinds
//! are part of the CLI's interface: agents match on them, so never rename one.

use serde_json::{Map, Value, json};

/// Exit code for a user error: bad input, unknown id, refused operation.
pub const EXIT_USER: u8 = 1;
/// Exit code for a usage error (what clap reports).
pub const EXIT_USAGE: u8 = 2;
/// Exit code when the store is locked or can't be read or written.
pub const EXIT_STORE: u8 = 3;

#[derive(Debug)]
pub struct CliError {
    pub kind: &'static str,
    pub message: String,
    pub details: Map<String, Value>,
    pub exit: u8,
    /// What people see instead of `message`, when it differs (e.g. a colored report).
    pub human: Option<String>,
}

pub type Result<T, E = CliError> = std::result::Result<T, E>;

impl CliError {
    /// A user error (exit 1).
    pub fn user(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            details: Map::new(),
            exit: EXIT_USER,
            human: None,
        }
    }

    /// A store or IO error (exit 3).
    pub fn store(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit: EXIT_STORE,
            ..Self::user(kind, message)
        }
    }

    /// A usage error (exit 2).
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            exit: EXIT_USAGE,
            ..Self::user("usage", message)
        }
    }

    /// Adds a structured detail, shown in the JSON error next to `kind` and `message`.
    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.details.insert(key.to_owned(), value.into());
        self
    }

    pub fn to_json(&self) -> Value {
        let mut error = Map::new();
        error.insert("kind".into(), json!(self.kind));
        error.insert("message".into(), json!(self.message));
        error.extend(self.details.clone());
        json!({ "error": error })
    }
}

impl From<taskr_model::Error> for CliError {
    fn from(e: taskr_model::Error) -> Self {
        use taskr_model::Error as M;
        let kind = match &e {
            M::Hydrate(_) | M::Reconcile(_) => "document",
            M::Url(_) => "invalid_url",
            M::UnknownStatus(_) => "unknown_status",
            M::DuplicateStatus(_) => "duplicate_status",
            M::InvalidStatusId(_) => "invalid_status_id",
            M::LastStatus { .. } => "last_status",
            M::EmptyWorkflow => "empty_workflow",
            M::Empty(_) | M::ClaimInPast => "invalid_input",
            M::InvalidTag(_) => "invalid_tag",
            M::InvalidEstimate(_) => "invalid_estimate",
            M::InvalidPlanning(_) => "invalid_planning",
            M::SelfDependency => "self_dependency",
            M::Cycle { .. } => "dependency_cycle",
            M::ClaimedBy { .. } => "claimed",
            M::UnknownExternal(_) => "unknown_external",
            M::InvalidShortId(_) => "invalid_id",
            M::NotFound(_) => "not_found",
            M::Ambiguous { .. } => "ambiguous",
        };
        Self::user(kind, e.to_string())
    }
}

impl From<taskr_sync::Error> for CliError {
    fn from(e: taskr_sync::Error) -> Self {
        use taskr_sync::Error as S;
        match e {
            S::Model(m) => m.into(),
            S::Locked(dir) => Self::store(
                "store_locked",
                format!(
                    "the taskr store at {} is in use by another taskr process; try again when it \
                     has finished",
                    dir.display()
                ),
            ),
            S::Io(e) => e.into(),
            S::Storage(m) => Self::store("io", format!("storage: {m}")),
            S::NotFound(url) => Self::user(
                "not_found",
                format!("document {url} is not in the local store"),
            ),
            other => Self::store("store", other.to_string()),
        }
    }
}

impl From<taskr_external::Error> for CliError {
    fn from(e: taskr_external::Error) -> Self {
        use taskr_external::Error as X;
        match e {
            X::Model(m) => m.into(),
            X::Store(s) => s.into(),
            X::Io(e) => e.into(),
            X::RateLimited(limit) => {
                let message = limit.to_string();
                let mut err = Self::user("rate_limited", message);
                if let Some(secs) = limit.retry_after {
                    err = err.with("retry_after", secs);
                }
                if let Some(reset) = limit.reset {
                    err = err.with("reset", reset);
                }
                err
            }
            X::Http { status, .. } | X::Auth { status, .. } => {
                let kind = e.kind();
                Self::user(kind, e.to_string()).with("status", status)
            }
            other => Self::user(other.kind(), other.to_string()),
        }
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        Self::store("io", e.to_string())
    }
}
