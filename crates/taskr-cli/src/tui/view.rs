//! What the TUI shows, as plain data: a board's components with their cards and rows, built
//! from the live engine's results by [`super::live`], rendered by [`super::render`].

use std::cmp::Ordering;
use std::collections::BTreeMap;

use taskr_model::{DocUrl, StatusCategory};

/// One task as a card (kanban) or a row (table).
#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub url: DocUrl,
    /// The short id (`TSK-4fq2`).
    pub id: String,
    pub title: String,
    pub status: String,
    pub category: Option<StatusCategory>,
    pub priority: Option<i64>,
    pub assignee: Option<String>,
    pub tags: Vec<String>,
    /// Who holds a live claim.
    pub claim: Option<String>,
    /// Milliseconds since the epoch.
    pub created: i64,
    pub deadline: Option<i64>,
    /// The other columns of a relation row (a component showing one of the board's rules).
    pub extra: BTreeMap<String, String>,
}

/// A field's value, for sorting and display.
#[derive(Debug, Clone, PartialEq)]
pub enum Field {
    Text(String),
    Int(i64),
    None,
}

impl Field {
    /// Unset sorts last, whichever the direction.
    pub fn cmp_values(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Text(a), Self::Text(b)) => a.to_lowercase().cmp(&b.to_lowercase()),
            (Self::Int(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Int(_)) => Ordering::Greater,
            (Self::None, Self::None) => Ordering::Equal,
            (Self::None, _) => Ordering::Greater,
            (_, Self::None) => Ordering::Less,
        }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

impl Card {
    /// The value of field `name` (`id`, `title`, `status`, `priority`, …, or a relation
    /// column).
    pub fn field(&self, name: &str) -> Field {
        let text = |s: &str| Field::Text(s.to_owned());
        match name {
            "id" => text(&self.id),
            "url" | "t" => Field::Text(self.url.to_string()),
            "title" => text(&self.title),
            "status" => text(&self.status),
            "category" => self
                .category
                .map_or(Field::None, |c| text(crate::output::category_str(c))),
            "priority" => self.priority.map_or(Field::None, Field::Int),
            "assignee" => self.assignee.as_deref().map_or(Field::None, text),
            "tags" if self.tags.is_empty() => Field::None,
            "tags" => Field::Text(self.tags.join(",")),
            "claim" | "claimed_by" => self.claim.as_deref().map_or(Field::None, text),
            "created" => Field::Int(self.created),
            "deadline" | "due" => self.deadline.map_or(Field::None, Field::Int),
            other => self.extra.get(other).map_or(Field::None, |v| text(v)),
        }
    }

    /// Field `name` as table text.
    pub fn display(&self, name: &str) -> String {
        match (name, self.field(name)) {
            (_, Field::None) => String::new(),
            ("created" | "deadline" | "due", Field::Int(ms)) => {
                crate::dates::human(taskr_model::Timestamp(ms))
            }
            ("tags", Field::Text(t)) => t
                .split(',')
                .map(|t| format!("#{t}"))
                .collect::<Vec<_>>()
                .join(" "),
            (_, Field::Int(n)) => n.to_string(),
            (_, Field::Text(t)) => t,
        }
    }
}

/// Sort `cards` by `keys` (`priority`, `-priority` for descending), then by age.
pub fn sort_cards(cards: &mut [Card], keys: &[String]) {
    cards.sort_by(|a, b| {
        keys.iter()
            .map(|key| {
                let (desc, name) = match key.strip_prefix('-') {
                    Some(name) => (true, name),
                    None => (false, key.strip_prefix('+').unwrap_or(key)),
                };
                let (x, y) = (a.field(name), b.field(name));
                if x.is_none() || y.is_none() || !desc {
                    x.cmp_values(&y)
                } else {
                    y.cmp_values(&x)
                }
            })
            .find(|o| o.is_ne())
            .unwrap_or_else(|| a.created.cmp(&b.created).then(a.id.cmp(&b.id)))
    });
}

/// How kanban lanes order their cards: priority, then age (the order `claim --next` picks).
pub const LANE_ORDER: &str = "-priority";

/// A kanban lane.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneView {
    pub title: String,
    pub cards: Vec<Card>,
    /// What moving a card here does (field -> value), or why it can't be done.
    pub drop: Result<BTreeMap<String, String>, String>,
}

/// One component of a board.
#[derive(Debug, Clone, PartialEq)]
pub enum ComponentView {
    Kanban {
        lanes: Vec<LaneView>,
        /// The fields on each card's second line.
        card_fields: Vec<String>,
    },
    Table {
        /// What the source is, for the title.
        title: String,
        columns: Vec<String>,
        /// Every matching row, unsorted; the app sorts, filters and limits.
        rows: Vec<Card>,
        /// The board's sort keys.
        sort: Vec<String>,
        limit: Option<u32>,
    },
    /// A component that failed to load (its query was refused, say).
    Error(String),
}

impl ComponentView {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Kanban { .. } => "kanban",
            Self::Table { .. } => "table",
            Self::Error(_) => "error",
        }
    }
}

/// A board, ready to draw.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BoardView {
    pub name: String,
    pub components: Vec<ComponentView>,
}

/// A board the project has (or the built-in one, when it has none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardChoice {
    /// `None` for the built-in workflow board.
    pub url: Option<DocUrl>,
    pub name: String,
}
