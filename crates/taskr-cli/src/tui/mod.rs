//! `taskr board [<board>]`: a board in the terminal (design §11), live as documents change.
//!
//! - [`app`]: the state machine (selection, modes, keys → [`app::Effect`]s); no I/O.
//! - [`render`]: draws an [`app::App`] (pure, so tests use ratatui's `TestBackend`).
//! - [`live`]: the project's documents in a live taskr-query engine, the board's components
//!   registered as queries, and the edits keys ask for.
//! - here: opening the store, the event loop, and `--dump`.
//!
//! **The store lock.** The store has one writer. With no `taskr serve` running, the TUI opens
//! the store itself and holds it while it runs (other invocations then wait and fail with
//! `store_locked`, as with any long command). While `taskr serve` runs, the TUI becomes one of
//! its sync peers instead (design §9.5): it opens a temporary store, dials the server's socket
//! with a `sync` hello, fetches the project (which it then follows), and from then on
//! Subduction keeps the open documents live both ways: the server's changes (relayed commands,
//! other peers) arrive as `DocChanged` events, and the TUI's edits are saved locally and
//! settled with the server before the message says they're done.

pub mod app;
pub mod live;
pub mod render;
pub mod view;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use taskr_model::DocUrl;
use taskr_sync::{PeerAddr, Repo, RepoEvent};

use self::app::{App, Effect};
use self::live::{Changed, Live};
use crate::cli::{BoardArgs, Cli, Command};
use crate::config::{self, Config};
use crate::context::Ctx;
use crate::error::{CliError, Result};
use crate::{net, output, relay};

/// How long joining `taskr serve` (dial, fetch the project) may take.
const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the engine's clock moves (claims expire).
const TICK: Duration = Duration::from_secs(5);
/// How often a peer of `taskr serve` syncs everything, in case a live update was missed.
const RESYNC: Duration = Duration::from_secs(20);

/// Runs `taskr board [<board>]`; returns the exit code.
pub fn main(cli: Cli) -> u8 {
    let json = cli.json;
    let Some(Command::Board(args)) = cli.command else {
        return 2;
    };
    // Text from the CLI's formatters (task details, messages) must not carry ANSI codes.
    output::set_color(false);
    match run(cli.project, cli.actor.as_deref(), &args) {
        Ok(Some(text)) => {
            print!("{text}");
            0
        }
        Ok(None) => 0,
        Err(e) => crate::render(Err(e), json).print(),
    }
}

/// The store the TUI works on, and what keeps it reachable.
struct Store {
    ctx: Ctx,
    /// Set when joined to `taskr serve` as a peer: the connection and the temporary store.
    joined: Option<(net::Connection, tempfile::TempDir)>,
}

impl Store {
    fn open(project_arg: Option<String>, actor_flag: Option<&str>) -> Result<Self> {
        let data_dir = config::data_dir()?;
        if relay::connect(&data_dir).is_none() {
            match Ctx::open(project_arg.clone(), actor_flag) {
                Ok(ctx) => return Ok(Self { ctx, joined: None }),
                // A server may have started meanwhile.
                Err(e) if e.kind == "store_locked" && relay::connect(&data_dir).is_some() => {}
                Err(e) => return Err(e),
            }
        }
        Self::join(&data_dir, project_arg, actor_flag)
    }

    /// Joins the running `taskr serve` as a sync peer, from a temporary store.
    fn join(
        data_dir: &std::path::Path,
        project_arg: Option<String>,
        actor_flag: Option<&str>,
    ) -> Result<Self> {
        let config = Config::load()?;
        let actor = config::actor(actor_flag, &config);
        let project: DocUrl = project_arg
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                CliError::user(
                    "no_project",
                    "no project selected: pass --project <url> or set TASKR_PROJECT",
                )
            })?
            .parse()
            .map_err(|e| CliError::user("invalid_url", format!("invalid project URL: {e}")))?;
        let tmp = tempfile::Builder::new().prefix("taskr-board-").tempdir()?;
        let repo = Arc::new(Repo::open(tmp.path())?);
        let addr = PeerAddr::Unix(relay::socket_path(data_dir));
        let conn = net::dial(&repo, &config, &addr, None, JOIN_TIMEOUT)?;
        repo.fetch_project(project, JOIN_TIMEOUT)
            .map_err(|e| match e {
                taskr_sync::Error::NotFound(_) => CliError::user(
                    "project_not_found",
                    format!("project {project} is not in the store `taskr serve` runs"),
                ),
                other => net::peer_error(other),
            })?;
        let ctx = Ctx::with_repo(repo, config, actor, Some(project.to_string()));
        Ok(Self {
            ctx,
            joined: Some((conn, tmp)),
        })
    }
}

/// Opens the board; returns the `--dump` text, or `None` after an interactive session.
fn run(project: Option<String>, actor: Option<&str>, args: &BoardArgs) -> Result<Option<String>> {
    let store = Store::open(project, actor)?;
    let events = store.ctx.repo.subscribe();
    let pc = store.ctx.project()?;
    let peer = store.joined.is_some();
    let mut live = Live::open(store.ctx.repo.clone(), pc, store.ctx.actor.clone(), peer)?;
    let mut app = App::new(live.pc.project.name.clone(), live.boards());
    app.statuses = live.statuses();
    if peer {
        app.link = "via taskr serve".to_owned();
    }

    let chosen = match &args.board {
        Some(name) => {
            let url = crate::commands::board::find(&live.pc, name)?;
            Some(
                app.boards
                    .iter()
                    .position(|b| b.url == Some(url))
                    .unwrap_or(0),
            )
        }
        None if app.boards.len() == 1 || args.dump => Some(0),
        None => None,
    };

    if args.dump {
        let index = chosen.unwrap_or(0);
        let view = live.select(&app.boards[index])?;
        app.set_board(index, view);
        let (w, h) = dump_size(args);
        return Ok(Some(dump(&app, w, h)));
    }

    match chosen {
        Some(index) => {
            let view = live.select(&app.boards[index])?;
            app.set_board(index, view);
        }
        None => app.pick_board(),
    }
    interactive(&mut live, &mut app, &events, peer)?;
    Ok(None)
}

