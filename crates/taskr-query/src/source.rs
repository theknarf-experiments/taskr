//! The dep2 streaming source that turns taskr documents into facts, and the shared document
//! set it reads from.
//!
//! Units are document URLs, plus three internal units: `@now` and `@me` (the caller's clock
//! and identity) and `@sync` (the barrier). The engine shards units over its parse threads by a
//! stable hash; each thread's [`Worker`] remembers the rows it last pushed for its units and,
//! on `ingest`, pushes the difference to the document's current rows. `poll_changes` returns
//! the units changed since the thread's previous poll.
//!
//! # The barrier
//!
//! dep2 doesn't say when the results reflect a given input. The `@sync` unit provides that:
//! ingesting it waits until every unit changed before the sync was requested has been
//! ingested, then pushes a tick `taskr_sync_tick(n)` and waits for `taskr_synced(n)` (a `max`
//! aggregate, which only emits once tick `n`'s epoch is sealed) to show up in the engine's
//! output; then does that once more. The second tick goes into a later epoch than the first
//! tick's sealed one, and dep2 drives each epoch's work to completion (its probe covers every
//! output, live queries included) before starting the next, so when the second tick shows,
//! every rule has caught up with everything pushed before the first. That needs a single
//! dataflow worker (rows reach the dataflow in the order they were pushed), which is what the
//! engine runs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use dep2_core::engine::RelationState;
use dep2_plugin::reconcile::{CanonRow, CanonValue, Multiset, multiset, reconcile};
use dep2_plugin::{
    ColumnDef, DataSchema, DataType, DataValue, Plugin, PluginContext, Source, StreamOutput,
    StreamingDataProvider, StreamingDataSource, ValueSink,
};
use taskr_filter_datalog::schema::{self, ColumnType, Relation};
use taskr_model::DocUrl;

use crate::facts::{Cell, Doc, facts};

pub(crate) const PROVIDER: &str = "taskr";
pub(crate) const UNIT_NOW: &str = "@now";
pub(crate) const UNIT_ME: &str = "@me";
pub(crate) const UNIT_SYNC: &str = "@sync";
pub(crate) const SYNC_TICK: &str = "taskr_sync_tick";
pub(crate) const SYNCED: &str = "taskr_synced";

/// What a unit currently holds.
#[derive(Debug, Clone)]
enum UnitValue {
    Doc(Arc<(DocUrl, Doc)>),
    /// Removed: ingesting retracts its rows.
    Gone,
    Now,
    Me,
    Sync,
}

#[derive(Debug)]
struct Unit {
    value: UnitValue,
    /// The sequence number of its latest change.
    changed: u64,
    /// A lower bound on its earliest change not yet ingested (its key in `pending`), if any.
    pending_since: Option<u64>,
}

/// Something to call after each settle, with the settled sequence number.
pub(crate) type SettleHook = Arc<dyn Fn(u64) + Send + Sync>;

struct Inner {
    units: HashMap<String, Unit>,
    /// Latest change per unit, by sequence number: what `poll_changes` reads.
    changes: BTreeMap<u64, String>,
    /// Units with changes not ingested yet, by (a lower bound on) the earliest such change:
    /// what the barrier waits for.
    pending: BTreeSet<(u64, String)>,
    seq: u64,
    /// The sequence number when the engine enumerated its seed units.
    seed_seq: u64,
    now: Option<i64>,
    me: Option<String>,
    /// The last barrier tick pushed.
    tick: i64,
    /// Every change up to this sequence number is reflected in the engine's results.
    settled: u64,
    /// Why the engine stopped, if it failed.
    failure: Option<String>,
    hook: Option<SettleHook>,
}

/// The engine's handles the barrier needs.
struct EngineLink {
    state: Arc<Mutex<RelationState>>,
    shutdown: Arc<AtomicBool>,
}

/// The documents an engine reads, shared between the caller and the engine's parse threads.
pub(crate) struct Shared {
    inner: Mutex<Inner>,
    settled: Condvar,
    engine: OnceLock<EngineLink>,
}

