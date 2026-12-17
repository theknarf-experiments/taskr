//! The TUI's link to the documents: the project's tasks and boards in a live taskr-query
//! engine, kept current from the repo's change events, and the edits the keys ask for.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use taskr_filter::{Category, Predicate};
use taskr_model::{
    Board, Component, DocUrl, Lane, Project, Source, StatusCategory, Task, Timestamp,
};
use taskr_query::{BoardQueries, ComponentQueries, Doc, LiveEngine, QueryRef, Update, Value};
use taskr_sync::{Repo, RepoEvent};

use super::app::TaskEdit;
use super::view::{BoardChoice, BoardView, Card, ComponentView, LANE_ORDER, LaneView, sort_cards};
use crate::context::ProjectCtx;
use crate::error::{CliError, Result};
use crate::output::{Style, TaskDetail, paint};

/// How long `c` claims a task for (as `taskr claim` without `--for`).
pub const CLAIM_LEASE: Duration = Duration::from_secs(30 * 60);
/// How long pushing an edit to `taskr serve` may take.
const PUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// The board being shown, as registered with the engine.
#[derive(Debug)]
struct Shown {
    /// The key it is registered under: the board's URL, or the project's for the built-in one.
    key: DocUrl,
    board: Board,
    queries: BoardQueries,
}

/// What a repo event changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Changed {
    Nothing,
    /// Documents changed: results follow through the engine.
    Docs,
    /// The project's list of boards changed.
    Boards,
    /// The board shown changed (and was registered again).
    Board,
    /// Lost the connection to `taskr serve`.
    Disconnected,
}

/// The engine over the project's documents.
pub struct Live {
    pub repo: Arc<Repo>,
    pub pc: ProjectCtx,
    pub actor: String,
    /// Edits are pushed to `taskr serve` (the repo is its sync peer).
    pub peer: bool,
    engine: LiveEngine,
    /// Tasks and boards of the project, as last loaded.
    docs: BTreeMap<DocUrl, Doc>,
    shown: Option<Shown>,
    pub updates: Receiver<Update>,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live")
            .field("project", &self.pc.url)
            .field("docs", &self.docs.len())
            .finish_non_exhaustive()
    }
}

impl Live {
    /// Loads the project's tasks and boards and starts the engine over them.
    pub fn open(repo: Arc<Repo>, pc: ProjectCtx, actor: String, peer: bool) -> Result<Self> {
        let mut docs = BTreeMap::new();
        for &url in pc.project.tasks.keys() {
            if let Some(task) = repo.get::<Task>(url)? {
                docs.insert(url, Doc::Task(task));
            }
        }
        for &url in pc.project.boards.keys() {
            if let Ok(Some(board)) = repo.get::<Board>(url) {
                docs.insert(url, Doc::Board(board));
            }
        }
        let all = docs
            .iter()
            .map(|(u, d)| (*u, d.clone()))
            .chain([(pc.url, Doc::Project(pc.project.clone()))]);
        let engine =
            LiveEngine::start(all, Timestamp::now(), Some(actor.as_str())).map_err(engine_err)?;
        let updates = engine.subscribe();
        Ok(Self {
            repo,
            pc,
            actor,
            peer,
            engine,
            docs,
            shown: None,
            updates,
        })
    }

    /// The project's boards by name, or the built-in workflow board when it has none.
    pub fn boards(&self) -> Vec<BoardChoice> {
        let mut boards: Vec<BoardChoice> = self
            .pc
            .project
            .boards
            .iter()
            .map(|(url, b)| BoardChoice {
                url: Some(*url),
                name: b.name.clone(),
            })
            .collect();
        boards.sort_by_key(|b| b.name.to_lowercase());
        if boards.is_empty() {
            boards.push(BoardChoice {
                url: None,
                name: "Workflow".to_owned(),
            });
        }
        boards
    }

    /// The workflow's status ids.
    pub fn statuses(&self) -> Vec<String> {
        self.pc
            .project
            .workflow
            .iter()
            .map(|s| s.id.clone())
            .collect()
    }

