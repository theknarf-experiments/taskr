//! The relations taskr's documents become, and the standard derived relations: the vocabulary
//! filters are lowered to and Datalog queries are written in.
//!
//! The engine crate (`taskr-query`) produces exactly these relations; this module is the single
//! description of them, so lowered filters and the fact source can't disagree.

use std::fmt::{self, Write as _};

/// A column type, as dep2 spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnType {
    /// `string`: interned text.
    String,
    /// `number`: a signed 64-bit integer.
    Number,
}

impl ColumnType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
        }
    }
}

/// A relation's name and columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Relation {
    pub name: &'static str,
    pub columns: &'static [(&'static str, ColumnType)],
}

impl Relation {
    /// The `.decl` line for the relation.
    pub fn decl(&self) -> String {
        let mut out = format!(".decl {}(", self.name);
        for (i, (name, ty)) in self.columns.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "{name}: {}", ty.as_str());
        }
        out.push(')');
        out
    }

    pub fn arity(&self) -> usize {
        self.columns.len()
    }
}

impl fmt::Display for Relation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.decl())
    }
}

use ColumnType::{Number as N, String as S};

macro_rules! relations {
    ($( $(#[$doc:meta])* $konst:ident = $name:literal ( $($col:literal : $ty:ident),* ); )*) => {
        $(
            $(#[$doc])*
            pub const $konst: Relation = Relation { name: $name, columns: &[$(($col, $ty)),*] };
        )*
    };
}

relations! {
    /// One row per project document: its URL, name and key.
    PROJECT = "project"("p": S, "name": S, "key": S);
    /// One row per workflow status of a project; `ord` is its 0-based position.
    STATUS_DEF = "status_def"("p": S, "status": S, "name": S, "category": S, "ord": N);
    /// One row per task document: URL, project URL, title, status id, creation time (ms).
    TASK = "task"("t": S, "p": S, "title": S, "status": S, "created": N);
    /// The task's priority; no row when unset.
    PRIORITY = "priority"("t": S, "n": N);
    /// The task's assignee; no row when unassigned.
    ASSIGNEE = "assignee"("t": S, "who": S);
    /// The task's deadline (ms); no row when it has none.
    DEADLINE = "deadline"("t": S, "ms": N);
    /// The task's description; no row when it is empty.
    DESC = "desc"("t": S, "text": S);
    /// One row per tag of a task.
    TAG = "tag"("t": S, "tag": S);
    /// `t` depends on `d` (both task URLs).
    DEPENDS_ON = "depends_on"("t": S, "d": S);
    /// The task's claim, expired or not: holder and lease end (ms).
    CLAIM = "claim"("t": S, "by": S, "until": N);
    /// One row per link: kind (`commit`, `pr`, `url`, `file`) and reference.
    LINK = "link"("t": S, "kind": S, "ref": S);
    /// One row per external tracker link: external id, key (`""` until known) and state
    /// (`linked`, `pending_create`, `detached`).
    EXTERNAL = "external"("t": S, "ext": S, "key": S, "state": S);
    /// One row per meta entry.
    META = "meta"("t": S, "k": S, "v": S);
    /// One row per board document: URL, project URL, name.
    BOARD = "board"("b": S, "p": S, "name": S);
    /// The evaluator's clock (ms since the Unix epoch): one row, supplied by the caller.
    NOW = "now"("ms": N);
    /// The caller's identity: one row, supplied by the caller (none if unknown).
    ME = "me"("name": S);

    /// The category (`todo`, `active`, `done`, `cancelled`) of the task's status. No row when
    /// the status isn't in the project's workflow.
    CATEGORY_OF = "category_of"("t": S, "c": S);
    /// The task's status is in category `done` or `cancelled`.
    DONE = "done"("t": S);
    /// A task that isn't done (see [`DONE`]); a status missing from the workflow counts as open.
    OPEN = "open"("t": S);
    /// The task depends on a task that isn't done (or isn't known).
    BLOCKED = "blocked"("t": S);
    /// The task's claim hasn't expired: `until > now`.
    CLAIMED = "claimed"("t": S);
    /// Open, not blocked and not claimed: free to pick up.
    READY = "ready"("t": S);
    /// `d` blocks `t`: `t` depends on `d` and `d` isn't done.
    BLOCKS = "blocks"("d": S, "t": S);
    /// `t` is blocked by `d`, directly or through a chain of unfinished dependencies.
    BLOCKED_BY = "blocked_by"("t": S, "d": S);
}

/// The relations documents and the caller provide.
pub const BASE: &[Relation] = &[
    PROJECT, STATUS_DEF, TASK, PRIORITY, ASSIGNEE, DEADLINE, DESC, TAG, DEPENDS_ON, CLAIM, LINK,
    EXTERNAL, META, BOARD, NOW, ME,
];

/// The standard derived relations.
pub const DERIVED: &[Relation] = &[
    CATEGORY_OF,
    DONE,
    OPEN,
    BLOCKED,
    CLAIMED,
    READY,
    BLOCKS,
    BLOCKED_BY,
];

/// Every relation a query can read: [`BASE`] then [`DERIVED`].
pub fn all() -> impl Iterator<Item = &'static Relation> {
    BASE.iter().chain(DERIVED)
}

/// The relation called `name`, if it's one of taskr's.
pub fn find(name: &str) -> Option<&'static Relation> {
    all().find(|r| r.name == name)
}
