//! The live engine: a long-running dep2 engine over a changing set of documents, with queries
//! added and removed at runtime (design §6.3).

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use dep2_core::engine::{Dep2, Dep2Config, LiveQueries, RelationState, decode_state_row};
use taskr_filter_datalog::{DEFAULT_RELATION, lower};
use taskr_model::{Board, Component, DocUrl, Source as BoardSource, Timestamp};

use crate::facts::Doc;
use crate::program::{PRELUDE, columns, with_inputs};
use crate::rows::{Rows, TASK_COLUMNS, Value, task_row};
use crate::source::{PROVIDER, Shared, TaskrPlugin};
use crate::{Error, parse_filter};

/// How long [`LiveEngine::sync`] waits by default.
pub const DEFAULT_SYNC_TIMEOUT: Duration = Duration::from_secs(30);

/// A change notification: the engine caught up with every change up to `version`, and these
/// queries' results changed since the previous notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub version: u64,
    pub changed: Vec<String>,
}

/// What kind of query an id names.
#[derive(Debug, Clone)]
enum QueryKind {
    /// A lowered filter: rows are tasks, enriched from the documents.
    Filter,
    /// A Datalog program; the text it was added with (inputs added), for column names.
    Program(String),
}

#[derive(Debug)]
struct QueryEntry {
    kind: QueryKind,
    /// Fingerprint of the rows at the last notification.
    fingerprint: u64,
}

type Queries = Arc<Mutex<BTreeMap<String, QueryEntry>>>;
type Subscribers = Arc<Mutex<Vec<Sender<Update>>>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The relations a board registered, so its components can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardQueries {
    /// The query holding the board's own rules, if it has any.
    pub rules: Option<String>,
    /// One entry per component, in order.
    pub components: Vec<ComponentQueries>,
}

/// Where a component's rows are: (query id, relation) for a table, one per lane for a kanban.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentQueries {
    Table(QueryRef),
    Kanban(Vec<QueryRef>),
}

/// A relation of a live query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryRef {
    pub query: String,
    pub relation: String,
}

/// A dep2 engine running on its own threads over a set of taskr documents.
///
/// Documents, `now` and `me` can change while it runs; every change is pushed as fact diffs
/// and the queries update incrementally. Reading results gives what the engine has computed so
/// far; [`LiveEngine::sync`] waits until it reflects every change made before the call.
/// [`LiveEngine::subscribe`] tells you when it has caught up and which queries changed.
///
/// Dropping the engine shuts it down (see [`LiveEngine::shutdown`] to see errors).
pub struct LiveEngine {
    shared: Arc<Shared>,
    live: LiveQueries,
    queries: Queries,
    subscribers: Subscribers,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl std::fmt::Debug for LiveEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveEngine")
            .field("queries", &self.query_ids())
            .field("version", &self.version())
            .finish_non_exhaustive()
    }
}

