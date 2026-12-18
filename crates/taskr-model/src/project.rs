use std::collections::BTreeMap;

use autosurgeon::{Hydrate, Reconcile};

use crate::{DocUrl, Error, Planning, SCHEMA_VERSION, Timestamp};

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
    #[autosurgeon(with = "autosurgeon::map_with_parseable_keys")]
    pub tasks: BTreeMap<DocUrl, TaskEntry>,
    /// The project's boards, keyed by board document URL.
    #[autosurgeon(with = "autosurgeon::map_with_parseable_keys")]
    pub boards: BTreeMap<DocUrl, BoardEntry>,
    /// External trackers (issue trackers etc.) the project syncs with, keyed by an id local to
    /// the project.
    pub externals: BTreeMap<String, External>,
    /// Planning settings (design §15); unset means [`Planning::default`]. Read them with
    /// [`Project::planning`], change them with [`Project::set_planning`].
    #[autosurgeon(missing = "Default::default")]
    pub planning: Option<Planning>,
}

/// Where to put a status in the workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position<'a> {
    /// Before every other status.
    First,
    /// After every other status.
    Last,
    /// Right after the status with this id.
    After(&'a str),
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
            planning: None,
        }
    }

    // --- Planning -------------------------------------------------------------------------

    /// The planning settings in effect: the stored ones, or the defaults.
    pub fn planning(&self) -> Planning {
        self.planning.clone().unwrap_or_default()
    }

    /// Store `planning` (validated, workdays sorted). Returns whether anything changed.
    pub fn set_planning(&mut self, planning: Planning) -> Result<bool, Error> {
        let planning = planning.normalized()?;
        if self.planning.as_ref() == Some(&planning) {
            return Ok(false);
        }
        self.planning = Some(planning);
        Ok(true)
    }

    /// `todo` (Todo), `doing` (Active), `done` (Done), `cancelled` (Cancelled).
    pub fn default_workflow() -> Vec<Status> {
        vec![
            Status::new("todo", "Todo", StatusCategory::Todo),
            Status::new("doing", "Doing", StatusCategory::Active),
            Status::new("done", "Done", StatusCategory::Done),
            Status::new("cancelled", "Cancelled", StatusCategory::Cancelled),
        ]
    }

    // --- Workflow -------------------------------------------------------------------------

    /// The status with id `id`.
    pub fn status(&self, id: &str) -> Option<&Status> {
        self.workflow.iter().find(|s| s.id == id)
    }

    /// The statuses in `category`, in workflow order.
    pub fn statuses_in(&self, category: StatusCategory) -> impl Iterator<Item = &Status> {
        self.workflow.iter().filter(move |s| s.category == category)
    }

    /// Check the workflow: at least one status, every id a valid slug ([`validate_status_id`]),
    /// no id twice. Two peers that concurrently add a status with the same id can produce a
    /// duplicate after merging, so check documents that came from sync.
    pub fn validate(&self) -> Result<(), Error> {
        if self.workflow.is_empty() {
            return Err(Error::EmptyWorkflow);
        }
        for (i, status) in self.workflow.iter().enumerate() {
            validate_status_id(&status.id)?;
            if self.workflow[..i].iter().any(|s| s.id == status.id) {
                return Err(Error::DuplicateStatus(status.id.clone()));
            }
        }
        Ok(())
    }

    /// Add `status` at `at`. Its id must be a valid slug that isn't in use yet.
    pub fn add_status(&mut self, status: Status, at: Position<'_>) -> Result<(), Error> {
        validate_status_id(&status.id)?;
        if self.status(&status.id).is_some() {
            return Err(Error::DuplicateStatus(status.id));
        }
        if status.name.trim().is_empty() {
            return Err(Error::Empty("status name"));
        }
        let index = self.insertion_index(at)?;
        self.workflow.insert(index, status);
        Ok(())
    }

    /// Remove the status `id`.
    ///
    /// The last `done` status can't be removed: completing a task (`taskr done`) and deciding
    /// whether a dependency is satisfied both need one. Since that status always remains, the
    /// workflow is never empty either. Tasks still in the removed status keep its id; moving
    /// them elsewhere first is the caller's job (the project doesn't see task documents).
    pub fn remove_status(&mut self, id: &str) -> Result<Status, Error> {
        let index = self.index_of(id)?;
        let category = self.workflow[index].category;
        if category == StatusCategory::Done && self.statuses_in(category).count() == 1 {
            return Err(Error::LastStatus {
                id: id.to_owned(),
                category,
            });
        }
        Ok(self.workflow.remove(index))
    }

    /// Give the status `id` a new display name. Its id, which tasks store, stays the same.
    pub fn rename_status(&mut self, id: &str, name: impl Into<String>) -> Result<(), Error> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(Error::Empty("status name"));
        }
        let index = self.index_of(id)?;
        self.workflow[index].name = name;
        Ok(())
    }

    /// Move the status `id` to `to`.
    pub fn move_status(&mut self, id: &str, to: Position<'_>) -> Result<(), Error> {
        let index = self.index_of(id)?;
        if to == Position::After(id) {
            return Ok(()); // Right after itself is where it already is.
        }
        // Check the target before taking the status out, so a bad target changes nothing.
        if let Position::After(other) = to {
            self.index_of(other)?;
        }
        let status = self.workflow.remove(index);
        let target = self.insertion_index(to)?;
        self.workflow.insert(target, status);
        Ok(())
    }

    fn index_of(&self, id: &str) -> Result<usize, Error> {
        self.workflow
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| Error::UnknownStatus(id.to_owned()))
    }

    fn insertion_index(&self, at: Position<'_>) -> Result<usize, Error> {
        Ok(match at {
            Position::First => 0,
            Position::Last => self.workflow.len(),
            Position::After(id) => self.index_of(id)? + 1,
        })
    }

    // --- Membership -----------------------------------------------------------------------

    /// Add the task `url`, added at `at`. Returns `false` (and keeps the original entry) if it
    /// was already there: adding is idempotent.
    pub fn add_task(&mut self, url: DocUrl, at: Timestamp) -> bool {
        if self.tasks.contains_key(&url) {
            return false;
        }
        self.tasks.insert(url, TaskEntry { added_at: at });
        true
    }

    /// Remove the task `url` from the project. Returns whether it was there.
    pub fn remove_task(&mut self, url: DocUrl) -> bool {
        self.tasks.remove(&url).is_some()
    }

    /// Add the board `url` named `name`, or rename it if it is already there.
    pub fn add_board(&mut self, url: DocUrl, name: impl Into<String>) -> Result<(), Error> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(Error::Empty("board name"));
        }
        self.boards.insert(url, BoardEntry { name });
        Ok(())
    }

    /// Remove the board `url` from the project. Returns whether it was there.
    pub fn remove_board(&mut self, url: DocUrl) -> bool {
        self.boards.remove(&url).is_some()
    }
}

/// Status ids are stored in tasks and typed in filters (`status:in-review`), so they are slugs:
/// non-empty, lowercase ASCII letters, digits, `-` and `_`, starting with a letter or digit.
pub fn validate_status_id(id: &str) -> Result<(), Error> {
    let valid = id
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if valid {
        Ok(())
    } else {
        Err(Error::InvalidStatusId(id.to_owned()))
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