    /// Shows `choice`: registers its components with the engine and waits for their results.
    pub fn select(&mut self, choice: &BoardChoice) -> Result<BoardView> {
        let board = match choice.url {
            Some(url) => match self.docs.get(&url) {
                Some(Doc::Board(b)) => b.clone(),
                _ => self.repo.get::<Board>(url)?.ok_or_else(|| {
                    CliError::user(
                        "not_found",
                        format!("board {url} is not in the local store"),
                    )
                })?,
            },
            None => Board::new(self.pc.url, choice.name.clone()),
        };
        self.show(choice.url.unwrap_or(self.pc.url), board)?;
        self.engine.sync().map_err(engine_err)?;
        Ok(self.snapshot())
    }

    fn show(&mut self, key: DocUrl, mut board: Board) -> Result<()> {
        if let Some(old) = self.shown.take() {
            self.engine.remove_board(&old.key);
        }
        // A board without components (`taskr board new` makes them) shows the workflow.
        if board.components.is_empty() {
            board.components.push(workflow_kanban(&self.pc.project));
        }
        let queries = self.engine.add_board(&key, &board).map_err(engine_err)?;
        self.shown = Some(Shown {
            key,
            board,
            queries,
        });
        Ok(())
    }

    /// The shown board's components with their current results.
    pub fn snapshot(&self) -> BoardView {
        let Some(shown) = &self.shown else {
            return BoardView::default();
        };
        let components = shown
            .board
            .components
            .iter()
            .zip(&shown.queries.components)
            .map(|(component, queries)| match (component, queries) {
                (Component::Kanban { lanes, card_fields }, ComponentQueries::Kanban(refs)) => {
                    let lanes: Result<Vec<LaneView>> = lanes
                        .iter()
                        .zip(refs)
                        .map(|(lane, r)| {
                            let mut cards = self.cards(r)?;
                            sort_cards(&mut cards, &[LANE_ORDER.to_owned()]);
                            Ok(LaneView {
                                title: lane.title.clone(),
                                cards,
                                drop: lane_drop(lane, &self.pc.project),
                            })
                        })
                        .collect();
                    match lanes {
                        Ok(lanes) => ComponentView::Kanban {
                            lanes,
                            card_fields: card_fields.clone(),
                        },
                        Err(e) => ComponentView::Error(e.message),
                    }
                }
                (
                    Component::Table {
                        source,
                        columns,
                        sort,
                        limit,
                    },
                    ComponentQueries::Table(r),
                ) => match self.cards(r) {
                    Ok(rows) => ComponentView::Table {
                        title: source_str(source),
                        columns: if columns.is_empty() {
                            ["id", "title", "status", "assignee"]
                                .map(str::to_owned)
                                .to_vec()
                        } else {
                            columns.clone()
                        },
                        rows,
                        sort: sort.clone(),
                        limit: *limit,
                    },
                    Err(e) => ComponentView::Error(e.message),
                },
                _ => ComponentView::Error("the engine registered another component".to_owned()),
            })
            .collect();
        BoardView {
            name: shown.board.name.clone(),
            components,
        }
    }

    /// The tasks a component's relation holds, as cards. The task is the row's `t` column, else
    /// its first column naming one of the project's tasks; other columns go into
    /// [`Card::extra`].
    fn cards(&self, r: &QueryRef) -> Result<Vec<Card>> {
        let rows = self
            .engine
            .rows(&r.query, &r.relation)
            .map_err(engine_err)?;
        let task_url = |v: &Value| {
            v.as_str()
                .and_then(|s| s.parse::<DocUrl>().ok())
                .filter(|u| matches!(self.docs.get(u), Some(Doc::Task(_))))
        };
        let column = rows.column("t").or_else(|| {
            (0..rows.columns.len()).find(|&i| {
                rows.rows
                    .iter()
                    .any(|row| row.get(i).and_then(task_url).is_some())
            })
        });
        let Some(column) = column else {
            return Ok(Vec::new());
        };
        let now = Timestamp::now();
        let mut seen = BTreeSet::new();
        let mut cards = Vec::new();
        for row in &rows.rows {
            let Some(url) = row.get(column).and_then(task_url) else {
                continue;
            };
            if !seen.insert(url) {
                continue;
            }
            let Some(Doc::Task(task)) = self.docs.get(&url) else {
                continue;
            };
            let extra = rows
                .columns
                .iter()
                .zip(row)
                .enumerate()
                .filter(|(i, _)| *i != column)
                .map(|(_, (name, v))| (name.clone(), v.to_string()))
                .collect();
            cards.push(self.card(url, task, now, extra));
        }
        Ok(cards)
    }

