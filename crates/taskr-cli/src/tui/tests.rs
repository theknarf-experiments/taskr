//! The board TUI without a terminal: key handling on hand-made views, frames drawn on
//! ratatui's `TestBackend`, and the live path from a task document edit to the card's lane.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use taskr_model::{
    Board, Component, DocUrl, Document, Lane, Project, Source, StatusCategory, Task, Timestamp,
};
use taskr_sync::Repo;

use super::app::{App, Effect, Mode, PromptKind, TaskEdit};
use super::live::{Live, lane_drop};
use super::view::{BoardChoice, BoardView, Card, ComponentView, LaneView};
use super::{apply_effect, dump, pump};
use crate::context::ProjectCtx;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ch(c: char) -> KeyEvent {
    key(KeyCode::Char(c))
}

fn card(n: u8, title: &str, status: &str) -> Card {
    Card {
        url: url(n),
        id: format!("TSK-{n}"),
        title: title.to_owned(),
        status: status.to_owned(),
        category: Some(StatusCategory::Todo),
        priority: None,
        assignee: None,
        tags: Vec::new(),
        claim: None,
        created: i64::from(n),
        deadline: None,
        extra: BTreeMap::new(),
    }
}

fn url(n: u8) -> DocUrl {
    let mut bytes = [0u8; 16];
    bytes[0] = 0xa0;
    bytes[15] = n;
    DocUrl::from_bytes(bytes)
}

fn drop_to(status: &str) -> Result<BTreeMap<String, String>, String> {
    Ok(BTreeMap::from([("status".to_owned(), status.to_owned())]))
}

/// A board with a three-lane kanban and a table.
fn sample_view() -> BoardView {
    let mut a = card(1, "Write the parser", "todo");
    a.priority = Some(5);
    a.assignee = Some("alice".into());
    a.tags = vec!["backend".into()];
    let b = card(2, "Draw the logo", "todo");
    let mut c = card(3, "Ship it", "doing");
    c.claim = Some("bob".into());
    c.category = Some(StatusCategory::Active);
    BoardView {
        name: "Sprint".into(),
        components: vec![
            ComponentView::Kanban {
                lanes: vec![
                    LaneView {
                        title: "Todo".into(),
                        cards: vec![a.clone(), b.clone()],
                        drop: drop_to("todo"),
                    },
                    LaneView {
                        title: "Doing".into(),
                        cards: vec![c.clone()],
                        drop: drop_to("doing"),
                    },
                    LaneView {
                        title: "Hot".into(),
                        cards: vec![],
                        drop: Err("lane `Hot` has no on_drop".into()),
                    },
                ],
                card_fields: vec![],
            },
            ComponentView::Table {
                title: "open:true".into(),
                columns: vec!["id".into(), "title".into(), "priority".into()],
                rows: vec![b, a, c],
                sort: vec!["-priority".into()],
                limit: Some(2),
            },
        ],
    }
}

fn sample_app() -> App {
    let mut app = App::new(
        "Demo",
        vec![BoardChoice {
            url: None,
            name: "Sprint".into(),
        }],
    );
    app.set_board(0, sample_view());
    app
}

// --- Keys ----------------------------------------------------------------------------------

#[test]
fn arrows_and_hjkl_move_the_selection() {
    let mut app = sample_app();
    assert_eq!(app.selected().unwrap().id, "TSK-1");
    app.handle_key(ch('j'));
    assert_eq!(app.selected().unwrap().id, "TSK-2");
    app.handle_key(key(KeyCode::Down)); // stays on the last card
    assert_eq!(app.selected().unwrap().id, "TSK-2");
    app.handle_key(ch('l'));
    assert_eq!(app.selected().unwrap().id, "TSK-3");
    app.handle_key(key(KeyCode::Right));
    assert!(app.selected().is_none(), "the Hot lane is empty");
    app.handle_key(ch('h'));
    app.handle_key(key(KeyCode::Left));
    app.handle_key(ch('k'));
    assert_eq!(app.selected().unwrap().id, "TSK-1");
}

