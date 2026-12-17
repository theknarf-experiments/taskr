use std::collections::BTreeMap;

use autosurgeon::{Hydrate, Reconcile};

use crate::SCHEMA_VERSION;

/// A saved view over a project's tasks, made of components.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Board {
    pub schema: u32,
    /// URL of the project document this board belongs to.
    pub project: String,
    pub name: String,
    pub components: Vec<Component>,
}

impl Board {
    /// A board with no components.
    pub fn new(project: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            project: project.into(),
            name: name.into(),
            components: Vec::new(),
        }
    }
}

/// One part of a board. Chart components come later.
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
        /// Filter expression selecting the rows.
        filter: String,
        /// Task fields shown as columns, in order.
        columns: Vec<String>,
        /// Task fields to sort by, in priority order.
        sort: Vec<String>,
    },
}

/// A kanban column.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Lane {
    pub title: String,
    /// Filter expression selecting the lane's cards.
    pub filter: String,
    /// Task field assignments applied to a card dropped into the lane (field -> value).
    pub on_drop: BTreeMap<String, String>,
}