/// A lock that survives a panicking holder: the data is plain bookkeeping that stays
/// consistent between statements.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    pub(crate) fn new() -> Arc<Self> {
        let mut inner = Inner {
            units: HashMap::new(),
            changes: BTreeMap::new(),
            pending: BTreeSet::new(),
            seq: 0,
            seed_seq: 0,
            now: None,
            me: None,
            tick: 0,
            settled: 0,
            failure: None,
            hook: None,
        };
        for (unit, value) in [
            (UNIT_NOW, UnitValue::Now),
            (UNIT_ME, UnitValue::Me),
            (UNIT_SYNC, UnitValue::Sync),
        ] {
            inner.set(unit, value);
        }
        Arc::new(Self {
            inner: Mutex::new(inner),
            settled: Condvar::new(),
            engine: OnceLock::new(),
        })
    }

    pub(crate) fn link_engine(&self, state: Arc<Mutex<RelationState>>, shutdown: Arc<AtomicBool>) {
        let _ = self.engine.set(EngineLink { state, shutdown });
    }

    pub(crate) fn set_hook(&self, hook: SettleHook) {
        lock(&self.inner).hook = Some(hook);
    }

    /// Insert or replace a document. Returns the change's sequence number.
    pub(crate) fn upsert(&self, url: DocUrl, doc: Doc) -> u64 {
        let mut inner = lock(&self.inner);
        inner.set(&url.to_string(), UnitValue::Doc(Arc::new((url, doc))));
        inner.request_sync()
    }

    pub(crate) fn upsert_many(&self, docs: impl IntoIterator<Item = (DocUrl, Doc)>) -> u64 {
        let mut inner = lock(&self.inner);
        for (url, doc) in docs {
            inner.set(&url.to_string(), UnitValue::Doc(Arc::new((url, doc))));
        }
        inner.request_sync()
    }

    /// Remove a document (a no-op if absent). Returns the change's sequence number.
    pub(crate) fn remove(&self, url: &DocUrl) -> u64 {
        let mut inner = lock(&self.inner);
        let key = url.to_string();
        if matches!(inner.units.get(&key), Some(u) if matches!(u.value, UnitValue::Doc(_))) {
            inner.set(&key, UnitValue::Gone);
        }
        inner.request_sync()
    }

    pub(crate) fn set_now(&self, now: i64) -> u64 {
        let mut inner = lock(&self.inner);
        if inner.now != Some(now) {
            inner.now = Some(now);
            inner.set(UNIT_NOW, UnitValue::Now);
        }
        inner.request_sync()
    }

    pub(crate) fn set_me(&self, me: Option<String>) -> u64 {
        let mut inner = lock(&self.inner);
        if inner.me != me {
            inner.me = me;
            inner.set(UNIT_ME, UnitValue::Me);
        }
        inner.request_sync()
    }

    /// Ask for a barrier; returns the sequence number to wait for.
    pub(crate) fn request_sync(&self) -> u64 {
        lock(&self.inner).request_sync()
    }

    /// The document at `url`, if present.
    pub(crate) fn doc(&self, url: &str) -> Option<Arc<(DocUrl, Doc)>> {
        match &lock(&self.inner).units.get(url)?.value {
            UnitValue::Doc(d) => Some(Arc::clone(d)),
            _ => None,
        }
    }

    pub(crate) fn settled(&self) -> u64 {
        lock(&self.inner).settled
    }

    /// Mark the engine as stopped (with the reason, if it failed) and wake every waiter.
    pub(crate) fn stopped(&self, failure: Option<String>) {
        let mut inner = lock(&self.inner);
        inner.failure = Some(failure.unwrap_or_else(|| "the engine was shut down".to_owned()));
        drop(inner);
        self.settled.notify_all();
    }

    /// Wait until every change up to `seq` is reflected in the results. Errors if the engine
    /// stopped or `timeout` passed.
    pub(crate) fn wait_settled(&self, seq: u64, timeout: Duration) -> Result<u64, String> {
        let deadline = Instant::now() + timeout;
        let mut inner = lock(&self.inner);
        loop {
            if inner.settled >= seq {
                return Ok(inner.settled);
            }
            if let Some(failure) = &inner.failure {
                return Err(failure.clone());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("the engine didn't catch up within {timeout:?}"));
            }
            inner = self
                .settled
                .wait_timeout(inner, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// A unit's current rows and the change they reflect.
    fn snapshot(&self, unit: &str) -> (u64, Vec<(&'static str, CanonRow)>) {
        let (version, value, now, me) = {
            let inner = lock(&self.inner);
            let Some(entry) = inner.units.get(unit) else {
                return (0, Vec::new());
            };
            (
                entry.changed,
                entry.value.clone(),
                inner.now,
                inner.me.clone(),
            )
        };
        let rows = match value {
            UnitValue::Doc(doc) => facts(&doc.0, &doc.1)
                .into_iter()
                .map(|f| {
                    let row = f
                        .cells
                        .into_iter()
                        .map(|c| match c {
                            Cell::Str(s) => CanonValue::str(s),
                            Cell::Int(n) => CanonValue::Int(n),
                        })
                        .collect();
                    (f.relation, row)
                })
                .collect(),
            UnitValue::Now => now
                .map(|n| (schema::NOW.name, vec![CanonValue::Int(n)]))
                .into_iter()
                .collect(),
            UnitValue::Me => me
                .map(|m| (schema::ME.name, vec![CanonValue::str(m)]))
                .into_iter()
                .collect(),
            UnitValue::Gone | UnitValue::Sync => Vec::new(),
        };
        (version, rows)
    }

    /// Record that `unit` was ingested as of its change `version`.
    fn mark_ingested(&self, unit: &str, version: u64) {
        lock(&self.inner).ingested(unit, version);
    }

    fn shutting_down(&self) -> bool {
        self.engine
            .get()
            .is_some_and(|e| e.shutdown.load(Ordering::Relaxed))
    }

    /// The barrier (see the module docs). Runs on the parse thread that owns `@sync`, which
    /// has polled every change up to `polled`: those are what this barrier covers. (Waiting for
    /// later ones could deadlock, if one belongs to this very thread; a later sync request is
    /// a later change of `@sync`, which the next poll returns.)
    fn barrier(&self, sink: &mut dyn ValueSink, polled: u64) {
        let Some(engine) = self.engine.get() else {
            return;
        };
        let target = polled;
        // Every change requested before this sync must have reached the dataflow.
        loop {
            if self.shutting_down() {
                return;
            }
            // (`@sync` itself is pending too, possibly since an earlier request.)
            let caught_up = lock(&self.inner)
                .pending
                .iter()
                .find(|(_, unit)| unit != UNIT_SYNC)
                .is_none_or(|(since, _)| *since > target);
            if caught_up {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..2 {
            let (old, tick) = {
                let mut inner = lock(&self.inner);
                let old = inner.tick;
                inner.tick += 1;
                (old, inner.tick)
            };
            if old > 0 {
                sink.push(SYNC_TICK, &[DataValue::Integer(old)], -1);
            }
            sink.push(SYNC_TICK, &[DataValue::Integer(tick)], 1);
            loop {
                if self.shutting_down() {
                    return;
                }
                let reached = lock(&engine.state).get(SYNCED).is_some_and(|rows| {
                    rows.iter()
                        .any(|(row, count)| *count > 0 && row.first().is_some_and(|n| *n >= tick))
                });
                if reached {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let hook = {
            let mut inner = lock(&self.inner);
            inner.settled = inner.settled.max(target);
            inner.ingested(UNIT_SYNC, target);
            inner.hook.clone()
        };
        self.settled.notify_all();
        if let Some(hook) = hook {
            hook(target);
        }
    }
}

impl Inner {
    fn set(&mut self, unit: &str, value: UnitValue) -> u64 {
        self.seq += 1;
        let seq = self.seq;
        let old = self.units.get(unit).map(|u| (u.changed, u.pending_since));
        // A unit already waiting to be ingested keeps its earlier place in `pending`.
        let pending_since = match old {
            Some((changed, since)) => {
                self.changes.remove(&changed);
                since
            }
            None => None,
        }
        .unwrap_or_else(|| {
            self.pending.insert((seq, unit.to_owned()));
            seq
        });
        self.units.insert(
            unit.to_owned(),
            Unit {
                value,
                changed: seq,
                pending_since: Some(pending_since),
            },
        );
        self.changes.insert(seq, unit.to_owned());
        seq
    }

    /// `unit` was ingested as of its change `version`: changes up to it are in the dataflow.
    fn ingested(&mut self, unit: &str, version: u64) {
        let Some(entry) = self.units.get_mut(unit) else {
            return;
        };
        let Some(since) = entry.pending_since else {
            return;
        };
        self.pending.remove(&(since, unit.to_owned()));
        if entry.changed <= version {
            entry.pending_since = None;
        } else {
            // Changed again after the snapshot: what's left starts after `version`.
            entry.pending_since = Some(version + 1);
            self.pending.insert((version + 1, unit.to_owned()));
        }
    }

    fn request_sync(&mut self) -> u64 {
        self.set(UNIT_SYNC, UnitValue::Sync)
    }
}

fn data_type(ty: ColumnType) -> DataType {
    match ty {
        ColumnType::String => DataType::String,
        ColumnType::Number => DataType::Integer,
    }
}

fn output(relation: &Relation) -> StreamOutput {
    StreamOutput {
        relation: relation.name.to_owned(),
        schema: DataSchema {
            columns: relation
                .columns
                .iter()
                .map(|(name, ty)| ColumnDef {
                    name: (*name).to_owned(),
                    data_type: data_type(*ty),
                })
                .collect(),
        },
    }
}

/// The plugin that registers the `taskr` streaming provider for one engine's documents.
pub(crate) struct TaskrPlugin(pub(crate) Arc<Shared>);

impl Plugin for TaskrPlugin {
    fn name(&self) -> &str {
        PROVIDER
    }

    fn setup(&self, ctx: &mut PluginContext) {
        ctx.register(PROVIDER);
        ctx.register_streaming_data_provider(Box::new(TaskrSource(Arc::clone(&self.0))));
    }
}

/// The source (and its provider: the configuration is the shared document set).
#[derive(Clone)]
struct TaskrSource(Arc<Shared>);

impl StreamingDataProvider for TaskrSource {
    fn name(&self) -> &str {
        PROVIDER
    }

    fn open_stream(
        &self,
        _config: &HashMap<String, String>,
    ) -> Result<Box<dyn StreamingDataSource>, String> {
        Ok(Box::new(self.clone()))
    }
}

impl StreamingDataSource for TaskrSource {
    fn outputs(&self) -> Vec<StreamOutput> {
        let tick = Relation {
            name: SYNC_TICK,
            columns: &[("n", ColumnType::Number)],
        };
        schema::BASE
            .iter()
            .chain(std::iter::once(&tick))
            .map(output)
            .collect()
    }

    fn seed_units(&self) -> Vec<String> {
        let mut inner = lock(&self.0.inner);
        inner.seed_seq = inner.seq;
        // In change order, so `@sync` (always the latest change) comes last.
        inner.changes.values().cloned().collect()
    }

    fn open(&self) -> Box<dyn Source> {
        let cursor = lock(&self.0.inner).seed_seq;
        Box::new(Worker {
            shared: Arc::clone(&self.0),
            cursor,
            pushed: HashMap::new(),
        })
    }
}

/// One parse thread's half of the source.
struct Worker {
    shared: Arc<Shared>,
    /// The last change sequence number this worker has polled.
    cursor: u64,
    /// The rows last pushed per unit, by relation.
    pushed: HashMap<String, HashMap<&'static str, Multiset>>,
}

impl Source for Worker {
    fn ingest(&mut self, unit: &str, sink: &mut dyn ValueSink) {
        if unit == UNIT_SYNC {
            self.shared.barrier(sink, self.cursor);
            return;
        }
        let (version, rows) = self.shared.snapshot(unit);
        let mut grouped: HashMap<&'static str, Vec<CanonRow>> = HashMap::new();
        for (relation, row) in rows {
            grouped.entry(relation).or_default().push(row);
        }
        let new: HashMap<&'static str, Multiset> = grouped
            .into_iter()
            .map(|(relation, rows)| (relation, multiset(rows)))
            .collect();
        let old = self.pushed.remove(unit).unwrap_or_default();
        let empty = Multiset::new();
        let relations: BTreeSet<&'static str> = old.keys().chain(new.keys()).copied().collect();
        for relation in relations {
            reconcile(
                sink,
                relation,
                old.get(relation).unwrap_or(&empty),
                new.get(relation).unwrap_or(&empty),
            );
        }
        if !new.is_empty() {
            self.pushed.insert(unit.to_owned(), new);
        }
        self.shared.mark_ingested(unit, version);
    }

    fn poll_changes(&mut self) -> Vec<String> {
        let inner = lock(&self.shared.inner);
        let mut seen = HashSet::new();
        let mut units: Vec<String> = inner
            .changes
            .range(self.cursor + 1..)
            .map(|(_, unit)| unit.clone())
            .filter(|u| seen.insert(u.clone()))
            .collect();
        self.cursor = inner.seq;
        // The barrier goes last, after this worker's other units.
        if let Some(at) = units.iter().position(|u| u == UNIT_SYNC) {
            let sync = units.remove(at);
            units.push(sync);
        }
        units
    }
}
