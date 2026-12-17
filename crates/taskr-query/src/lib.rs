//! taskr's query layer (design §6): documents become facts in **dep2**, an incremental Datalog
//! engine (FlowLog on differential dataflow); standard rules derive `ready`, `blocked` and
//! friends; filters (`status:todo tag:backend ready:true`) compile to Datalog; and a live
//! engine keeps every query (and every board) up to date as documents change.
//!
//! # Relations
//!
//! Every project, task and board document contributes facts ([`facts::facts`]); the caller
//! supplies `now` and `me`. The schema, defined once in [`taskr_filter_datalog::schema`]:
//!
//! ```text
//! project(p, name, key)                    status_def(p, status, name, category, ord)
//! task(t, p, title, status, created)       board(b, p, name)
//! priority(t, n)      assignee(t, who)     deadline(t, ms)      desc(t, text)
//! tag(t, tag)         depends_on(t, d)     claim(t, by, until)  link(t, kind, ref)
//! external(t, ext, key, state)             meta(t, k, v)
//! now(ms)             me(name)
//! ```
//!
//! Ids are `automerge:` URLs; times are milliseconds since the Unix epoch; `ord` is the status's
//! position in the workflow. **Unset optional fields have no row** (rather than a NULL), so
//! "no priority" is `!priority(T, _)` and comparisons never meet a NULL. That also keeps every
//! relation narrow: dep2 switches to a different row layout above 7 columns, and a live query
//! must use the same layout as the program it attaches to. `external.key` is `""` until the
//! external item exists; `desc` has no row for an empty description.
//!
//! # Standard rules
//!
//! [`PRELUDE`] (a `.dl` file shipped with the crate) defines, all served to queries:
//!
//! - `category_of(t, c)`: the category of the task's status (none if the workflow lacks it);
//! - `done(t)`: category `done` **or `cancelled`** (a cancelled dependency blocks nothing);
//! - `open(t)`: a task that isn't done (unknown statuses count as open);
//! - `blocked(t)`: some dependency isn't done, **a dependency we don't have counts as not
//!   done**;
//! - `claimed(t)`: a claim with `until > now`;
//! - `ready(t)`: open, not blocked, not claimed;
//! - `blocks(d, t)`: `t` depends on unfinished `d`; `blocked_by(t, d)`: its transitive closure.
//!
//! # Engines
//!
//! - [`LiveEngine`]: a long-lived engine (its own threads); add and remove queries, filters
//!   and boards at runtime, upsert/remove documents and move the clock while it runs, read
//!   results, [`LiveEngine::sync`] to wait for consistency, [`LiveEngine::subscribe`] for
//!   change notifications.
//! - [`query_once`]: start an engine, run one query, shut it down.
//! - [`eval`]: a direct Rust evaluator for filters, with the same semantics as the engine
//!   (cross-tested), for one-shot CLI listing without the engine's startup cost.

pub mod eval;
pub mod facts;
mod live;
mod program;
mod rows;
mod source;

pub use facts::{Cell, Doc, Fact};
pub use live::{
    BoardQueries, ComponentQueries, DEFAULT_SYNC_TIMEOUT, LiveEngine, QueryRef, Update,
};
pub use program::{PRELUDE, columns, with_inputs};
pub use rows::{Rows, TASK_COLUMNS, Value};
pub use taskr_filter::{DEFAULT_LIST_FILTER, Filter, ParseError};

use taskr_model::{DocUrl, Timestamp};

/// What can go wrong querying.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The filter doesn't parse. `report` is the rendered (plain-text) report.
    #[error("invalid filter\n{report}")]
    Filter {
        errors: Vec<ParseError>,
        report: String,
    },
    /// dep2 rejected a Datalog program; the message is its report.
    #[error("invalid query:\n{0}")]
    Program(String),
    #[error("no query `{0}`")]
    UnknownQuery(String),
    #[error("query `{query}` has no relation `{relation}`")]
    UnknownRelation { query: String, relation: String },
    #[error("invalid board: {0}")]
    Board(String),
    /// The engine failed, stopped, or didn't catch up in time.
    #[error("query engine: {0}")]
    Engine(String),
}

/// Parse a filter, rendering any errors into [`Error::Filter`].
pub fn parse_filter(filter: &str) -> Result<Filter, Error> {
    taskr_filter::parse(filter).map_err(|errors| Error::Filter {
        report: taskr_filter::render(filter, &errors),
        errors,
    })
}

/// The Datalog a filter compiles to (what `taskr list --explain` prints).
pub fn explain(filter: &str) -> Result<String, Error> {
    Ok(taskr_filter_datalog::explain(&parse_filter(filter)?))
}

/// A one-shot query.
#[derive(Debug, Clone, Copy)]
pub enum Query<'a> {
    /// Filter shorthand; the rows are tasks, with [`TASK_COLUMNS`].
    Filter(&'a str),
    /// A Datalog program (taskr's relations need no declarations) and the relation to read.
    Program { source: &'a str, relation: &'a str },
}

/// Run one query over `docs` on a fresh engine, then shut it down.
pub fn query_once(
    docs: impl IntoIterator<Item = (DocUrl, Doc)>,
    now: Timestamp,
    me: Option<&str>,
    query: Query<'_>,
) -> Result<Rows, Error> {
    let engine = LiveEngine::start(docs, now, me)?;
    const ID: &str = "query";
    match query {
        Query::Filter(filter) => engine.add_filter(ID, filter)?,
        Query::Program { source, .. } => engine.add_query(ID, source)?,
    }
    engine.sync()?;
    let rows = match query {
        Query::Filter(_) => engine.tasks(ID)?,
        Query::Program { relation, .. } => engine.rows(ID, relation)?,
    };
    engine.shutdown()?;
    Ok(rows)
}
