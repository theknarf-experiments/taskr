use std::collections::BTreeMap;

use autosurgeon::{Hydrate, Reconcile};

use crate::{DocUrl, SCHEMA_VERSION};

/// A saved view over a project's tasks: Datalog rules plus components that render relations
/// (design §11). The model only stores them; `taskr-query` compiles and evaluates them.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Board {
    pub schema: u32,
    /// The project document this board belongs to.
    pub project: DocUrl,
    pub name: String,
    /// Datalog source shared by the components, defining the relations they can name in a
    /// [`Source::Relation`]. May be empty.
    #[autosurgeon(missing = "Default::default")]
    pub rules: String,
    pub components: Vec<Component>,
}

impl Board {
    /// A board with no rules and no components.
    pub fn new(project: DocUrl, name: impl Into<String>) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            project,
            name: name.into(),
            rules: String::new(),
            components: Vec::new(),
        }
    }
}

/// Where a component's rows come from. Each row is a task, identified by its URL, so actions
/// on a row edit that task's document directly.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub enum Source {
    /// Filter shorthand (`status:todo tag:backend ready:true`), compiled to Datalog.
    #[autosurgeon(rename = "filter")]
    Filter(String),
    /// The name of a relation defined in the board's [`Board::rules`].
    #[autosurgeon(rename = "relation")]
    Relation(String),
}

/// One part of a board.
// Chart components (counts per status, throughput over time) come later.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub enum Component {
    #[autosurgeon(rename = "kanban")]
    Kanban {
        lanes: Vec<Lane>,
        /// Task fields shown on each card.
        card_fields: Vec<String>,
    },
    #[autosurgeon(rename = "table")]
    Table {
        source: Source,
        /// Task fields shown as columns, in order.
        columns: Vec<String>,
        /// Task fields to sort by, in priority order (`-priority` for descending).
        sort: Vec<String>,
        /// At most this many rows; all if unset.
        #[autosurgeon(missing = "Default::default")]
        limit: Option<u32>,
    },
}

/// A kanban column.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Lane {
    pub title: String,
    /// The lane's cards.
    pub source: Source,
    /// What dropping a card into the lane does: task field assignments (field -> value). A
    /// source can't always be reversed into an edit, so the lane says it explicitly.
    pub on_drop: BTreeMap<String, String>,
}
