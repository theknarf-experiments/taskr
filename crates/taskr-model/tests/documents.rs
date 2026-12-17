//! Each document type survives a trip through an Automerge document, and concurrent edits merge.

use std::collections::BTreeMap;

use automerge::{AutoCommit, ROOT, ReadDoc, ScalarValue, Value};
use autosurgeon::Text;
use taskr_model::{
    Board, BoardEntry, Claim, Component, Document, External, ExternalLink, ExternalState,
    HistoryEntry, Lane, Link, LinkKind, Priority, Project, StatusCategory, Task, TaskEntry,
    Timestamp,
};

const PROJECT_URL: &str = "automerge:project";

fn round_trip<T: Document + PartialEq + std::fmt::Debug>(value: &T) -> T {
    let doc = value.new_doc().expect("save");
    // Through the binary format too, as a peer would receive it.
    let doc = AutoCommit::load(&doc.clone().save()).expect("load bytes");
    T::load(&doc).expect("hydrate")
}

#[test]
fn project_round_trips() {
    let mut project = Project::new("taskr", "TSK");
    project.tasks.insert(
        "automerge:t1".into(),
        TaskEntry {
            added_at: Timestamp(1_700_000_000_000),
        },
    );
    project.boards.insert(
        "automerge:b1".into(),
        BoardEntry {
            name: "Sprint".into(),
        },
    );
    project.externals.insert(
        "gh".into(),
        External {
            kind: "github".into(),
            config: BTreeMap::from([("repo".into(), "theknarf/taskr".into())]),
        },
    );

    assert_eq!(round_trip(&project), project);
}

#[test]
fn default_workflow_covers_todo_active_done() {
    let categories: Vec<_> = Project::default_workflow()
        .into_iter()
        .map(|s| (s.id, s.category))
        .collect();
    assert_eq!(
        categories,
        [
            ("todo".to_string(), StatusCategory::Todo),
            ("doing".to_string(), StatusCategory::Active),
            ("done".to_string(), StatusCategory::Done),
        ]
    );
}

#[test]
fn task_round_trips() {
    let mut task = Task::new(PROJECT_URL, "Write the data model", "doing", Timestamp(1));
    task.description = Text::with_value("Automerge-backed structs.");
    task.priority = Some(Priority::High);
    task.tags.insert("model".into(), true);
    task.assignee = Some("knarf".into());
    task.depends_on.insert("automerge:t0".into(), true);
    task.links = vec![
        Link {
            kind: LinkKind::Commit,
            reference: "abc123".into(),
            note: None,
        },
        Link {
            kind: LinkKind::Pr,
            reference: "#1".into(),
            note: Some("first cut".into()),
        },
        Link {
            kind: LinkKind::Url,
            reference: "https://example.com".into(),
            note: None,
        },
        Link {
            kind: LinkKind::File,
            reference: "src/lib.rs".into(),
            note: None,
        },
    ];
    task.claim = Some(Claim {
        by: "agent-1".into(),
        until: Timestamp(2),
    });
    task.external.insert(
        "gh".into(),
        ExternalLink {
            key: Some("#42".into()),
            id: Some("I_42".into()),
            url: Some("https://github.com/o/r/issues/42".into()),
            state: ExternalState::Linked,
            synced_at: Some(Timestamp(3)),
        },
    );
    task.external.insert(
        "jira".into(),
        ExternalLink {
            key: None,
            id: None,
            url: None,
            state: ExternalState::PendingCreate,
            synced_at: None,
        },
    );
    task.history.push(HistoryEntry {
        at: Timestamp(4),
        by: "knarf".into(),
        field: "status".into(),
        from: Some("todo".into()),
        to: Some("doing".into()),
    });

    assert_eq!(round_trip(&task), task);

    // A bare task (every Option unset, every collection empty) round-trips too.
    let bare = Task::new(PROJECT_URL, "Bare", "todo", Timestamp(0));
    assert_eq!(round_trip(&bare), bare);
}

#[test]
fn board_round_trips() {
    let mut board = Board::new(PROJECT_URL, "Sprint");
    board.components = vec![
        Component::Kanban {
            lanes: vec![Lane {
                title: "Doing".into(),
                filter: "status:doing".into(),
                on_drop: BTreeMap::from([("status".into(), "doing".into())]),
            }],
            card_fields: vec!["title".into(), "assignee".into()],
        },
        Component::Table {
            filter: "status:todo".into(),
            columns: vec!["title".into(), "priority".into()],
            sort: vec!["priority".into()],
        },
    ];

    assert_eq!(round_trip(&board), board);
}

#[test]
fn enums_and_timestamps_are_stored_as_documented() {
    let mut task = Task::new(PROJECT_URL, "t", "todo", Timestamp(5));
    task.priority = Some(Priority::Medium);
    let doc = task.new_doc().unwrap();

    // Unit variants are their renamed string; timestamps use Automerge's Timestamp scalar.
    let scalar = |key: &str| match doc.get(ROOT, key).unwrap() {
        Some((Value::Scalar(s), _)) => s.into_owned(),
        other => panic!("{key}: expected a scalar, got {other:?}"),
    };
    assert_eq!(scalar("priority"), ScalarValue::Str("medium".into()));
    assert_eq!(scalar("created_at"), ScalarValue::Timestamp(5));
    // An unset Option is an explicit null.
    assert_eq!(scalar("assignee"), ScalarValue::Null);
}

#[test]
fn concurrent_task_additions_merge() {
    let project = Project::new("taskr", "TSK");
    let mut alice = project.new_doc().unwrap();
    let mut bob = alice.fork();

    let mut on_alice = Project::load(&alice).unwrap();
    on_alice.tasks.insert(
        "automerge:a".into(),
        TaskEntry {
            added_at: Timestamp(1),
        },
    );
    on_alice.save(&mut alice).unwrap();

    let mut on_bob = Project::load(&bob).unwrap();
    on_bob.tasks.insert(
        "automerge:b".into(),
        TaskEntry {
            added_at: Timestamp(2),
        },
    );
    on_bob.save(&mut bob).unwrap();

    alice.merge(&mut bob).unwrap();
    let merged = Project::load(&alice).unwrap();

    let urls: Vec<_> = merged.tasks.keys().map(String::as_str).collect();
    assert_eq!(urls, ["automerge:a", "automerge:b"]);
    assert_eq!(merged.workflow, Project::default_workflow());
}