    fn card(
        &self,
        url: DocUrl,
        task: &Task,
        now: Timestamp,
        extra: BTreeMap<String, String>,
    ) -> Card {
        Card {
            url,
            id: self.pc.short_id(url),
            title: task.title.clone(),
            status: task.status.clone(),
            category: self.pc.category(&task.status),
            priority: task.priority,
            assignee: task.assignee.clone(),
            tags: task.tags.keys().cloned().collect(),
            claim: task.claim_holder(now).map(str::to_owned),
            created: task.created_at.as_millis(),
            deadline: task.deadline.map(Timestamp::as_millis),
            extra,
        }
    }

    // --- Changes --------------------------------------------------------------------------

    /// Folds a repo event into the engine.
    pub fn apply_event(&mut self, event: &RepoEvent) -> Result<Changed> {
        let url = match event {
            RepoEvent::DocChanged { url, .. } => *url,
            RepoEvent::PeerDisconnected { .. } if self.peer && self.repo.peers().is_empty() => {
                return Ok(Changed::Disconnected);
            }
            _ => return Ok(Changed::Nothing),
        };
        if url == self.pc.url {
            return self.project_changed();
        }
        if self.pc.project.tasks.contains_key(&url) {
            if let Some(task) = self.repo.get::<Task>(url)? {
                self.engine.upsert(url, task.clone());
                self.docs.insert(url, Doc::Task(task));
                return Ok(Changed::Docs);
            }
        } else if self.pc.project.boards.contains_key(&url)
            && let Ok(Some(board)) = self.repo.get::<Board>(url)
        {
            self.engine.upsert(url, board.clone());
            self.docs.insert(url, Doc::Board(board.clone()));
            if self.shown.as_ref().is_some_and(|s| s.key == url) {
                self.show(url, board)?;
                return Ok(Changed::Board);
            }
            return Ok(Changed::Docs);
        }
        Ok(Changed::Nothing)
    }

    fn project_changed(&mut self) -> Result<Changed> {
        let Some(project) = self.repo.get::<Project>(self.pc.url)? else {
            return Ok(Changed::Nothing);
        };
        let boards_before: BTreeSet<DocUrl> = self.pc.project.boards.keys().copied().collect();
        let workflow_before = self.pc.project.workflow.clone();
        self.pc = ProjectCtx::new(self.pc.url, project.clone());
        self.engine.upsert(self.pc.url, project.clone());
        // Tasks and boards that joined or left.
        let listed: BTreeSet<DocUrl> = project
            .tasks
            .keys()
            .chain(project.boards.keys())
            .copied()
            .collect();
        let gone: Vec<DocUrl> = self
            .docs
            .keys()
            .filter(|u| !listed.contains(u))
            .copied()
            .collect();
        for url in gone {
            self.docs.remove(&url);
            self.engine.remove(&url);
        }
        for &url in project.tasks.keys() {
            if !self.docs.contains_key(&url)
                && let Some(task) = self.repo.get::<Task>(url)?
            {
                self.engine.upsert(url, task.clone());
                self.docs.insert(url, Doc::Task(task));
            }
        }
        for &url in project.boards.keys() {
            if !self.docs.contains_key(&url)
                && let Ok(Some(board)) = self.repo.get::<Board>(url)
            {
                self.engine.upsert(url, board.clone());
                self.docs.insert(url, Doc::Board(board));
            }
        }
        let boards_after: BTreeSet<DocUrl> = project.boards.keys().copied().collect();
        if boards_after != boards_before {
            return Ok(Changed::Boards);
        }
        // The built-in lanes follow the workflow.
        if workflow_before != project.workflow
            && let Some(shown) = &self.shown
        {
            let (key, mut board) = (shown.key, shown.board.clone());
            if key == self.pc.url
                || matches!(self.docs.get(&key), Some(Doc::Board(b)) if b.components.is_empty())
            {
                board.components.clear();
                self.show(key, board)?;
                return Ok(Changed::Board);
            }
        }
        Ok(Changed::Docs)
    }

    /// Moves the engine's clock (claims expire, `due:<now` moves).
    pub fn tick(&self) {
        self.engine.set_now(Timestamp::now());
    }

    // --- Filter and details ---------------------------------------------------------------

