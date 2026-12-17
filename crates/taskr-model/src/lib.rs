//! taskr's data model.
//!
//! taskr keeps its data in three kinds of Automerge document, each a plain Rust struct mapped to
//! and from the document with [`autosurgeon`]:
//!
//! - [`Project`]: name, key, workflow, and the membership sets of its tasks, boards and external
//!   trackers.
//! - [`Task`]: one task or backlog item.
//! - [`Board`]: a saved view over a project's tasks.
//!
//! Documents refer to each other by document URL (a plain string here; resolving URLs is the sync
//! layer's job). Membership sets are maps keyed by URL or id rather than lists, so two offline
//! peers that each add an entry merge to both entries instead of a list-order conflict.
//!
//! [`Document`] gives every type the same thin `load`/`save`/`new_doc` wrappers over
//! [`autosurgeon::hydrate`] and [`autosurgeon::reconcile`].

mod board;
mod project;
mod task;
mod timestamp;

use automerge::AutoCommit;
use autosurgeon::{Hydrate, Reconcile};

pub use board::{Board, Component, Lane};
pub use project::{BoardEntry, External, Project, Status, StatusCategory, TaskEntry};
pub use task::{Claim, ExternalLink, ExternalState, HistoryEntry, Link, LinkKind, Priority, Task};
pub use timestamp::Timestamp;

/// The schema version every document type writes in its `schema` field.
pub const SCHEMA_VERSION: u32 = 1;

/// Errors from loading or saving a document.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The document's contents do not match the Rust type.
    #[error("failed to read document: {0}")]
    Hydrate(#[from] autosurgeon::HydrateError),
    /// Writing the Rust value into the document failed.
    #[error("failed to write document: {0}")]
    Reconcile(#[from] autosurgeon::ReconcileError),
}

/// A taskr document type: a struct stored at the root of its own Automerge document.
pub trait Document: Reconcile + Hydrate {
    /// Read the whole document into `Self`.
    fn load(doc: &AutoCommit) -> Result<Self, Error> {
        Ok(autosurgeon::hydrate(doc)?)
    }

    /// Write `self` into the document, as a minimal diff against what it already holds.
    fn save(&self, doc: &mut AutoCommit) -> Result<(), Error> {
        autosurgeon::reconcile(doc, self)?;
        Ok(())
    }

    /// A fresh document holding `self`.
    fn new_doc(&self) -> Result<AutoCommit, Error> {
        let mut doc = AutoCommit::new();
        self.save(&mut doc)?;
        Ok(doc)
    }
}

impl Document for Project {}
impl Document for Task {}
impl Document for Board {}
