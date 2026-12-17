//! Query results: rows of decoded values with their column names.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;

use taskr_model::{Project, Task};

use crate::facts::category_name;

/// One decoded value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Float(f64),
    /// dep2's in-band NULL (e.g. an aggregate over nothing). taskr's own relations never hold
    /// one; the task columns of filter results use it for unset fields.
    Null,
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Int(_) | Self::Float(_) => 0,
            Self::Str(_) => 1,
            Self::Null => 2,
        }
    }

    /// A total order for sorting rows: numbers by value, strings by text, NULL last.
    pub fn total_cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => a.total_cmp(b),
            #[allow(clippy::cast_precision_loss)]
            (Self::Int(a), Self::Float(b)) => (*a as f64).total_cmp(b),
            #[allow(clippy::cast_precision_loss)]
            (Self::Float(a), Self::Int(b)) => a.total_cmp(&(*b as f64)),
            (Self::Str(a), Self::Str(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Str(s) => f.write_str(s),
            Self::Int(n) => write!(f, "{n}"),
            Self::Float(x) => write!(f, "{x}"),
            Self::Null => f.write_str("NULL"),
        }
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::Str(s.to_owned())
    }
}

impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Self::Int(n)
    }
}

/// The rows of a relation, sorted (see [`Value::total_cmp`]), with its column names.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl Rows {
    pub(crate) fn new(columns: Vec<String>, mut rows: Vec<Vec<Value>>) -> Self {
        rows.sort_by(|a, b| {
            a.iter()
                .zip(b)
                .map(|(x, y)| x.total_cmp(y))
                .find(|o| o.is_ne())
                .unwrap_or_else(|| a.len().cmp(&b.len()))
        });
        Self { columns, rows }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The index of column `name`.
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c == name)
    }

    /// The values of column `name`, in row order.
    pub fn values<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a Value> + 'a {
        let index = self.column(name);
        self.rows
            .iter()
            .filter_map(move |row| index.and_then(|i| row.get(i)))
    }

    /// The string values of column `name`, as a set (handy for URL columns).
    pub fn strings(&self, name: &str) -> BTreeSet<String> {
        self.values(name)
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    }
}

/// The columns of a filter's result: the task's URL and what a list or table shows. Unset
/// optional fields are [`Value::Null`]; `tags` is comma-separated.
pub const TASK_COLUMNS: [&str; 10] = [
    "t", "project", "title", "status", "category", "priority", "assignee", "created", "deadline",
    "tags",
];

/// The result row of task `url` (see [`TASK_COLUMNS`]), from the task document and its
/// project (for the status category), when they're known.
pub(crate) fn task_row(url: &str, task: Option<&Task>, project: Option<&Project>) -> Vec<Value> {
    let Some(t) = task else {
        let mut row = vec![Value::from(url)];
        row.resize(TASK_COLUMNS.len(), Value::Null);
        return row;
    };
    let category = project
        .and_then(|p| p.status(&t.status))
        .map_or(Value::Null, |s| Value::from(category_name(s.category)));
    vec![
        Value::from(url),
        Value::Str(t.project.to_string()),
        Value::from(t.title.as_str()),
        Value::from(t.status.as_str()),
        category,
        t.priority.map_or(Value::Null, Value::Int),
        t.assignee.as_deref().map_or(Value::Null, Value::from),
        Value::Int(t.created_at.as_millis()),
        t.deadline
            .map_or(Value::Null, |d| Value::Int(d.as_millis())),
        Value::Str(t.tags.keys().cloned().collect::<Vec<_>>().join(",")),
    ]
}
