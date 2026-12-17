use std::collections::BTreeMap;

use autosurgeon::{Hydrate, Reconcile, Text};

use crate::{SCHEMA_VERSION, Timestamp};

/// A task or backlog item.
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate)]
pub struct Task {
    pub schema: u32,
    /// URL of the project document this task belongs to.
    pub project: String,
    pub title: String,
    /// Automerge text, so concurrent edits merge character by character.
    pub description: Text,
    /// Id of a [`Status`](crate::Status) in the project's workflow.
    pub status: String,
    pub priority: Option<Priority>,
    /// Tags as a set: each present key is a tag (the value is always `true`).
    pub tags: BTreeMap<String, bool>,
    pub assignee: Option<String>,
    /// Tasks this one depends on, as a set keyed by task document URL.
    pub depends_on: BTreeMap<String, bool>,
    pub links: Vec<Link>,
    pub claim: Option<Claim>,
    /// This task's counterpart in each external tracker, keyed by the project's external id.
    pub external: BTreeMap<String, ExternalLink>,
    pub history: Vec<HistoryEntry>,
    pub created_at: Timestamp,
}

impl Task {
    /// A task with an empty description and no optional fields set.
    pub fn new(
        project: impl Into<String>,
        title: impl Into<String>,
        status: impl Into<String>,
        created_at: Timestamp,
    ) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            project: project.into(),
            title: title.into(),
            description: Text::default(),
            status: status.into(),
            priority: None,
            tags: BTreeMap::new(),
            assignee: None,
            depends_on: BTreeMap::new(),
            links: Vec::new(),
            claim: None,
            external: BTreeMap::new(),
            history: Vec::new(),
            created_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Reconcile, Hydrate)]
pub enum Priority {
    #[autosurgeon(rename = "low")]
    Low,
    #[autosurgeon(rename = "medium")]
    Medium,
    #[autosurgeon(rename = "high")]
    High,
}

/// A reference from a task to something outside taskr.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Link {
    pub kind: LinkKind,
    /// A commit hash, PR reference, URL or path, depending on `kind`.
    pub reference: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Reconcile, Hydrate)]
pub enum LinkKind {
    #[autosurgeon(rename = "commit")]
    Commit,
    #[autosurgeon(rename = "pr")]
    Pr,
    #[autosurgeon(rename = "url")]
    Url,
    #[autosurgeon(rename = "file")]
    File,
}

/// Someone (a person or an agent) working on the task until a deadline.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Claim {
    pub by: String,
    pub until: Timestamp,
}

/// The task's counterpart in one external tracker.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct ExternalLink {
    /// Human-facing key in the tracker (e.g. `PROJ-123`); unset until the item exists there.
    pub key: Option<String>,
    /// The tracker's internal id; unset until the item exists there.
    pub id: Option<String>,
    pub url: Option<String>,
    pub state: ExternalState,
    /// When the link was last synced; unset if never.
    pub synced_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Reconcile, Hydrate)]
pub enum ExternalState {
    /// Linked to an existing item in the tracker.
    #[autosurgeon(rename = "linked")]
    Linked,
    /// To be created in the tracker on the next sync.
    #[autosurgeon(rename = "pending_create")]
    PendingCreate,
    /// Was linked; no longer synced.
    #[autosurgeon(rename = "detached")]
    Detached,
}

/// One recorded change to a task field.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct HistoryEntry {
    pub at: Timestamp,
    pub by: String,
    pub field: String,
    pub from: Option<String>,
    pub to: Option<String>,
}