    /// The tasks `filter` (shorthand) matches; `None` for an empty filter; the plain-text error
    /// report if it doesn't parse.
    pub fn filter(&self, filter: &str) -> std::result::Result<Option<BTreeSet<DocUrl>>, String> {
        if filter.trim().is_empty() {
            return Ok(None);
        }
        let parsed = match taskr_query::parse_filter(filter) {
            Ok(f) => f,
            Err(taskr_query::Error::Filter { report, .. }) => return Err(report),
            Err(e) => return Err(e.to_string()),
        };
        let docs: Vec<(DocUrl, Doc)> = self
            .docs
            .iter()
            .map(|(u, d)| (*u, d.clone()))
            .chain([(self.pc.url, Doc::Project(self.pc.project.clone()))])
            .collect();
        let eval =
            taskr_query::eval::Evaluator::new(&docs, Timestamp::now(), Some(self.actor.as_str()));
        Ok(Some(eval.matches(&parsed)))
    }

    /// The task in full, as `taskr show` prints it.
    pub fn detail(&self, url: DocUrl) -> Vec<String> {
        let Some(Doc::Task(task)) = self.docs.get(&url) else {
            return vec!["(this task is not stored locally)".to_owned()];
        };
        let detail = TaskDetail::new(&self.pc, url, task, |d| match self.docs.get(&d) {
            Some(Doc::Task(t)) => Some(t.clone()),
            _ => None,
        });
        // Colors are off in the TUI's process (see `tui::main`), so this is plain text.
        detail
            .human(&self.pc, task)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    // --- Edits ----------------------------------------------------------------------------

    /// Applies `edit` to the task document, as the CLI's commands do; returns a message.
    pub fn apply(&self, url: DocUrl, edit: &TaskEdit) -> Result<String> {
        let (by, now) = (self.actor.as_str(), Timestamp::now());
        let project = &self.pc.project;
        let id = paint(&self.pc.short_id(url), Style::Id);
        let message = match edit {
            TaskEdit::Drop { lane, fields } => {
                let fields = parse_drop(fields, by)?;
                self.repo
                    .edit::<Task, _>(url, |t| {
                        for f in &fields {
                            match f {
                                DropField::Status(s) => {
                                    t.set_status(project, s, by, now)?;
                                }
                                DropField::Assignee(a) => {
                                    t.set_assignee(a.as_deref(), by, now)?;
                                }
                                DropField::Priority(p) => {
                                    t.set_priority(*p, by, now);
                                }
                                DropField::Tag(add, tag) => {
                                    if *add {
                                        t.add_tag(tag)?;
                                    } else {
                                        t.remove_tag(tag)?;
                                    }
                                }
                            }
                        }
                        Ok(())
                    })
                    .map_err(|e| self.pc.status_error(e.into()))?;
                format!("{id} moved to {lane}")
            }
            TaskEdit::Title(title) => {
                self.repo
                    .edit::<Task, _>(url, |t| t.set_title(title, by, now))?;
                format!("{id} renamed")
            }
            TaskEdit::Status(status) => {
                self.repo
                    .edit::<Task, _>(url, |t| t.set_status(project, status, by, now))
                    .map_err(|e| self.pc.status_error(e.into()))?;
                format!("{id} is now {status}")
            }
            TaskEdit::AssignMe => {
                self.repo
                    .edit::<Task, _>(url, |t| t.set_assignee(Some(by), by, now))?;
                format!("{id} assigned to {by}")
            }
            TaskEdit::Claim => {
                let until = Timestamp(now.as_millis() + lease_millis());
                self.repo
                    .edit::<Task, _>(url, |t| t.claim(by, until, now))?;
                format!("{id} claimed by {by} for 30m")
            }
            TaskEdit::Release => {
                let released = self.repo.edit::<Task, _>(url, |t| t.release(by))?;
                if released {
                    format!("{id} released")
                } else {
                    format!("{id} was not claimed")
                }
            }
        };
        // Through `taskr serve`: settle the change with it now (design §9.5), and back off if
        // another claim won the merge (design §8).
        if self.peer {
            if let Err(e) = self.repo.sync_doc(url, PUSH_TIMEOUT) {
                return Ok(format!("{message} (not yet pushed to taskr serve: {e})"));
            }
            if matches!(edit, TaskEdit::Claim)
                && let Some(task) = self.repo.get::<Task>(url)?
                && let Some(holder) = task.claim_holder(Timestamp::now())
                && holder != by
            {
                return Ok(format!("{id}: {holder}'s claim won"));
            }
        }
        Ok(message)
    }
}

fn lease_millis() -> i64 {
    i64::try_from(CLAIM_LEASE.as_millis()).unwrap_or(i64::MAX)
}

fn engine_err(e: taskr_query::Error) -> CliError {
    match e {
        taskr_query::Error::Filter { report, .. } => CliError::user("invalid_filter", report),
        taskr_query::Error::Engine(m) => CliError::store("engine", format!("query engine: {m}")),
        other => CliError::user("invalid_board", other.to_string()),
    }
}

fn source_str(source: &Source) -> String {
    match source {
        Source::Filter(f) if f.trim().is_empty() => "all tasks".to_owned(),
        Source::Filter(f) => f.clone(),
        Source::Relation(r) => r.clone(),
    }
}

/// The built-in kanban: a lane per status (cancelled ones left out), dropping sets it.
pub fn workflow_kanban(project: &Project) -> Component {
    let lanes = project
        .workflow
        .iter()
        .filter(|s| s.category != StatusCategory::Cancelled)
        .map(|s| Lane {
            title: s.name.clone(),
            source: Source::Filter(format!("status:{}", s.id)),
            on_drop: BTreeMap::from([("status".to_owned(), s.id.clone())]),
        })
        .collect();
    Component::Kanban {
        lanes,
        card_fields: Vec::new(),
    }
}

/// What dropping a card into `lane` does: its `on_drop`, else what its filter implies when it
/// is a single status (or category) test, else why it can't be done.
pub fn lane_drop(
    lane: &Lane,
    project: &Project,
) -> std::result::Result<BTreeMap<String, String>, String> {
    if !lane.on_drop.is_empty() {
        return Ok(lane.on_drop.clone());
    }
    let cannot = || {
        format!(
            "lane `{}` has no on_drop, and its source can't be turned into an edit",
            lane.title
        )
    };
    let Source::Filter(filter) = &lane.source else {
        return Err(cannot());
    };
    let Ok(parsed) = taskr_filter::parse(filter) else {
        return Err(cannot());
    };
    let status = match parsed.terms.as_slice() {
        [term] if !term.negated => match &term.predicate {
            Predicate::Status(values) if values.len() == 1 => Some(values[0].value.clone()),
            Predicate::Category(values) if values.len() == 1 => {
                let category = match values[0].value {
                    Category::Todo => StatusCategory::Todo,
                    Category::Active => StatusCategory::Active,
                    Category::Done => StatusCategory::Done,
                    Category::Cancelled => StatusCategory::Cancelled,
                };
                project.statuses_in(category).next().map(|s| s.id.clone())
            }
            _ => None,
        },
        _ => None,
    };
    status
        .map(|s| BTreeMap::from([("status".to_owned(), s)]))
        .ok_or_else(cannot)
}

/// One field of a lane's `on_drop`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DropField {
    Status(String),
    Assignee(Option<String>),
    Priority(Option<i64>),
    /// Add (`true`) or remove a tag.
    Tag(bool, String),
}

