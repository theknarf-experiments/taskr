//! Documents as facts: the rows of taskr's base relations
//! ([`taskr_filter_datalog::schema`]) that one document contributes.

use std::collections::BTreeSet;

use taskr_filter_datalog::schema::{self, Relation};
use taskr_model::{Board, DocUrl, ExternalState, LinkKind, Project, StatusCategory, Task};

/// A taskr document, as the query layer receives it.
#[derive(Debug, Clone, PartialEq)]
pub enum Doc {
    Project(Project),
    Task(Task),
    Board(Board),
}

impl From<Project> for Doc {
    fn from(p: Project) -> Self {
        Self::Project(p)
    }
}

impl From<Task> for Doc {
    fn from(t: Task) -> Self {
        Self::Task(t)
    }
}

impl From<Board> for Doc {
    fn from(b: Board) -> Self {
        Self::Board(b)
    }
}

/// One cell of a fact.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Cell {
    Str(String),
    Int(i64),
}

impl From<&str> for Cell {
    fn from(s: &str) -> Self {
        Self::Str(s.to_owned())
    }
}

impl From<String> for Cell {
    fn from(s: String) -> Self {
        Self::Str(s)
    }
}

impl From<i64> for Cell {
    fn from(n: i64) -> Self {
        Self::Int(n)
    }
}

/// One row of a base relation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fact {
    pub relation: &'static str,
    pub cells: Vec<Cell>,
}

impl Fact {
    fn new(relation: Relation, cells: Vec<Cell>) -> Self {
        debug_assert_eq!(relation.arity(), cells.len(), "{}", relation.name);
        Self {
            relation: relation.name,
            cells,
        }
    }
}

/// The lowercase name the model stores for a category.
pub fn category_name(category: StatusCategory) -> &'static str {
    match category {
        StatusCategory::Todo => "todo",
        StatusCategory::Active => "active",
        StatusCategory::Done => "done",
        StatusCategory::Cancelled => "cancelled",
    }
}

fn link_kind(kind: LinkKind) -> &'static str {
    match kind {
        LinkKind::Commit => "commit",
        LinkKind::Pr => "pr",
        LinkKind::Url => "url",
        LinkKind::File => "file",
    }
}

fn external_state(state: ExternalState) -> &'static str {
    match state {
        ExternalState::Linked => "linked",
        ExternalState::PendingCreate => "pending_create",
        ExternalState::Detached => "detached",
    }
}

/// The facts document `url` contributes, as a set (duplicates, e.g. two identical links, are
/// one fact).
pub fn facts(url: &DocUrl, doc: &Doc) -> BTreeSet<Fact> {
    let id = || Cell::Str(url.to_string());
    let mut out = BTreeSet::new();
    let mut add = |relation: Relation, cells: Vec<Cell>| {
        out.insert(Fact::new(relation, cells));
    };
    match doc {
        Doc::Project(p) => {
            add(
                schema::PROJECT,
                vec![id(), p.name.as_str().into(), p.key.as_str().into()],
            );
            for (ord, status) in p.workflow.iter().enumerate() {
                add(
                    schema::STATUS_DEF,
                    vec![
                        id(),
                        status.id.as_str().into(),
                        status.name.as_str().into(),
                        category_name(status.category).into(),
                        Cell::Int(i64::try_from(ord).unwrap_or(i64::MAX)),
                    ],
                );
            }
        }
        Doc::Task(t) => {
            add(
                schema::TASK,
                vec![
                    id(),
                    t.project.to_string().into(),
                    t.title.as_str().into(),
                    t.status.as_str().into(),
                    t.created_at.as_millis().into(),
                ],
            );
            if let Some(n) = t.priority {
                add(schema::PRIORITY, vec![id(), n.into()]);
            }
            if let Some(who) = &t.assignee {
                add(schema::ASSIGNEE, vec![id(), who.as_str().into()]);
            }
            if let Some(deadline) = t.deadline {
                add(schema::DEADLINE, vec![id(), deadline.as_millis().into()]);
            }
            if !t.description.as_str().is_empty() {
                add(schema::DESC, vec![id(), t.description.as_str().into()]);
            }
            for tag in t.tags.keys() {
                add(schema::TAG, vec![id(), tag.as_str().into()]);
            }
            for dep in t.depends_on.keys() {
                add(schema::DEPENDS_ON, vec![id(), dep.to_string().into()]);
            }
            if let Some(claim) = &t.claim {
                add(
                    schema::CLAIM,
                    vec![
                        id(),
                        claim.by.as_str().into(),
                        claim.until.as_millis().into(),
                    ],
                );
            }
            for link in &t.links {
                add(
                    schema::LINK,
                    vec![
                        id(),
                        link_kind(link.kind).into(),
                        link.reference.as_str().into(),
                    ],
                );
            }
            for (ext, link) in &t.external {
                add(
                    schema::EXTERNAL,
                    vec![
                        id(),
                        ext.as_str().into(),
                        link.key.clone().unwrap_or_default().into(),
                        external_state(link.state).into(),
                    ],
                );
            }
            for (k, v) in &t.meta {
                add(
                    schema::META,
                    vec![id(), k.as_str().into(), v.as_str().into()],
                );
            }
        }
        Doc::Board(b) => {
            add(
                schema::BOARD,
                vec![id(), b.project.to_string().into(), b.name.as_str().into()],
            );
        }
    }
    out
}
