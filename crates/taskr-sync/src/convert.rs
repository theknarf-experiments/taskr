//! Automerge history ⇄ sedimentree items (after cricket's sync crate).
//!
//! Automerge groups its change graph into fragments by hash level, the same depth metric
//! sedimentree uses: level 0 is a single change (a loose commit), level 1 and up a bundle of
//! changes (a fragment). Every item's head hash is its id in both worlds, which is what lets a
//! document skip items it already has.
//!
//! A document's sedimentree id is its 16-byte [`DocUrl`] id zero-padded to 32 bytes.

use std::collections::{BTreeSet, HashSet};

use automerge::{AutoCommit, ChangeHash};
use sedimentree_core::{
    blob::{Blob, BlobMeta},
    fragment::Fragment,
    id::SedimentreeId,
    loose_commit::{LooseCommit, id::CommitId},
};
use taskr_model::DocUrl;

/// The sedimentree a document is synced as: its id zero-padded to 32 bytes.
pub(crate) fn sedimentree_id(url: DocUrl) -> SedimentreeId {
    let mut padded = [0u8; 32];
    padded[..16].copy_from_slice(&url.as_bytes());
    SedimentreeId::new(padded)
}

/// The inverse of [`sedimentree_id`]; `None` for trees that are not a padded 16-byte document id
/// (someone else's data in a shared store).
pub(crate) fn doc_url(id: &SedimentreeId) -> Option<DocUrl> {
    let bytes = id.as_bytes();
    if bytes[16..].iter().any(|b| *b != 0) {
        return None;
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&bytes[..16]);
    Some(DocUrl::from_bytes(out))
}

/// Items in a document's history that the store has not seen yet.
#[derive(Default)]
pub(crate) struct NewItems {
    pub commits: Vec<(LooseCommit, Blob)>,
    pub fragments: Vec<(Fragment, Blob)>,
    /// Heads of everything above, to add to the known set once stored.
    pub heads: Vec<[u8; 32]>,
}

impl NewItems {
    pub fn is_empty(&self) -> bool {
        self.heads.is_empty()
    }

    /// The blobs, fragments first (what `load_incremental` takes).
    pub fn blobs(&self) -> impl Iterator<Item = &Blob> {
        self.fragments
            .iter()
            .map(|(_, b)| b)
            .chain(self.commits.iter().map(|(_, b)| b))
    }
}

/// The items of `doc`'s history whose heads are not in `known`.
///
/// Errs when an item breaks sedimentree's wire limits (at most 255 parents or boundaries, 65535
/// checkpoints).
pub(crate) fn new_items(
    doc: &AutoCommit,
    id: SedimentreeId,
    known: &HashSet<[u8; 32]>,
) -> Result<NewItems, String> {
    let is_new = |f: &automerge::Fragment| !known.contains(&f.head.0);
    let commits: Vec<_> = doc.fragments(0..=0).into_iter().filter(is_new).collect();
    let fragments: Vec<_> = doc.fragments(1..).into_iter().filter(is_new).collect();

    let mut items = NewItems::default();
    let commit_bytes = doc.bundle_fragments(commits.iter().cloned());
    for (f, bytes) in commits.iter().zip(commit_bytes) {
        let blob = Blob::new(bytes);
        let commit = LooseCommit::new(
            id,
            commit_id(f.head),
            f.boundary.iter().copied().map(commit_id).collect(),
            BlobMeta::new(&blob),
        )
        .map_err(|e| format!("change {:?}: {e}", f.head))?;
        items.commits.push((commit, blob));
        items.heads.push(f.head.0);
    }

    let fragment_bytes = doc.bundle_fragments(fragments.iter().cloned());
    for (f, bytes) in fragments.iter().zip(fragment_bytes) {
        let blob = Blob::new(bytes);
        let boundary: BTreeSet<CommitId> = f.boundary.iter().copied().map(commit_id).collect();
        let checkpoints: Vec<CommitId> = f.checkpoints.iter().copied().map(commit_id).collect();
        let fragment = Fragment::new(
            id,
            commit_id(f.head),
            boundary,
            &checkpoints,
            BlobMeta::new(&blob),
        )
        .map_err(|e| format!("fragment {:?}: {e}", f.head))?;
        items.fragments.push((fragment, blob));
        items.heads.push(f.head.0);
    }
    Ok(items)
}

fn commit_id(hash: ChangeHash) -> CommitId {
    CommitId::new(hash.0)
}

#[cfg(test)]
mod tests {
    use automerge::{ROOT, transaction::Transactable};

    use super::*;

    fn doc_with_changes(n: usize) -> AutoCommit {
        let mut doc = AutoCommit::new();
        for i in 0..n {
            doc.put(ROOT, "n", i as u64).unwrap();
            doc.commit();
        }
        doc
    }

    #[test]
    fn items_rebuild_the_doc() {
        let mut doc = doc_with_changes(300);
        let items = new_items(&doc, SedimentreeId::new([0; 32]), &HashSet::new()).unwrap();
        assert!(!items.is_empty());

        let mut copy = AutoCommit::new();
        for blob in items.blobs() {
            copy.load_incremental(blob.as_slice()).unwrap();
        }
        assert_eq!(copy.get_heads(), doc.get_heads());
    }

    #[test]
    fn known_items_are_skipped() {
        let mut doc = doc_with_changes(10);
        let id = SedimentreeId::new([0; 32]);
        let first = new_items(&doc, id, &HashSet::new()).unwrap();
        let known: HashSet<_> = first.heads.into_iter().collect();
        assert!(new_items(&doc, id, &known).unwrap().is_empty());

        doc.put(ROOT, "n", 99u64).unwrap();
        doc.commit();
        let next = new_items(&doc, id, &known).unwrap();
        assert_eq!(next.commits.len(), 1);
        assert_eq!(next.heads[0], doc.get_heads()[0].0);
    }

    #[test]
    fn sedimentree_id_round_trips() {
        let url = DocUrl::random();
        assert_eq!(doc_url(&sedimentree_id(url)), Some(url));
        assert_eq!(doc_url(&SedimentreeId::new([1; 32])), None);
    }
}