/// Checks an `on_drop` before anything is written. Fields: `status`, `assignee` (`me`, a name,
/// or empty/`none`), `priority` (a number or `none`), `tag`/`tags` (comma-separated, `-x`
/// removes).
fn parse_drop(fields: &BTreeMap<String, String>, me: &str) -> Result<Vec<DropField>> {
    let invalid = |m: String| CliError::user("invalid_on_drop", m);
    let mut out = Vec::new();
    for (key, value) in fields {
        let v = value.trim();
        match key.trim() {
            "status" => out.push(DropField::Status(v.to_owned())),
            "assignee" => out.push(DropField::Assignee(match v {
                "" | "none" => None,
                "me" => Some(me.to_owned()),
                name => Some(name.to_owned()),
            })),
            "priority" => out.push(DropField::Priority(match v {
                "" | "none" => None,
                n => Some(
                    n.parse()
                        .map_err(|_| invalid(format!("on_drop priority `{n}` is not a number")))?,
                ),
            })),
            "tag" | "tags" => {
                for tag in v.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                    out.push(match tag.strip_prefix('-') {
                        Some(t) => DropField::Tag(false, t.to_owned()),
                        None => DropField::Tag(true, tag.trim_start_matches('+').to_owned()),
                    });
                }
            }
            other => {
                return Err(invalid(format!(
                    "this lane's on_drop sets `{other}`, which the board can't edit \
                     (status, assignee, priority, tag)"
                )));
            }
        }
    }
    Ok(out)
}