impl LiveEngine {
    /// Start an engine over `docs`, with the clock at `now` and the caller's identity `me`
    /// (for `assignee:me`; `None` if unknown).
    pub fn start(
        docs: impl IntoIterator<Item = (DocUrl, Doc)>,
        now: Timestamp,
        me: Option<&str>,
    ) -> Result<Self, Error> {
        let shared = Shared::new();
        shared.upsert_many(docs);
        shared.set_now(now.as_millis());
        shared.set_me(me.map(str::to_owned));

        // One dataflow worker: the barrier relies on rows reaching the dataflow in push order
        // (see `source`), and taskr's data is small.
        let mut engine = Dep2::with_config(Dep2Config {
            workers: 1,
            print_updates: false,
            publish: true,
        });
        engine.add_plugin(Box::new(TaskrPlugin(Arc::clone(&shared))));
        engine.add_source(None, PROVIDER, HashMap::new());
        engine
            .load_program_named(PRELUDE, "taskr-prelude.dl")
            .map_err(Error::Engine)?;
        let live = engine
            .live_queries()
            .ok_or_else(|| Error::Engine("dep2 isn't publishing relations".to_owned()))?;
        let shutdown = Arc::new(AtomicBool::new(false));
        shared.link_engine(engine.state(), Arc::clone(&shutdown));

        let queries: Queries = Arc::default();
        let subscribers: Subscribers = Arc::default();
        shared.set_hook(settle_hook(
            Arc::clone(&shared),
            live.clone(),
            Arc::clone(&queries),
            Arc::clone(&subscribers),
        ));

        let thread = {
            let shared = Arc::clone(&shared);
            let shutdown = Arc::clone(&shutdown);
            std::thread::Builder::new()
                .name("taskr-query".to_owned())
                .spawn(move || {
                    let result = engine.run(Arc::clone(&shutdown));
                    shutdown.store(true, Ordering::Relaxed);
                    shared.stopped(result.as_ref().err().cloned());
                    result
                })
                .map_err(|e| Error::Engine(format!("can't start the engine thread: {e}")))?
        };
        Ok(Self {
            shared,
            live,
            queries,
            subscribers,
            shutdown,
            thread: Some(thread),
        })
    }

    // --- Inputs ---------------------------------------------------------------------------

    /// Add or replace a document.
    pub fn upsert(&self, url: DocUrl, doc: impl Into<Doc>) {
        self.shared.upsert(url, doc.into());
    }

    /// Remove a document; its facts are retracted.
    pub fn remove(&self, url: &DocUrl) {
        self.shared.remove(url);
    }

    /// Move the clock (claims expire against it; `due:<now` compares with it).
    pub fn set_now(&self, now: Timestamp) {
        self.shared.set_now(now.as_millis());
    }

    /// Set who `me` is.
    pub fn set_me(&self, me: Option<&str>) {
        self.shared.set_me(me.map(str::to_owned));
    }

    // --- Queries --------------------------------------------------------------------------

    /// Add a Datalog query under `id`. `program` may use taskr's relations without declaring
    /// them (their `.in` declarations are added); it must derive at least one relation.
    pub fn add_query(&self, id: &str, program: &str) -> Result<(), Error> {
        let program = with_inputs(program);
        self.add(id, &program, QueryKind::Program(program.clone()))
    }

    /// Add a filter (shorthand) query under `id`. Read it with [`LiveEngine::tasks`].
    pub fn add_filter(&self, id: &str, filter: &str) -> Result<(), Error> {
        let parsed = parse_filter(filter)?;
        let program = lower(&parsed, DEFAULT_RELATION).program();
        self.add(id, &program, QueryKind::Filter)
    }

    fn add(&self, id: &str, program: &str, kind: QueryKind) -> Result<(), Error> {
        self.live.add(id, program).map_err(Error::Program)?;
        lock(&self.queries).insert(
            id.to_owned(),
            QueryEntry {
                kind,
                fingerprint: 0,
            },
        );
        // The new query's results are complete once the engine settles again.
        self.shared.request_sync();
        Ok(())
    }

    /// Remove a query. Returns whether it existed.
    pub fn remove_query(&self, id: &str) -> bool {
        lock(&self.queries).remove(id);
        self.live.remove(id)
    }

    /// The ids of the queries, sorted.
    pub fn query_ids(&self) -> Vec<String> {
        lock(&self.queries).keys().cloned().collect()
    }

    // --- Results --------------------------------------------------------------------------

    /// Wait until the results reflect every change made before this call (documents, clock,
    /// identity, added queries). Returns the version reached.
    pub fn sync(&self) -> Result<u64, Error> {
        self.sync_timeout(DEFAULT_SYNC_TIMEOUT)
    }

    /// [`LiveEngine::sync`] with a time limit.
    pub fn sync_timeout(&self, timeout: Duration) -> Result<u64, Error> {
        let target = self.shared.request_sync();
        self.shared
            .wait_settled(target, timeout)
            .map_err(Error::Engine)
    }