fn dump_size(args: &BoardArgs) -> (u16, u16) {
    let terminal = crossterm::terminal::size().ok();
    (
        args.width.or(terminal.map(|t| t.0)).unwrap_or(120).max(20),
        args.height.or(terminal.map(|t| t.1)).unwrap_or(40).max(5),
    )
}

/// One frame of `app` as text: `width` × `height` cells, trailing spaces trimmed.
pub fn dump(app: &App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("a test backend");
    terminal
        .draw(|f| render::render(app, f))
        .expect("drawing on a test backend");
    buffer_text(terminal.backend().buffer())
}

/// A buffer's text, one line per row, trailing spaces trimmed.
pub fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
    let area = buffer.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut line = String::new();
        for x in area.left()..area.right() {
            line.push_str(buffer[(x, y)].symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Carries out what a key asked for.
pub fn apply_effect(live: &mut Live, app: &mut App, effect: Effect) {
    match effect {
        Effect::Quit => {}
        Effect::Edit { task, edit } => {
            app.message = Some(match live.apply(task, &edit) {
                Ok(message) => message,
                Err(e) => e.message,
            });
        }
        Effect::Filter(text) => app.set_filter(live.filter(&text)),
        Effect::Detail(task) => app.detail = live.detail(task),
        Effect::Board(index) => match app.boards.get(index).cloned() {
            Some(choice) => match live.select(&choice) {
                Ok(view) => {
                    app.set_board(index, view);
                    app.set_filter(live.filter(&app.filter));
                }
                Err(e) => app.message = Some(e.message),
            },
            None => app.message = Some("no such board".to_owned()),
        },
    }
}

/// Folds pending repo events and engine updates into the app. Returns whether anything
/// changed.
pub fn pump(
    live: &mut Live,
    app: &mut App,
    events: &crossbeam_channel::Receiver<RepoEvent>,
) -> bool {
    let mut dirty = false;
    while let Ok(event) = events.try_recv() {
        match live.apply_event(&event) {
            Ok(Changed::Nothing) => {}
            Ok(Changed::Docs | Changed::Board) => dirty = true,
            Ok(Changed::Boards) => {
                let current = app.boards.get(app.board).cloned();
                app.boards = live.boards();
                app.statuses = live.statuses();
                app.board = current
                    .and_then(|c| app.boards.iter().position(|b| *b == c))
                    .unwrap_or(0);
                dirty = true;
            }
            Ok(Changed::Disconnected) => {
                app.message = Some(
                    "lost the connection to `taskr serve`: edits stay in this session only"
                        .to_owned(),
                );
            }
            Err(e) => app.message = Some(e.message),
        }
    }
    while live.updates.try_recv().is_ok() {
        dirty = true;
    }
    if dirty {
        app.set_view(live.snapshot());
        app.statuses = live.statuses();
        if !app.filter.is_empty() {
            app.set_filter(live.filter(&app.filter));
        }
        if let app::Mode::Detail { task, .. } = app.mode {
            app.detail = live.detail(task);
        }
    }
    dirty
}

fn interactive(
    live: &mut Live,
    app: &mut App,
    events: &crossbeam_channel::Receiver<RepoEvent>,
    peer: bool,
) -> Result<()> {
    let mut terminal = ratatui::try_init()?;
    let result = event_loop(&mut terminal, live, app, events, peer);
    ratatui::restore();
    result
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    live: &mut Live,
    app: &mut App,
    events: &crossbeam_channel::Receiver<RepoEvent>,
    peer: bool,
) -> Result<()> {
    let mut next_tick = Instant::now() + TICK;
    let resync = peer.then(|| spawn_resync(live.repo.clone()));
    let mut dirty = true;
    while !app.quit {
        if dirty {
            terminal.draw(|f| render::render(app, f))?;
        }
        dirty = false;
        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if let Some(effect) = app.handle_key(key) {
                        apply_effect(live, app, effect);
                    }
                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }
        dirty |= pump(live, app, events);
        if Instant::now() >= next_tick {
            next_tick = Instant::now() + TICK;
            live.tick();
        }
    }
    drop(resync);
    Ok(())
}

/// Stops the resync thread when dropped.
struct Resync(Arc<std::sync::atomic::AtomicBool>);

impl Drop for Resync {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// While joined to `taskr serve`: sync everything now and then, in case a live update was
/// missed (changes still arrive as events).
fn spawn_resync(repo: Arc<Repo>) -> Resync {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    std::thread::spawn(move || {
        let mut next = Instant::now() + RESYNC;
        while !flag.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
            if Instant::now() >= next {
                next = Instant::now() + RESYNC;
                let _ = repo.sync_all(JOIN_TIMEOUT);
            }
        }
    });
    Resync(stop)
}

#[cfg(test)]
mod tests;