#[test]
fn moving_a_card_applies_the_lane_edit() {
    let mut app = sample_app();
    assert_eq!(
        app.handle_key(ch('L')),
        Some(Effect::Edit {
            task: url(1),
            edit: TaskEdit::Drop {
                lane: "Doing".into(),
                fields: BTreeMap::from([("status".into(), "doing".into())]),
            },
        })
    );
    // Shift+arrow does the same.
    assert!(matches!(
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT)),
        Some(Effect::Edit { .. })
    ));
    // Nothing to the left of the first lane.
    assert_eq!(app.handle_key(ch('H')), None);
    assert_eq!(app.message.as_deref(), Some("no lane that way"));
    // A lane whose edit can't be derived says why.
    app.handle_key(ch('l'));
    assert_eq!(app.handle_key(ch('L')), None);
    assert_eq!(app.message.as_deref(), Some("lane `Hot` has no on_drop"));
}

#[test]
fn edit_keys_ask_for_task_edits() {
    let mut app = sample_app();
    assert_eq!(
        app.handle_key(ch('a')),
        Some(Effect::Edit {
            task: url(1),
            edit: TaskEdit::AssignMe
        })
    );
    assert!(matches!(
        app.handle_key(ch('c')),
        Some(Effect::Edit {
            edit: TaskEdit::Claim,
            ..
        })
    ));
    assert!(matches!(
        app.handle_key(ch('r')),
        Some(Effect::Edit {
            edit: TaskEdit::Release,
            ..
        })
    ));

    // `e` edits the title in a prompt, starting from the current one.
    assert_eq!(app.handle_key(ch('e')), None);
    assert!(matches!(
        &app.mode,
        Mode::Prompt { kind: PromptKind::Title, input, .. } if input == "Write the parser"
    ));
    for _ in 0.."parser".len() {
        app.handle_key(key(KeyCode::Backspace));
    }
    for c in "lexer".chars() {
        app.handle_key(ch(c));
    }
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(Effect::Edit {
            task: url(1),
            edit: TaskEdit::Title("Write the lexer".into())
        })
    );
    assert_eq!(app.mode, Mode::Normal);

    // `s` sets the status; tab cycles the workflow's.
    app.statuses = vec!["todo".into(), "doing".into(), "done".into()];
    app.handle_key(ch('s'));
    app.handle_key(key(KeyCode::Tab));
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(Effect::Edit {
            task: url(1),
            edit: TaskEdit::Status("done".into())
        })
    );
    // Esc cancels a prompt.
    app.handle_key(ch('s'));
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn enter_opens_details_and_help_and_quit_work() {
    let mut app = sample_app();
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(Effect::Detail(url(1)))
    );
    assert!(matches!(app.mode, Mode::Detail { .. }));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.mode, Mode::Normal);
    app.handle_key(ch('?'));
    assert_eq!(app.mode, Mode::Help);
    app.handle_key(ch('x'));
    assert_eq!(app.mode, Mode::Normal);
    assert_eq!(app.handle_key(ch('q')), Some(Effect::Quit));
    assert!(app.quit);
}

#[test]
fn the_filter_narrows_every_component() {
    let mut app = sample_app();
    app.handle_key(ch('/'));
    let mut last = None;
    for c in "tag:backend".chars() {
        last = app.handle_key(ch(c));
    }
    assert_eq!(last, Some(Effect::Filter("tag:backend".into())));
    // The runtime evaluates it and hands back the matches.
    app.set_filter(Ok(Some(BTreeSet::from([url(1)]))));
    assert_eq!(app.lane_cards(0, 0).len(), 1);
    assert_eq!(app.lane_cards(0, 1).len(), 0);
    assert_eq!(app.table_rows(1).1, 1);
    // A bad filter shows its report and keeps the last good result.
    app.set_filter(Err("Error: unknown key `tga`".into()));
    assert_eq!(app.lane_cards(0, 0).len(), 1);
    assert!(app.filter_error.is_some());
    // Esc while typing restores what was there before.
    assert_eq!(
        app.handle_key(key(KeyCode::Esc)),
        Some(Effect::Filter(String::new()))
    );
    assert_eq!(app.filter, "");
}