    /// The version the results are known to reflect: it grows each time the engine catches up
    /// with the changes made so far.
    pub fn version(&self) -> u64 {
        self.shared.settled()
    }

    /// Get an [`Update`] each time the engine catches up with new changes.
    pub fn subscribe(&self) -> Receiver<Update> {
        let (tx, rx) = channel();
        lock(&self.subscribers).push(tx);
        rx
    }

    /// The current rows of `relation` in query `id`.
    pub fn rows(&self, id: &str, relation: &str) -> Result<Rows, Error> {
        let kind = self.kind(id)?;
        let (state, types) = self
            .live
            .state(id)
            .ok_or_else(|| Error::UnknownQuery(id.to_owned()))?;
        let types = types
            .get(relation)
            .ok_or_else(|| Error::UnknownRelation {
                query: id.to_owned(),
                relation: relation.to_owned(),
            })?
            .clone();
        let names = match &kind {
            QueryKind::Filter => Some(vec!["t".to_owned()]),
            QueryKind::Program(src) => columns(src, relation),
        }
        .unwrap_or_else(|| (0..types.len()).map(|i| format!("c{i}")).collect());
        let kinds: Vec<String> = types.iter().map(ToString::to_string).collect();
        let rows = present_rows(&lock(&state), relation)
            .into_iter()
            .map(|raw| {
                let text = decode_state_row(&raw, &types);
                raw.iter()
                    .zip(text)
                    .zip(&kinds)
                    .map(|((&v, text), kind)| decode(v, text, kind))
                    .collect()
            })
            .collect();
        Ok(Rows::new(names, rows))
    }

    /// The tasks a filter query (see [`LiveEngine::add_filter`]) matches, with the columns in
    /// [`TASK_COLUMNS`].
    pub fn tasks(&self, id: &str) -> Result<Rows, Error> {
        let urls = self.rows(id, DEFAULT_RELATION)?;
        let rows = urls
            .values("t")
            .filter_map(Value::as_str)
            .map(|url| {
                let task = self.shared.doc(url);
                let task = match task.as_deref() {
                    Some((_, Doc::Task(t))) => Some(t),
                    _ => None,
                };
                let project = task.and_then(|t| self.shared.doc(&t.project.to_string()));
                let project = match project.as_deref() {
                    Some((_, Doc::Project(p))) => Some(p),
                    _ => None,
                };
                task_row(url, task, project)
            })
            .collect();
        Ok(Rows::new(
            TASK_COLUMNS.iter().map(|c| (*c).to_owned()).collect(),
            rows,
        ))
    }

    fn kind(&self, id: &str) -> Result<QueryKind, Error> {
        lock(&self.queries)
            .get(id)
            .map(|q| q.kind.clone())
            .ok_or_else(|| Error::UnknownQuery(id.to_owned()))
    }

    // --- Boards ---------------------------------------------------------------------------

    /// Register `board` (document `url`) as live queries: its rules as one query, and each
    /// filter source as its own. Query ids start with `board:<url>:`. Replaces an earlier
    /// registration of the same board.
    pub fn add_board(&self, url: &DocUrl, board: &Board) -> Result<BoardQueries, Error> {
        self.remove_board(url);
        let prefix = format!("board:{url}:");
        let result = self.register_board(&prefix, board);
        if result.is_err() {
            self.remove_board(url);
        }
        result
    }

