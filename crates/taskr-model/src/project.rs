use std::collections::BTreeMap;

use autosurgeon::{Hydrate, Reconcile};

use crate::{SCHEMA_VERSION, Timestamp};

/// A project: its identity, its workflow, and which tasks, boards and external trackers belong
/// to it.
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate)]
pub struct Project {
    pub schema: u32,
    pub name: String,
    /// Short prefix for human-facing task references, e.g. `TSK`.
    pub key: String,
    /// The statuses a task moves through, in display order.
    pub workflow: Vec<Status>,
    /// The project's tasks, keyed by task document URL.
    pub tasks: BTreeMap<String, TaskEntry>,
    /// The project's boards, keyed by board document URL.
    pub boards: BTreeMap<String, BoardEntry>,
    /// External trackers (issue trackers etc.) the project syncs with, keyed by an id local to
    /// the project.
    pub externals: BTreeMap<String, External>,
}

impl Project {
    /// A project with no tasks, boards or externals, using [`Project::default_workflow`].
    pub fn new(name: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            name: name.into(),
            key: key.into(),
            workflow: Self::default_workflow(),
            tasks: BTreeMap::new(),
            boards: BTreeMap::new(),
            externals: BTreeMap::new(),
        }
    }

    /// `todo` (Todo), `doing` (Active), `done` (Done).
    pub fn default_workflow() -> Vec<Status> {
        vec![
            Status::new("todo", "Todo", StatusCategory::Todo),
            Status::new("doing", "Doing", StatusCategory::Active),
            Status::new("done", "Done", StatusCategory::Done),
        ]
    }
}

/// One step of a project's workflow.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Status {
    /// Stable id that tasks store in their `status` field.
    #[key]
    pub id: String,
    /// Display name; may be renamed without touching tasks.
    pub name: String,
    pub category: StatusCategory,
}

impl Status {
    pub fn new(id: impl Into<String>, name: impl Into<String>, category: StatusCategory) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            category,
        }
    }
}

/// What a status means, independent of what a project calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Reconcile, Hydrate)]
pub enum StatusCategory {
    #[autosurgeon(rename = "todo")]
    Todo,
    #[autosurgeon(rename = "active")]
    Active,
    #[autosurgeon(rename = "done")]
    Done,
    #[autosurgeon(rename = "cancelled")]
    Cancelled,
}

/// A task's membership in a project.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct TaskEntry {
    pub added_at: Timestamp,
}

/// A board's membership in a project.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct BoardEntry {
    pub name: String,
}

/// An external tracker the project is connected to. A placeholder until integrations exist:
/// `kind` names the integration and `config` holds its settings, uninterpreted.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct External {
    pub kind: String,
    pub config: BTreeMap<String, String>,
}
