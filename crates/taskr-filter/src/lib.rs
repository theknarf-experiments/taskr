//! taskr's filter shorthand: the quick way to select tasks from the CLI, from agents and in board
//! lanes (design §6.2).
//!
//! ```text
//! status:todo,doing tag:backend assignee:me -tag:blocked ready:true priority:>5 due:<2027-01-01 "free text"
//! ```
//!
//! This crate parses the shorthand into a typed [`Filter`] (every part keeps its byte span) and
//! renders errors as [ariadne] reports. It knows nothing about Datalog or the engine: lowering
//! to Datalog lives in `taskr-filter-datalog`, evaluation in `taskr-query`.
//!
//! # Grammar
//!
//! ```text
//! filter := term*                          (separated by whitespace)
//! term   := ["-"] (key ":" value ("," value)* | text)
//! key    := [A-Za-z_][A-Za-z0-9_-]*
//! value  := quoted | [^ \t\r\n,"]+
//! text   := quoted | [^ \t\r\n"]+          (a bare word that isn't `key:…`)
//! quoted := '"' (char | '\"' | '\\')* '"'
//! ```
//!
//! # Meaning
//!
//! - Terms are **AND**ed. A comma list inside one term is an **OR**: `status:todo,doing`.
//! - A leading `-` **negates** the whole term: `-tag:a,b` is "has neither tag `a` nor `b`",
//!   `-"wip"` is "the text doesn't contain `wip`".
//! - **Free text** (bare words or `"quoted phrases"`) matches when the title or the
//!   description contains it, ignoring case. Several words must all match.
//! - **The empty filter matches every task**, done and cancelled ones included. Callers that
//!   want a default (the CLI lists open tasks) apply [`DEFAULT_LIST_FILTER`] themselves.
//! - **Unknown keys are errors** (with a suggestion), so a typo never silently matches all.
//! - Repeating a key ANDs the terms: `tag:a tag:b` needs both tags.
//!
//! The keys ([`Key`]) and their values:
//!
//! | key | values | matches |
//! |---|---|---|
//! | `status` | status ids | the task's status (ids are lowercased) |
//! | `category` | `todo` `active` `done` `cancelled` | the category of the task's status |
//! | `tag` | tags | has the tag (lowercased, as the model stores tags) |
//! | `assignee` | `me`, `none`, a name | assigned to the caller, to nobody, to that name |
//! | `claimed_by` | `me`, a name | holds a live (unexpired) claim |
//! | `project` | project keys (`TSK`) | belongs to the project with that key |
//! | `priority` | `[op]N`, `none` | compares the priority; `none` = no priority |
//! | `due` | `[op]time`, `none` | compares the deadline; `none` = no deadline |
//! | `created` | `[op]time` | compares the creation time |
//! | `ready` `blocked` `claimed` `open` `done` | `true`/`false` (`yes`/`no`) | the standard rules |
//!
//! `op` is one of `<` `<=` `>` `>=` `=` (none means `=`). A *time* is a UTC date `2027-01-15`
//! (which stands for the whole day: `due:2027-01-15` is "due that day", `due:<=2027-01-15` "by
//! the end of that day"), a UTC instant `2027-01-15T09:30[:00][Z]`, or relative to the caller's
//! clock: `now`, `now+3d`, `now-12h` (units `m` `h` `d` `w`), or `today` (the current UTC day).
//! Nothing reads the system clock: "now" is the time the evaluator is given.

mod parse;
mod report;
mod time;

use std::fmt;
use std::ops::Range;

pub use parse::parse;
pub use report::{render, render_color};

/// A byte range in the filter source.
pub type Span = Range<usize>;

/// What the CLI's `list` uses when no filter is given: tasks that are neither done nor
/// cancelled. [`parse`] itself treats an empty filter as "every task".
pub const DEFAULT_LIST_FILTER: &str = "open:true";

/// A value and where it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spanned<T> {
    pub value: T,
    pub span: Span,
}

/// A parsed filter: the conjunction of its terms. No terms means every task.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    pub terms: Vec<Term>,
}

/// One term of a filter. The task must satisfy it (or, when `negated`, must not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    pub negated: bool,
    pub predicate: Predicate,
    /// The whole term, `-` included.
    pub span: Span,
}

/// What a term tests. Each list is an OR: the predicate holds if any element does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Predicate {
    /// `status:` the status id, lowercased.
    Status(Vec<Spanned<String>>),
    /// `category:` the category of the task's status.
    Category(Vec<Spanned<Category>>),
    /// `tag:` lowercased tags.
    Tag(Vec<Spanned<String>>),
    /// `assignee:`
    Assignee(Vec<Spanned<Who>>),
    /// `claimed_by:` who holds a live claim. Never [`Who::Nobody`] (that is `claimed:false`).
    ClaimedBy(Vec<Spanned<Who>>),
    /// `project:` project keys, as written.
    Project(Vec<Spanned<String>>),
    /// `priority:`
    Priority(Vec<Spanned<Compare<i64>>>),
    /// `due:` the deadline.
    Due(Vec<Spanned<Compare<Time>>>),
    /// `created:` never unset, so never [`Compare::Unset`].
    Created(Vec<Spanned<Compare<Time>>>),
    /// `ready:`, `blocked:`, … with their wanted truth values.
    Flag(Flag, Vec<Spanned<bool>>),
    /// Free text: title or description contains it, ignoring case.
    Text(Spanned<String>),
}