    fn register_board(&self, prefix: &str, board: &Board) -> Result<BoardQueries, Error> {
        let rules = if board.rules.trim().is_empty() {
            None
        } else {
            let id = format!("{prefix}rules");
            self.add_query(&id, &board.rules)?;
            Some(id)
        };
        let source = |source: &BoardSource, at: String| -> Result<QueryRef, Error> {
            match source {
                BoardSource::Filter(filter) => {
                    let id = format!("{prefix}{at}");
                    self.add_filter(&id, filter)?;
                    Ok(QueryRef {
                        query: id,
                        relation: DEFAULT_RELATION.to_owned(),
                    })
                }
                BoardSource::Relation(relation) => {
                    let defined = rules
                        .as_ref()
                        .and_then(|_| columns(&board.rules, relation))
                        .is_some();
                    if !defined {
                        return Err(Error::Board(format!(
                            "component {at} shows relation `{relation}`, which the board's \
                             rules don't declare"
                        )));
                    }
                    Ok(QueryRef {
                        query: rules.clone().unwrap_or_default(),
                        relation: relation.clone(),
                    })
                }
            }
        };
        let components = board
            .components
            .iter()
            .enumerate()
            .map(|(i, component)| match component {
                Component::Table { source: s, .. } => {
                    source(s, format!("{i}")).map(ComponentQueries::Table)
                }
                Component::Kanban { lanes, .. } => lanes
                    .iter()
                    .enumerate()
                    .map(|(j, lane)| source(&lane.source, format!("{i}.{j}")))
                    .collect::<Result<_, _>>()
                    .map(ComponentQueries::Kanban),
            })
            .collect::<Result<_, _>>()?;
        Ok(BoardQueries { rules, components })
    }

    /// Remove a board's queries. Returns whether there were any.
    pub fn remove_board(&self, url: &DocUrl) -> bool {
        let prefix = format!("board:{url}:");
        let ids: Vec<String> = self
            .query_ids()
            .into_iter()
            .filter(|id| id.starts_with(&prefix))
            .collect();
        for id in &ids {
            self.remove_query(id);
        }
        !ids.is_empty()
    }

    // --- Lifecycle ------------------------------------------------------------------------

    /// Stop the engine and wait for its threads. Errors if the engine failed.
    pub fn shutdown(mut self) -> Result<(), Error> {
        self.stop()
    }

    fn stop(&mut self) -> Result<(), Error> {
        self.shutdown.store(true, Ordering::Relaxed);
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(Err(e))) => Err(Error::Engine(e)),
            Some(Err(_)) => Err(Error::Engine("the engine thread panicked".to_owned())),
            _ => Ok(()),
        }
    }
}

impl Drop for LiveEngine {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// The raw rows of `relation` currently present (net count above zero).
fn present_rows(state: &RelationState, relation: &str) -> Vec<Vec<i64>> {
    state
        .get(relation)
        .map(|rows| {
            rows.iter()
                .filter(|(_, count)| **count > 0)
                .map(|(row, _)| row.to_vec())
                .collect()
        })
        .unwrap_or_default()
}

/// dep2's in-band NULL.
const NULL: i64 = i64::MIN;

fn decode(raw: i64, text: String, kind: &str) -> Value {
    if raw == NULL {
        return Value::Null;
    }
    match kind {
        "number" => Value::Int(raw),
        "float" => text.parse().map_or(Value::Str(text), Value::Float),
        _ => Value::Str(text),
    }
}

fn fingerprint(state: &RelationState) -> u64 {
    // Order-independent: a sum of per-row hashes.
    let mut total: u64 = 0;
    for (relation, rows) in state {
        for (row, count) in rows {
            if *count > 0 {
                let mut h = DefaultHasher::new();
                relation.hash(&mut h);
                row.hash(&mut h);
                total = total.wrapping_add(h.finish());
            }
        }
    }
    total
}

/// After each settle: find the queries whose rows changed and tell the subscribers.
fn settle_hook(
    shared: Arc<Shared>,
    live: LiveQueries,
    queries: Queries,
    subscribers: Subscribers,
) -> crate::source::SettleHook {
    Arc::new(move |_seq| {
        let version = shared.settled();
        let mut changed = Vec::new();
        for (id, entry) in lock(&queries).iter_mut() {
            let Some((state, _)) = live.state(id) else {
                continue;
            };
            let fp = fingerprint(&lock(&state));
            if fp != entry.fingerprint {
                entry.fingerprint = fp;
                changed.push(id.clone());
            }
        }
        let update = Update { version, changed };
        lock(&subscribers).retain(|tx| tx.send(update.clone()).is_ok());
    })
}
