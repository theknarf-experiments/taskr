//! Derived document URLs for imported issues, and a first change two machines write identically
//! (design §10.2).
//!
//! **The URL.** An imported issue's task is the document whose id is the first 16 bytes of
//! `SHA-256("taskr/external-task/v1\0" ‖ project URL ‖ "\0" ‖ external name ‖ "\0" ‖ node_id)`.
//! Two machines that import the same issue concurrently therefore write to the *same* document
//! (and add the same key to the project's `tasks` map), so syncing them yields one task.
//!
//! **The first change.** That alone is not enough. Each machine's first change would create the
//! root's `description` text, `history` list, `tags` and `external` maps as *its own* objects;
//! Automerge then keeps both as a conflict and shows one, and anything later written into the
//! losing object (a local edit right after the import) disappears from view. Worse, if both wrote
//! into one shared text object, the same text would be inserted twice ("HelloHello").
//!
//! So the task's whole initial state is written as a single change that is *byte-identical* on
//! every machine that imports the same issue state: its actor id is derived too (a hash of the
//! document id and the change's content), its timestamp is the issue's creation time, and its
//! content depends only on the issue, the project and the external's config (no clock, no local
//! name). Automerge identifies changes by hash, so the two imports are one change, and every later
//! edit, from either machine, builds on the same objects. Anything machine-specific (when this
//! machine synced) is written afterwards as an ordinary change.
//!
//! If the two machines saw *different* versions of the issue (it was edited between their
//! imports), their first changes differ, and so do the derived actors (the actor hashes the
//! content, so one actor never has two different changes with the same sequence number). They
//! then merge like any concurrent edits: each conflicting field and object resolves to one
//! machine's value, whole; nothing is duplicated or interleaved; and the next pull brings the
//! task up to date with the issue.

use automerge::transaction::CommitOptions;
use automerge::{ActorId, AutoCommit};
use sha2::{Digest, Sha256};
use taskr_model::{DocUrl, Document, Task};

use crate::Result;

/// The document URL of the task mirroring issue `node_id` of external `external` in `project`.
pub fn task_url(project: DocUrl, external: &str, node_id: &str) -> DocUrl {
    let mut h = Sha256::new();
    h.update(b"taskr/external-task/v1\0");
    h.update(project.to_string().as_bytes());
    h.update(b"\0");
    h.update(external.as_bytes());
    h.update(b"\0");
    h.update(node_id.as_bytes());
    DocUrl::from_bytes(first16(&h.finalize()))
}

fn first16(bytes: &[u8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out.copy_from_slice(&bytes[..16]);
    out
}

/// The task `url`'s first document: `task` as one change with a derived actor, committed at
/// `time` (seconds since the epoch). The same `url`, `task` and `time` always give the same
/// change, byte for byte.
pub fn initial_doc(url: DocUrl, task: &Task, time: i64) -> Result<AutoCommit> {
    let build = |actor: ActorId| -> Result<AutoCommit> {
        let mut doc = AutoCommit::new().with_actor(actor);
        task.save(&mut doc)?;
        doc.commit_with(CommitOptions::default().with_time(time));
        Ok(doc)
    };
    // First with a placeholder actor, to hash the content; then with the actor that hash gives.
    let mut probe = build(ActorId::from(url.as_bytes().as_slice()))?;
    let mut h = Sha256::new();
    h.update(b"taskr/external-actor/v1\0");
    h.update(url.as_bytes());
    h.update(probe.save());
    build(ActorId::from(first16(&h.finalize()).as_slice()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use taskr_model::Timestamp;

    #[test]
    fn urls_are_stable_and_distinct() {
        let p = DocUrl::from_bytes([7; 16]);
        assert_eq!(task_url(p, "gh", "I_1"), task_url(p, "gh", "I_1"));
        assert_ne!(task_url(p, "gh", "I_1"), task_url(p, "gh", "I_2"));
        assert_ne!(task_url(p, "gh", "I_1"), task_url(p, "other", "I_1"));
        assert_ne!(
            task_url(p, "gh", "I_1"),
            task_url(DocUrl::from_bytes([8; 16]), "gh", "I_1")
        );
    }

    #[test]
    fn the_same_task_gives_the_same_change() {
        let p = DocUrl::from_bytes([7; 16]);
        let url = task_url(p, "gh", "I_1");
        let mut task = Task::new(p, "Title", "todo", Timestamp(5));
        task.set_description("Body with ü and 🎉");
        let mut a = initial_doc(url, &task, 5).unwrap();
        let mut b = initial_doc(url, &task, 5).unwrap();
        assert_eq!(a.get_heads(), b.get_heads());
        assert_eq!(a.save(), b.save());

        task.set_title("Other", "x", Timestamp(6)).unwrap();
        let mut c = initial_doc(url, &task, 5).unwrap();
        assert_ne!(a.get_heads(), c.get_heads());
        assert_ne!(a.get_actor(), c.get_actor());
        // Different first changes still merge into one readable task.
        a.merge(&mut c).unwrap();
        let merged = Task::load(&a).unwrap();
        assert!(merged.title == "Title" || merged.title == "Other");
        assert_eq!(merged.description.as_str(), "Body with ü and 🎉");
    }
}