#[test]
fn tab_switches_components_and_tables_sort() {
    let mut app = sample_app();
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(app.component, 1);
    // The board sorts by -priority and shows two of three rows.
    let (rows, total) = app.table_rows(1);
    assert_eq!(total, 3);
    assert_eq!(
        rows.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["TSK-1", "TSK-2"]
    );
    // `o` sorts by the first column (id), `O` reverses.
    app.handle_key(ch('o'));
    assert_eq!(app.table_sort_keys(1), ["id"]);
    app.handle_key(ch('O'));
    assert_eq!(app.table_sort_keys(1), ["-id"]);
    let (rows, _) = app.table_rows(1);
    assert_eq!(rows[0].id, "TSK-3");
    // Cards don't move between lanes in a table.
    assert_eq!(app.handle_key(ch('L')), None);
    // Tab wraps to the first component (one board).
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.component, 0);
    // With several boards, tab past the last component opens the next board.
    app.boards.push(BoardChoice {
        url: None,
        name: "Other".into(),
    });
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.handle_key(key(KeyCode::Tab)), Some(Effect::Board(1)));
}

#[test]
fn the_selection_follows_a_card_into_another_lane() {
    let mut app = sample_app();
    let mut view = sample_view();
    let ComponentView::Kanban { lanes, .. } = &mut view.components[0] else {
        panic!()
    };
    let moved = lanes[0].cards.remove(0);
    lanes[1].cards.push(moved);
    app.set_view(view);
    assert_eq!(app.cursor(0), (1, 1));
    assert_eq!(app.selected().unwrap().id, "TSK-1");
}

// --- Rendering ------------------------------------------------------------------------------

#[test]
fn renders_a_kanban() {
    let app = sample_app();
    let text = dump(&app, 100, 20);
    assert!(text.contains("Demo · Sprint"), "{text}");
    assert!(text.contains("Todo (2)"), "{text}");
    assert!(text.contains("Doing (1)"), "{text}");
    assert!(text.contains("Hot (0)"), "{text}");
    assert!(text.contains("TSK-1 Write the parser"), "{text}");
    assert!(text.contains("p5 @alice #backend"), "{text}");
    assert!(text.contains("TSK-3 ⚑ Ship it"), "{text}");
    assert!(text.contains("⚑ bob"), "{text}");
    // Lanes sit side by side: the first row of cards holds both lanes' first cards.
    let line = text.lines().find(|l| l.contains("TSK-1")).unwrap();
    assert!(line.contains("TSK-3"), "{line}");
}

#[test]
fn renders_a_table_sorted_and_limited() {
    let mut app = sample_app();
    app.handle_key(key(KeyCode::Tab));
    let text = dump(&app, 100, 12);
    assert!(text.contains("open:true (2 of 3)"), "{text}");
    assert!(text.contains("ID"), "{text}");
    assert!(text.contains("PRIORITY ▼"), "{text}");
    let first = text.lines().position(|l| l.contains("TSK-1")).unwrap();
    let second = text.lines().position(|l| l.contains("TSK-2")).unwrap();
    assert!(first < second, "{text}");
    assert!(!text.contains("TSK-3"), "{text}");
}

#[test]
fn renders_filter_errors_help_and_prompts() {
    let mut app = sample_app();
    app.handle_key(ch('/'));
    app.filter = "tga:x".into();
    app.set_filter(Err(
        "Error: unknown key `tga`\n   help: did you mean `tag`?".into(),
    ));
    let text = dump(&app, 100, 20);
    assert!(text.contains("/tga:x"), "{text}");
    assert!(text.contains("unknown key `tga`"), "{text}");
    assert!(text.contains("did you mean `tag`?"), "{text}");

    let mut app = sample_app();
    app.handle_key(ch('?'));
    let text = dump(&app, 100, 24);
    assert!(text.contains("assign to me"), "{text}");

    let mut app = sample_app();
    app.statuses = vec!["todo".into(), "doing".into()];
    app.handle_key(ch('s'));
    let text = dump(&app, 100, 20);
    assert!(text.contains("status (tab cycles"), "{text}");
    assert!(text.contains("todo doing"), "{text}");
}

// --- Live -----------------------------------------------------------------------------------