/// A status category, as in the model's `StatusCategory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    Todo,
    Active,
    Done,
    Cancelled,
}

impl Category {
    pub const ALL: [Category; 4] = [Self::Todo, Self::Active, Self::Done, Self::Cancelled];

    /// The lowercase name documents store.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Active => "active",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A person or agent named in a filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Who {
    /// `me`: the caller's identity, supplied at evaluation time.
    Me,
    /// `none`: nobody (for `assignee:`).
    Nobody,
    /// Anybody else, by display name (case-sensitive).
    Name(String),
}

/// The boolean keys, each backed by a standard rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Flag {
    /// Open, not blocked, not claimed.
    Ready,
    /// Some dependency isn't done.
    Blocked,
    /// Holds a live claim.
    Claimed,
    /// Category `todo` or `active`.
    Open,
    /// Category `done` or `cancelled`.
    Done,
}

impl Flag {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Blocked => "blocked",
            Self::Claimed => "claimed",
            Self::Open => "open",
            Self::Done => "done",
        }
    }
}

/// A comparison against a value, or a test for "not set".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compare<T> {
    /// `none`: the field is not set.
    Unset,
    /// `op value`.
    Op(Op, T),
}

/// A comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Eq => "=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        })
    }
}

/// A point or a period in time, in milliseconds since the Unix epoch (UTC).
///
/// A time covers `[start, start + width)`: a date is a whole day, an instant one millisecond.
/// So `= t` means "within it", `< t` "before it starts", `<= t` "before it ends", `> t` "after
/// it ends" and `>= t` "from its start on". [`Time::bounds`] spells that out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Time {
    pub base: TimeBase,
    /// Added to the base (milliseconds).
    pub offset: i64,
    /// The length of the period (milliseconds): a day for dates and `today`, 1 for instants.
    pub width: i64,
}

/// What a [`Time`] counts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeBase {
    /// The Unix epoch: an absolute time.
    Epoch,
    /// The evaluator's `now`.
    Now,
    /// The start of the evaluator's current UTC day (`now - now % day`).
    Today,
}

/// One day in milliseconds.
pub const DAY_MS: i64 = 86_400_000;

impl Time {
    /// The time's start, given the evaluator's clock.
    pub fn start(&self, now: i64) -> i64 {
        let base = match self.base {
            TimeBase::Epoch => 0,
            TimeBase::Now => now,
            TimeBase::Today => now - now.rem_euclid(DAY_MS),
        };
        base.saturating_add(self.offset)
    }

    /// The half-open range of values `x` for which `x op self` holds: `(lower, upper)` with
    /// `lower <= x < upper`, either side open when `None`.
    pub fn bounds(&self, op: Op, now: i64) -> (Option<i64>, Option<i64>) {
        let start = self.start(now);
        let end = start.saturating_add(self.width);
        match op {
            Op::Eq => (Some(start), Some(end)),
            Op::Lt => (None, Some(start)),
            Op::Le => (None, Some(end)),
            Op::Gt => (Some(end), None),
            Op::Ge => (Some(start), None),
        }
    }
}

/// The keys a filter term may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    Status,
    Category,
    Tag,
    Assignee,
    ClaimedBy,
    Project,
    Priority,
    Due,
    Created,
    Flag(Flag),
}

impl Key {
    pub const ALL: [Key; 14] = [
        Self::Status,
        Self::Category,
        Self::Tag,
        Self::Assignee,
        Self::ClaimedBy,
        Self::Project,
        Self::Priority,
        Self::Due,
        Self::Created,
        Self::Flag(Flag::Ready),
        Self::Flag(Flag::Blocked),
        Self::Flag(Flag::Claimed),
        Self::Flag(Flag::Open),
        Self::Flag(Flag::Done),
    ];

    /// The key as written in filters.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Category => "category",
            Self::Tag => "tag",
            Self::Assignee => "assignee",
            Self::ClaimedBy => "claimed_by",
            Self::Project => "project",
            Self::Priority => "priority",
            Self::Due => "due",
            Self::Created => "created",
            Self::Flag(flag) => flag.as_str(),
        }
    }

    /// The key named `name` (exactly; keys are lowercase).
    pub fn from_name(name: &str) -> Option<Key> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }
}

/// A problem with a filter, pointing at the text responsible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// The offending text (byte range; empty at the end of the input).
    pub span: Span,
    /// What is wrong, as a sentence.
    pub message: String,
    /// A short note shown under the offending text.
    pub label: String,
    /// How to fix it, when there's something useful to say.
    pub help: Option<String>,
}

impl ParseError {
    pub(crate) fn new(span: Span, message: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
            label: label.into(),
            help: None,
        }
    }

    pub(crate) fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (at {}..{})",
            self.message, self.span.start, self.span.end
        )?;
        if let Some(help) = &self.help {
            write!(f, "; {help}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ParseError {}
