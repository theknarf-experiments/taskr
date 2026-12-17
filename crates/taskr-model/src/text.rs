//! Collaborative text fields that stay correct with any Unicode.
//!
//! autosurgeon's own [`autosurgeon::Text`] records edits at *byte* offsets of the Rust string and
//! passes them to Automerge's `splice_text`, which counts in the document's text encoding
//! (Unicode code points natively). Once a multi-byte character (an accent, an emoji) precedes an
//! edit, the two disagree and the text is corrupted. [`CollabText`] avoids offsets entirely: it
//! holds the desired value, and saving hands it to Automerge's own `update_text`, which diffs
//! grapheme by grapheme in the document's encoding. Edits to different parts of the text on two
//! peers still merge, since the diff only touches what changed.

use autosurgeon::reconcile::{NoKey, TextReconciler};
use autosurgeon::{Hydrate, HydrateError, ReadDoc, Reconcile, Reconciler};

/// A string stored as Automerge text, so concurrent edits merge character by character.
///
/// Set the new value with [`CollabText::set`] inside [`Document::edit`](crate::Document::edit):
/// saving diffs it against the document's *current* text, so only the changed span is written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollabText(String);

impl CollabText {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Replace the value. Saving writes only the difference from the document's text.
    pub fn set(&mut self, value: impl Into<String>) {
        self.0 = value.into();
    }
}

impl Reconcile for CollabText {
    type Key<'a> = NoKey;

    fn reconcile<R: Reconciler>(&self, mut reconciler: R) -> Result<(), R::Error> {
        // Creates the text object if absent; diffs against it (in the doc's encoding) if present.
        reconciler.text()?.update(&self.0)
    }
}

impl Hydrate for CollabText {
    fn hydrate_text<D: ReadDoc>(doc: &D, obj: &automerge::ObjId) -> Result<Self, HydrateError> {
        Ok(Self(doc.text(obj)?))
    }
}

impl From<&str> for CollabText {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}