/// A store with a project, three tasks and a board (kanban with on_drop, a table over the
/// board's rules).
struct Fixture {
    _dir: tempfile::TempDir,
    repo: Arc<Repo>,
    project: DocUrl,
    tasks: Vec<DocUrl>,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let repo = Arc::new(Repo::open(dir.path()).unwrap());
    let project = repo.create_value(&Project::new("Demo", "TSK")).unwrap();
    let now = Timestamp::now();
    let mut tasks = Vec::new();
    for (title, status, priority) in [
        ("Write the parser", "todo", Some(7)),
        ("Draw the logo", "todo", None),
        ("Ship it", "doing", Some(9)),
    ] {
        let mut task = Task::new(project, title, status, now);
        task.priority = priority;
        let url = DocUrl::random();
        repo.create_with(url, task.new_doc().unwrap()).unwrap();
        repo.edit::<Project, _>(project, |p| {
            p.add_task(url, now);
            Ok(())
        })
        .unwrap();
        tasks.push(url);
    }
    Fixture {
        _dir: dir,
        repo,
        project,
        tasks,
    }
}

fn live(
    f: &Fixture,
) -> (
    Live,
    App,
    crossbeam_channel::Receiver<taskr_sync::RepoEvent>,
) {
    let events = f.repo.subscribe();
    let project = f.repo.get::<Project>(f.project).unwrap().unwrap();
    let pc = ProjectCtx::new(f.project, project);
    let mut live = Live::open(f.repo.clone(), pc, "tester".into(), false).unwrap();
    let mut app = App::new("Demo", live.boards());
    let view = live.select(&app.boards[0].clone()).unwrap();
    app.set_board(0, view);
    (live, app, events)
}

