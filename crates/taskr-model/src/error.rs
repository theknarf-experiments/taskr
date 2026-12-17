use crate::{DocUrl, StatusCategory, Timestamp, UrlError};

/// Everything that can go wrong in taskr's data model: reading or writing a document, or a
/// domain operation that the model refuses.
///
/// autosurgeon's errors are boxed: they are large, and every domain operation returns this type.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The document's contents do not match the Rust type.
    #[error("failed to read document: {0}")]
    Hydrate(#[source] Box<autosurgeon::HydrateError>),
    /// Writing the Rust value into the document failed.
    #[error("failed to write document: {0}")]
    Reconcile(#[source] Box<autosurgeon::ReconcileError>),
    /// A string that should be a document URL is not one.
    #[error("invalid document URL: {0}")]
    Url(#[from] UrlError),

    /// No status with this id in the project's workflow.
    #[error("unknown status `{0}`")]
    UnknownStatus(String),
    /// The workflow already has a status with this id.
    #[error("duplicate status `{0}`")]
    DuplicateStatus(String),
    /// Status ids are non-empty slugs: lowercase ASCII letters, digits, `-` and `_`, starting
    /// with a letter or digit.
    #[error("invalid status id `{0}`: use lowercase letters, digits, `-` and `_`")]
    InvalidStatusId(String),
    /// Removing the status would leave the workflow without one it needs.
    #[error("cannot remove `{id}`: it is the project's last {category:?} status")]
    LastStatus {
        id: String,
        category: StatusCategory,
    },
    /// The workflow has no statuses at all.
    #[error("the workflow has no statuses")]
    EmptyWorkflow,

    /// A field that must not be empty (after trimming) was empty.
    #[error("{0} must not be empty")]
    Empty(&'static str),
    /// Tags are a single word: no whitespace or commas (those separate filter values).
    #[error("invalid tag `{0}`: tags cannot contain whitespace or commas")]
    InvalidTag(String),

    /// An estimate must be at least one half-day and at most [`MAX_ESTIMATE`](crate::MAX_ESTIMATE).
    #[error("invalid estimate {0}: use 1 to {max} half-days", max = crate::MAX_ESTIMATE)]
    InvalidEstimate(u32),
    /// Planning settings out of range (capacity, workdays, horizon).
    #[error("invalid planning settings: {0}")]
    InvalidPlanning(String),

    /// A task cannot depend on itself.
    #[error("a task cannot depend on itself")]
    SelfDependency,
    /// Adding the dependency would close a cycle; `path` runs from the task, through the new
    /// dependency, back to the task.
    #[error("dependency cycle: {}", fmt_path(.path))]
    Cycle { path: Vec<DocUrl> },

    /// Someone else holds a live claim on the task.
    #[error("claimed by {by} until {until:?}")]
    ClaimedBy { by: String, until: Timestamp },
    /// A claim must end in the future.
    #[error("a claim must end after now")]
    ClaimInPast,

    /// The task has no link to this external.
    #[error("no link to external `{0}`")]
    UnknownExternal(String),

    /// A short id that cannot name any task (empty, too short or not base58).
    #[error("invalid task id `{0}`")]
    InvalidShortId(String),
    /// No task in the project matches.
    #[error("no task matches `{0}`")]
    NotFound(String),
    /// Several tasks in the project match.
    #[error("`{input}` is ambiguous: it matches {} tasks", .candidates.len())]
    Ambiguous {
        input: String,
        candidates: Vec<DocUrl>,
    },
}

fn fmt_path(path: &[DocUrl]) -> String {
    path.iter()
        .map(DocUrl::to_string)
        .collect::<Vec<_>>()
        .join(" -> ")
}

impl From<autosurgeon::HydrateError> for Error {
    fn from(e: autosurgeon::HydrateError) -> Self {
        Self::Hydrate(Box::new(e))
    }
}

impl From<autosurgeon::ReconcileError> for Error {
    fn from(e: autosurgeon::ReconcileError) -> Self {
        Self::Reconcile(Box::new(e))
    }
}
