//! Reading and writing documents, and why every write is load → change → save.
//!
//! [`autosurgeon::reconcile()`] makes the document match the struct: map keys the struct lacks
//! are deleted. So saving a struct that was loaded *before* a peer's change was merged deletes that
//! change (a task the peer added to the project, a tag the peer set). [`Document::edit`] closes
//! that gap by doing the hydrate, the change and the reconcile in one step, against the document
//! as it is now; it is the way to write. [`Document::save`] remains for creating documents and
//! for callers that know what they are doing.

use automerge::AutoCommit;
use automerge::transaction::CommitOptions;
use autosurgeon::{Hydrate, Reconcile};

use crate::Error;

/// A taskr document type: a struct stored at the root of its own Automerge document.
pub trait Document: Reconcile + Hydrate {
    /// Read the whole document into `Self`.
    fn load(doc: &AutoCommit) -> Result<Self, Error> {
        Ok(autosurgeon::hydrate(doc)?)
    }

    /// Write `self` into the document, as a minimal diff against what it already holds.
    ///
    /// Anything in the document that `self` lacks is removed, including a peer's changes merged
    /// after `self` was loaded: prefer [`Document::edit`] for changes to existing documents.
    fn save(&self, doc: &mut AutoCommit) -> Result<(), Error> {
        autosurgeon::reconcile(doc, self)?;
        Ok(())
    }

    /// A fresh document holding `self`, committed as its first change.
    fn new_doc(&self) -> Result<AutoCommit, Error> {
        let mut doc = AutoCommit::new();
        self.save(&mut doc)?;
        doc.commit();
        Ok(doc)
    }

    /// Change the document safely: load its current state, let `f` change it, save the result
    /// and commit it as one Automerge change.
    ///
    /// If `f` fails, nothing is written. If saving fails, the partial write is rolled back.
    /// Uncommitted operations already in `doc` are committed first, as their own change, so the
    /// rollback only ever discards this edit. An edit that changes nothing creates no change.
    ///
    /// `f` may return any error type that a model [`Error`] converts into, so callers can use
    /// their own error type.
    fn edit<R, E>(doc: &mut AutoCommit, f: impl FnOnce(&mut Self) -> Result<R, E>) -> Result<R, E>
    where
        E: From<Error>,
    {
        Self::edit_with(doc, CommitOptions::default(), f)
    }

    /// [`Document::edit`], committing with `options` (a message, a time).
    fn edit_with<R, E>(
        doc: &mut AutoCommit,
        options: CommitOptions,
        f: impl FnOnce(&mut Self) -> Result<R, E>,
    ) -> Result<R, E>
    where
        E: From<Error>,
    {
        doc.commit();
        let mut value = Self::load(doc)?;
        let out = f(&mut value)?;
        if let Err(e) = value.save(doc) {
            doc.rollback();
            return Err(e.into());
        }
        doc.commit_with(options);
        Ok(out)
    }
}

impl Document for crate::Project {}
/// A task's `claim` is resolved by taskr's rule rather than Automerge's pick when peers claimed
/// concurrently ([`crate::Claim::wins_over`]), so every reader agrees on the holder. The
/// conflict may stay in the document (until a different holder's claim replaces it); every read
/// resolves it the same way.
impl Document for crate::Task {
    fn load(doc: &AutoCommit) -> Result<Self, Error> {
        let mut task: crate::Task = autosurgeon::hydrate(doc)?;
        if let Some(claim) = crate::task::winning_claim(doc) {
            task.claim = Some(claim);
        }
        Ok(task)
    }
}
impl Document for crate::Board {}
