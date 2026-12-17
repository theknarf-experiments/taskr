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
//! Documents refer to each other by [`DocUrl`], the `automerge:` URL automerge-repo would give
//! them (resolving URLs to documents is the sync layer's job). Sets are maps keyed by URL or id
//! rather than lists: two offline peers that each add an entry merge to both entries, removing is
//! deleting a key, and adding twice is harmless.
//!
//! The structs carry pure, validated domain operations (workflow edits, status changes with
//! history, claims, …) that take the acting user and the time as arguments, so they are
//! deterministic. Apply them through [`Document::edit`], which loads, changes and saves in one
//! step; see [`document`] for why. Short ids (`TSK-4fq2`) live in [`short_id`].
//!
//! Querying (ready, blocked, filters) is not here: it lives in the Datalog crate.
//!
//! # Schema evolution
//!
//! Every document has `schema: 1`. A field added after documents exist must hydrate from a
//! document that lacks it, so it gets `#[autosurgeon(missing = "Default::default")]` (even an
//! `Option`: autosurgeon reads a missing key as an error, not as `None`).

mod board;
pub mod document;
mod error;
mod planning;
mod project;
pub mod short_id;
mod task;
mod text;
mod timestamp;
mod url;

pub use board::{Board, Component, Lane, Source};
pub use document::Document;
pub use error::Error;
pub use planning::{MAX_CAPACITY, MAX_HORIZON_DAYS, Planning, Weekday};
pub use project::{
    BoardEntry, External, Position, Project, Status, StatusCategory, TaskEntry, validate_status_id,
};
pub use task::{
    Claim, ExternalLink, ExternalState, HistoryEntry, Link, LinkKind, MAX_ESTIMATE, Task,
    check_dependency, concurrent_claims, winning_claim,
};
pub use text::CollabText;
pub use timestamp::Timestamp;
pub use url::{DocUrl, SCHEME, UrlError};

/// The schema version every document type writes in its `schema` field.
pub const SCHEMA_VERSION: u32 = 1;