/// Pumps events into the app until `done` holds.
fn until(
    live: &mut Live,
    app: &mut App,
    events: &crossbeam_channel::Receiver<taskr_sync::RepoEvent>,
    what: &str,
    done: impl Fn(&App) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done(app) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        pump(live, app, events);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn lane_ids(app: &App, lane: usize) -> Vec<String> {
    app.lane_cards(app.component, lane)
        .iter()
        .map(|c| c.title.clone())
        .collect()
}

#[test]
fn a_task_edit_moves_its_card_live() {
    let f = fixture();
    let (mut live, mut app, events) = live(&f);
    // The built-in board: a lane per status, by priority.
    assert_eq!(app.view.name, "Workflow");
    assert_eq!(lane_ids(&app, 0), ["Write the parser", "Draw the logo"]);
    assert_eq!(lane_ids(&app, 1), ["Ship it"]);

    // Someone (a CLI command, a peer) finishes a task: its card moves.
    let project = f.repo.get::<Project>(f.project).unwrap().unwrap();
    f.repo
        .edit::<Task, _>(f.tasks[1], |t| {
            t.set_status(&project, "done", "else", Timestamp::now())
        })
        .unwrap();
    until(&mut live, &mut app, &events, "the card to move", |app| {
        lane_ids(app, 2) == ["Draw the logo"]
    });
    assert_eq!(lane_ids(&app, 0), ["Write the parser"]);

    // `L` moves the selected card a lane right through the task document; the selection
    // follows it.
    assert_eq!(app.selected().unwrap().title, "Write the parser");
    let effect = app.handle_key(ch('L')).unwrap();
    apply_effect(&mut live, &mut app, effect);
    let message = app.message.clone().unwrap();
    assert!(message.ends_with("moved to Doing"), "{message}");
    until(&mut live, &mut app, &events, "the moved card", |app| {
        lane_ids(app, 1).contains(&"Write the parser".to_owned())
    });
    assert_eq!(app.cursor(0).0, 1);
    assert_eq!(app.selected().unwrap().title, "Write the parser");
    let task = f.repo.get::<Task>(f.tasks[0]).unwrap().unwrap();
    assert_eq!(task.status, "doing");
    assert_eq!(task.history.last().unwrap().by, "tester");

    // Claim, assign and details.
    let effect = app.handle_key(ch('c')).unwrap();
    apply_effect(&mut live, &mut app, effect);
    let effect = app.handle_key(ch('a')).unwrap();
    apply_effect(&mut live, &mut app, effect);
    until(&mut live, &mut app, &events, "the claim", |app| {
        app.selected()
            .is_some_and(|c| c.claim.as_deref() == Some("tester") && c.assignee.is_some())
    });
    let effect = app.handle_key(key(KeyCode::Enter)).unwrap();
    apply_effect(&mut live, &mut app, effect);
    assert!(app.detail.iter().any(|l| l.contains("Write the parser")));
    assert!(
        app.detail
            .iter()
            .any(|l| l.contains("status: todo -> doing"))
    );

    // The live filter uses the shorthand.
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(ch('/'));
    for c in "priority:>8".chars() {
        if let Some(effect) = app.handle_key(ch(c)) {
            apply_effect(&mut live, &mut app, effect);
        }
    }
    assert_eq!(lane_ids(&app, 1), ["Ship it"]);
    for c in " tga:x".chars() {
        if let Some(effect) = app.handle_key(ch(c)) {
            apply_effect(&mut live, &mut app, effect);
        }
    }
    let report = app.filter_error.clone().unwrap();
    assert!(report.contains("tga"), "{report}");
}

#[test]
fn a_board_doc_drives_lanes_tables_and_relations() {
    let f = fixture();
    let mut board = Board::new(f.project, "Sprint");
    board.rules = "
.out
.decl hot(t: string, title: string, n: number)
.rule
hot(T, Title, N) :- task(T, _, Title, _, _), priority(T, N), N >= 5.
"
    .into();
    board.components = vec![
        Component::Kanban {
            lanes: vec![
                Lane {
                    title: "Open".into(),
                    source: Source::Filter("open:true".into()),
                    on_drop: BTreeMap::new(),
                },
                Lane {
                    title: "Shipped".into(),
                    source: Source::Filter("category:done".into()),
                    on_drop: BTreeMap::new(),
                },
            ],
            card_fields: vec!["status".into(), "priority".into()],
        },
        Component::Table {
            source: Source::Relation("hot".into()),
            columns: vec!["id".into(), "title".into(), "n".into()],
            sort: vec!["n".into()],
            limit: None,
        },
    ];
    let board_url = f.repo.create_value(&board).unwrap();
    f.repo
        .edit::<Project, _>(f.project, |p| p.add_board(board_url, "Sprint"))
        .unwrap();

    let (mut live, mut app, events) = live(&f);
    assert_eq!(app.view.name, "Sprint");
    assert_eq!(lane_ids(&app, 0).len(), 3);
    // `open:true` can't be reversed into an edit; `category:done` can.
    let ComponentView::Kanban { lanes, .. } = &app.view.components[0] else {
        panic!()
    };
    assert!(lanes[0].drop.is_err());
    assert_eq!(lanes[1].drop, drop_to("done"));
    let effect = app.handle_key(ch('L')).unwrap();
    apply_effect(&mut live, &mut app, effect);
    until(&mut live, &mut app, &events, "the shipped card", |app| {
        lane_ids(app, 1).len() == 1
    });
    app.handle_key(ch('l'));
    assert_eq!(app.handle_key(ch('H')), None);
    assert!(app.message.as_deref().unwrap().contains("no on_drop"));

    // The table shows the rules' relation, sorted by its `n` column.
    app.handle_key(key(KeyCode::Tab));
    let (rows, _) = app.table_rows(1);
    let titles: Vec<&str> = rows.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles, ["Write the parser", "Ship it"]);
    assert_eq!(rows[0].extra["n"], "7");
    let text = dump(&app, 100, 12);
    assert!(text.contains("hot (2)"), "{text}");

    // Editing the board doc redraws it.
    f.repo
        .edit::<Board, _>(board_url, |b| {
            b.name = "Sprint 2".into();
            Ok(())
        })
        .unwrap();
    until(&mut live, &mut app, &events, "the renamed board", |app| {
        app.view.name == "Sprint 2"
    });
}

#[test]
fn lane_edits_come_from_on_drop_or_a_single_status() {
    let project = Project::new("Demo", "TSK");
    let lane = |source: &str, on_drop: &[(&str, &str)]| Lane {
        title: "L".into(),
        source: Source::Filter(source.into()),
        on_drop: on_drop
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    };
    assert_eq!(
        lane_drop(&lane("status:doing", &[]), &project),
        drop_to("doing")
    );
    assert_eq!(
        lane_drop(&lane("category:active", &[]), &project),
        drop_to("doing")
    );
    assert_eq!(
        lane_drop(&lane("status:todo,doing", &[("status", "todo")]), &project),
        drop_to("todo")
    );
    assert!(lane_drop(&lane("status:todo,doing", &[]), &project).is_err());
    assert!(lane_drop(&lane("-status:todo", &[]), &project).is_err());
    assert!(lane_drop(&lane("status:todo tag:x", &[]), &project).is_err());
}
