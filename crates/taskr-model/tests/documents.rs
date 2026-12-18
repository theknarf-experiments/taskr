//! Each document type survives a trip through an Automerge document, and concurrent edits merge.

use std::collections::BTreeMap;

use automerge::transaction::Transactable;
use automerge::{AutoCommit, ROOT, ReadDoc, ScalarValue, Value};
use taskr_model::{
    Board, BoardEntry, Claim, CollabText, Component, DocUrl, Document, External, ExternalLink,
    ExternalState, HistoryEntry, Lane, Link, LinkKind, Planning, Project, Source, StatusCategory,
    Task, TaskEntry, Timestamp, Weekday,
};

const PROJECT_URL: DocUrl = DocUrl::from_bytes([1; 16]);

fn url(n: u8) -> DocUrl {
    DocUrl::from_bytes([n; 16])
}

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
        url(10),
        TaskEntry {
            added_at: Timestamp(1_700_000_000_000),
        },
    );
    project.boards.insert(
        url(20),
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
fn default_workflow_covers_every_category() {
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
            ("cancelled".to_string(), StatusCategory::Cancelled),
        ]
    );
}

#[test]
fn task_round_trips() {
    let mut task = Task::new(PROJECT_URL, "Write the data model", "doing", Timestamp(1));
    task.description = CollabText::new("Automerge-backed structs.");
    task.priority = Some(3);
    task.deadline = Some(Timestamp(1_800_000_000_000));
    task.tags.insert("model".into(), true);
    task.assignee = Some("knarf".into());
    task.depends_on.insert(url(11), true);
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
            base: BTreeMap::from([("title".into(), "Write the data model".into())]),
            synced_at: Some(Timestamp(3)),
            explicit: true,
        },
    );
    task.external.insert(
        "jira".into(),
        ExternalLink {
            key: None,
            id: None,
            url: None,
            state: ExternalState::PendingCreate,
            base: BTreeMap::new(),
            synced_at: None,
            explicit: false,
        },
    );
    task.meta.insert("agent.session".into(), "42".into());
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
    board.rules = "review(t) :- task(t, _, _, s, _, _, _), s = \"review\".".into();
    board.components = vec![
        Component::Kanban {
            lanes: vec![
                Lane {
                    title: "Doing".into(),
                    source: Source::Filter("status:doing".into()),
                    on_drop: BTreeMap::from([("status".into(), "doing".into())]),
                },
                Lane {
                    title: "Review".into(),
                    source: Source::Relation("review".into()),
                    on_drop: BTreeMap::from([("status".into(), "review".into())]),
                },
            ],
            card_fields: vec!["title".into(), "assignee".into()],
        },
        Component::Table {
            source: Source::Filter("status:todo".into()),
            columns: vec!["title".into(), "priority".into()],
            sort: vec!["-priority".into()],
            limit: Some(10),
        },
        Component::Table {
            source: Source::Relation("review".into()),
            columns: vec!["title".into()],
            sort: vec![],
            limit: None,
        },
    ];

    assert_eq!(round_trip(&board), board);
}

#[test]
fn enums_and_timestamps_are_stored_as_documented() {
    let mut task = Task::new(PROJECT_URL, "t", "todo", Timestamp(5));
    task.priority = Some(-2);
    let doc = task.new_doc().unwrap();

    // Unit variants are their renamed string; timestamps use Automerge's Timestamp scalar.
    let scalar = |key: &str| match doc.get(ROOT, key).unwrap() {
        Some((Value::Scalar(s), _)) => s.into_owned(),
        other => panic!("{key}: expected a scalar, got {other:?}"),
    };
    assert_eq!(scalar("priority"), ScalarValue::Int(-2));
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
        url(2),
        TaskEntry {
            added_at: Timestamp(1),
        },
    );
    on_alice.save(&mut alice).unwrap();

    let mut on_bob = Project::load(&bob).unwrap();
    on_bob.tasks.insert(
        url(3),
        TaskEntry {
            added_at: Timestamp(2),
        },
    );
    on_bob.save(&mut bob).unwrap();

    alice.merge(&mut bob).unwrap();
    let merged = Project::load(&alice).unwrap();

    let urls: Vec<_> = merged.tasks.keys().copied().collect();
    assert_eq!(urls, [url(2), url(3)]);
    assert_eq!(merged.workflow, Project::default_workflow());
}

#[test]
fn urls_are_stored_as_plain_strings() {
    let mut project = Project::new("taskr", "TSK");
    project.add_task(url(2), Timestamp(1));
    let doc = project.new_doc().unwrap();
    let (_, tasks) = doc.get(ROOT, "tasks").unwrap().unwrap();
    let keys: Vec<_> = doc.keys(&tasks).collect();
    assert_eq!(keys, [url(2).to_string()]);

    let task = Task::new(PROJECT_URL, "t", "todo", Timestamp(0));
    let doc = task.new_doc().unwrap();
    assert_eq!(
        doc.get(ROOT, "project").unwrap().unwrap().0,
        Value::Scalar(std::borrow::Cow::Owned(ScalarValue::Str(
            PROJECT_URL.to_string().into()
        )))
    );
}

#[test]
fn a_malformed_url_fails_to_load() {
    let task = Task::new(PROJECT_URL, "t", "todo", Timestamp(0));
    let mut doc = task.new_doc().unwrap();
    doc.put(ROOT, "project", "automerge:nope").unwrap();
    assert!(matches!(
        Task::load(&doc),
        Err(taskr_model::Error::Hydrate(_))
    ));
}

// --- Schema evolution ------------------------------------------------------------------------

#[test]
fn a_task_written_without_meta_or_deadline_loads() {
    let mut task = Task::new(PROJECT_URL, "Old", "todo", Timestamp(0));
    task.external
        .insert("gh".into(), ExternalLink::pending_create());
    let mut doc = task.new_doc().unwrap();
    // A document from before `meta`, `deadline` and `external.*.{base,explicit}` existed.
    doc.delete(ROOT, "meta").unwrap();
    doc.delete(ROOT, "deadline").unwrap();
    let (_, external) = doc.get(ROOT, "external").unwrap().unwrap();
    let (_, gh) = doc.get(&external, "gh").unwrap().unwrap();
    doc.delete(&gh, "base").unwrap();
    doc.delete(&gh, "explicit").unwrap();
    assert_eq!(doc.get(ROOT, "meta").unwrap(), None);

    let loaded = Task::load(&doc).unwrap();
    assert!(loaded.meta.is_empty());
    assert_eq!(loaded.deadline, None);
    assert!(loaded.external["gh"].base.is_empty());
    assert_eq!(loaded, task);
}

#[test]
fn a_task_written_without_planning_fields_loads() {
    let task = Task::new(PROJECT_URL, "Old", "todo", Timestamp(0));
    let mut doc = task.new_doc().unwrap();
    // A document from before `estimate` and `pinned_start` existed.
    doc.delete(ROOT, "estimate").unwrap();
    doc.delete(ROOT, "pinned_start").unwrap();
    let loaded = Task::load(&doc).unwrap();
    assert_eq!(loaded.estimate, None);
    assert_eq!(loaded.pinned_start, None);
    assert_eq!(loaded, task);
}

#[test]
fn planning_fields_round_trip() {
    let mut task = Task::new(PROJECT_URL, "Plan me", "todo", Timestamp(0));
    task.estimate = Some(3);
    task.pinned_start = Some(Timestamp(1_800_000_000_000));
    assert_eq!(round_trip(&task), task);

    let mut project = Project::new("taskr", "TSK");
    project
        .set_planning(Planning {
            capacity: 2,
            workdays: vec![Weekday::Sun, Weekday::Mon],
            horizon_days: 14,
        })
        .unwrap();
    let back = round_trip(&project);
    assert_eq!(back, project);
    assert_eq!(back.planning().workdays, vec![Weekday::Mon, Weekday::Sun]);
}

#[test]
fn a_project_written_without_planning_loads_with_defaults() {
    let project = Project::new("Old", "OLD");
    let mut doc = project.new_doc().unwrap();
    doc.delete(ROOT, "planning").unwrap();
    let loaded = Project::load(&doc).unwrap();
    assert_eq!(loaded.planning, None);
    assert_eq!(loaded.planning(), Planning::default());
    assert_eq!(loaded, project);
}

#[test]
fn a_board_written_without_rules_or_limit_loads() {
    let mut board = Board::new(PROJECT_URL, "Old");
    board.components = vec![Component::Table {
        source: Source::Filter("ready:true".into()),
        columns: vec!["title".into()],
        sort: vec![],
        limit: None,
    }];
    let mut doc = board.new_doc().unwrap();
    doc.delete(ROOT, "rules").unwrap();
    let (_, components) = doc.get(ROOT, "components").unwrap().unwrap();
    let (_, component) = doc.get(&components, 0).unwrap().unwrap();
    let (_, table) = doc.get(&component, "table").unwrap().unwrap();
    doc.delete(&table, "limit").unwrap();

    assert_eq!(Board::load(&doc).unwrap(), board);
}

// --- Load, change, save ----------------------------------------------------------------------

/// A project document on two peers, each having added one task.
fn two_peers() -> (AutoCommit, AutoCommit) {
    let mut alice = Project::new("taskr", "TSK").new_doc().unwrap();
    let mut bob = alice.fork();
    Project::edit(&mut bob, |p| {
        p.add_task(url(3), Timestamp(3));
        Ok::<_, taskr_model::Error>(())
    })
    .unwrap();
    (alice, bob)
}

#[test]
fn saving_a_stale_struct_deletes_a_peers_entry() {
    let (mut alice, mut bob) = two_peers();
    // Alice loads, then receives Bob's task, then saves what she loaded: the hazard.
    let mut stale = Project::load(&alice).unwrap();
    alice.merge(&mut bob).unwrap();
    stale.add_task(url(2), Timestamp(2));
    stale.save(&mut alice).unwrap();

    let tasks: Vec<_> = Project::load(&alice).unwrap().tasks.into_keys().collect();
    assert_eq!(tasks, [url(2)], "Bob's task was deleted");
}

#[test]
fn edit_keeps_a_peers_entry() {
    let (mut alice, mut bob) = two_peers();
    alice.merge(&mut bob).unwrap();
    let added = Project::edit(&mut alice, |p| {
        Ok::<_, taskr_model::Error>(p.add_task(url(2), Timestamp(2)))
    })
    .unwrap();
    assert!(added);

    let tasks: Vec<_> = Project::load(&alice).unwrap().tasks.into_keys().collect();
    assert_eq!(tasks, [url(2), url(3)]);
}

#[test]
fn a_failed_edit_writes_nothing() {
    let mut doc = Project::new("taskr", "TSK").new_doc().unwrap();
    let heads = doc.get_heads();
    let result = Project::edit(&mut doc, |p| {
        p.add_task(url(2), Timestamp(2)); // changed, but then the edit fails
        p.remove_status("done")
    });
    assert!(matches!(result, Err(taskr_model::Error::LastStatus { .. })));
    assert_eq!(doc.get_heads(), heads);
    assert!(Project::load(&doc).unwrap().tasks.is_empty());

    // An edit that changes nothing makes no Automerge change either.
    Project::edit(&mut doc, |p| {
        Ok::<_, taskr_model::Error>(p.remove_task(url(9)))
    })
    .unwrap();
    assert_eq!(doc.get_heads(), heads);
}

#[test]
fn edit_with_commits_one_change_with_a_message() {
    let mut doc = Project::new("taskr", "TSK").new_doc().unwrap();
    Project::edit_with(
        &mut doc,
        automerge::transaction::CommitOptions::default().with_message("add tasks"),
        |p| {
            p.add_task(url(2), Timestamp(2));
            p.add_task(url(3), Timestamp(3));
            Ok::<_, taskr_model::Error>(())
        },
    )
    .unwrap();
    let changes = doc.get_changes(&[]);
    assert_eq!(changes.len(), 2, "new_doc's change and the edit's");
    assert_eq!(changes[1].message(), Some("add tasks"));
}

#[test]
fn a_stale_task_save_reverts_a_peers_edits_but_edit_keeps_them() {
    let mut task = Task::new(PROJECT_URL, "t", "todo", Timestamp(0));
    task.description = CollabText::new("first draft");
    let mut doc = task.new_doc().unwrap();
    let mut peer = doc.fork();
    let stale = Task::load(&doc).unwrap();
    Task::edit(&mut peer, |t| {
        t.set_description("second draft");
        t.add_tag("x")
    })
    .unwrap();
    doc.merge(&mut peer).unwrap();

    // The hazard: saving the stale struct makes the document match it again.
    let mut lossy = doc.fork();
    stale.save(&mut lossy).unwrap();
    let reverted = Task::load(&lossy).unwrap();
    assert_eq!(reverted.description.as_str(), "first draft");
    assert!(reverted.tags.is_empty());

    // `edit` loads the current state first, so the peer's changes stay.
    Task::edit(&mut doc, |t| t.set_title("t2", "me", Timestamp(1))).unwrap();
    let kept = Task::load(&doc).unwrap();
    assert_eq!(kept.description.as_str(), "second draft");
    assert!(kept.tags.contains_key("x"));
    assert_eq!(kept.title, "t2");
}

// --- Concurrent edits ------------------------------------------------------------------------

fn task_on_two_forks(task: &Task) -> (AutoCommit, AutoCommit) {
    let mut a = task.new_doc().unwrap();
    let b = a.fork();
    (a, b)
}

fn merged(a: &mut AutoCommit, b: &mut AutoCommit) -> Task {
    a.merge(b).unwrap();
    b.merge(a).unwrap();
    let (on_a, on_b) = (Task::load(a).unwrap(), Task::load(b).unwrap());
    assert_eq!(on_a, on_b, "both forks converge");
    on_a
}

#[test]
fn concurrent_description_edits_to_different_words_both_survive() {
    let mut task = Task::new(PROJECT_URL, "t", "todo", Timestamp(0));
    task.description = CollabText::new("the quick brown fox");
    let (mut a, mut b) = task_on_two_forks(&task);

    Task::edit(&mut a, |t| {
        t.set_description("the slow brown fox");
        Ok::<_, taskr_model::Error>(())
    })
    .unwrap();
    Task::edit(&mut b, |t| {
        t.set_description("the quick brown cat");
        Ok::<_, taskr_model::Error>(())
    })
    .unwrap();

    assert_eq!(
        merged(&mut a, &mut b).description.as_str(),
        "the slow brown cat"
    );
}

#[test]
fn concurrent_tags_and_fields_merge() {
    let project = Project::new("taskr", "TSK");
    let task = Task::new(PROJECT_URL, "Old title", "todo", Timestamp(0));
    let (mut a, mut b) = task_on_two_forks(&task);

    Task::edit(&mut a, |t| {
        t.add_tag("backend")?;
        t.set_status(&project, "doing", "alice", Timestamp(10))
    })
    .unwrap();
    Task::edit(&mut b, |t| {
        t.add_tag("urgent")?;
        t.set_title("New title", "bob", Timestamp(11))
    })
    .unwrap();

    let task = merged(&mut a, &mut b);
    assert_eq!(task.status, "doing");
    assert_eq!(task.title, "New title");
    let tags: Vec<_> = task.tags.keys().map(String::as_str).collect();
    assert_eq!(tags, ["backend", "urgent"]);
    // Both history entries survive: concurrent appends to a list.
    let mut fields: Vec<_> = task.history.iter().map(|h| h.field.as_str()).collect();
    fields.sort();
    assert_eq!(fields, ["status", "title"]);
}

#[test]
fn concurrent_claims_leave_exactly_one_winner() {
    for expired_claim in [false, true] {
        let mut task = Task::new(PROJECT_URL, "t", "todo", Timestamp(0));
        if expired_claim {
            // A stale lease that both claimers take over.
            task.claim("old-worker", Timestamp(5), Timestamp(0))
                .unwrap();
        }
        let (mut a, mut b) = task_on_two_forks(&task);
        let now = Timestamp(10);

        Task::edit(&mut a, |t| t.claim("agent-a", Timestamp(100), now)).unwrap();
        Task::edit(&mut b, |t| t.claim("agent-b", Timestamp(200), now)).unwrap();

        let claim = merged(&mut a, &mut b).claim.expect("a claim survives");
        // One whole claim wins: never one agent's name with the other's deadline.
        assert!(
            claim
                == Claim {
                    by: "agent-a".into(),
                    until: Timestamp(100)
                }
                || claim
                    == Claim {
                        by: "agent-b".into(),
                        until: Timestamp(200)
                    },
            "{claim:?}"
        );
    }
}

#[test]
fn concurrent_claims_resolve_to_the_lowest_holder_name() {
    // Whichever value Automerge shows, the lowest name wins, on both forks and in both orders.
    for (first, second) in [("alice", "bob"), ("bob", "alice")] {
        let task = Task::new(PROJECT_URL, "t", "todo", Timestamp(0));
        let (mut a, mut b) = task_on_two_forks(&task);
        let now = Timestamp(10);
        Task::edit(&mut a, |t| t.claim(first, Timestamp(100), now)).unwrap();
        Task::edit(&mut b, |t| t.claim(second, Timestamp(200), now)).unwrap();
        let claim = merged(&mut a, &mut b).claim.expect("a claim survives");
        assert_eq!(claim.by, "alice");
        assert_eq!(taskr_model::concurrent_claims(&a).len(), 2);

        // The loser can't take it over while the winner's lease runs; the winner renews.
        assert!(Task::edit(&mut b, |t| t.claim("bob", Timestamp(300), now)).is_err());
        Task::edit(&mut a, |t| t.claim("alice", Timestamp(300), now)).unwrap();
        b.merge(&mut a).unwrap();
        let claim = Task::load(&b).unwrap().claim.unwrap();
        assert_eq!((claim.by.as_str(), claim.until), ("alice", Timestamp(300)));
    }

    // A claim beats a concurrent release, and the same holder twice keeps the later lease.
    let earlier = Claim {
        by: "x".into(),
        until: Timestamp(1),
    };
    let later = Claim {
        by: "x".into(),
        until: Timestamp(2),
    };
    assert!(later.wins_over(&earlier) && !earlier.wins_over(&later));
    let mut task = Task::new(PROJECT_URL, "t", "todo", Timestamp(0));
    task.claim("old", Timestamp(5), Timestamp(0)).unwrap();
    let (mut a, mut b) = task_on_two_forks(&task);
    Task::edit(&mut a, |t| t.release("old")).unwrap();
    Task::edit(&mut b, |t| t.claim("new", Timestamp(100), Timestamp(10))).unwrap();
    assert_eq!(merged(&mut a, &mut b).claim.unwrap().by, "new");
}

/// `Text::update` diffs the old and new strings; check its offsets line up with Automerge's text
/// indexing once multi-byte characters (accents, emoji) come before the edited span.
#[test]
fn description_edits_after_multibyte_characters() {
    let edit = |doc: &mut AutoCommit, text: &str| {
        Task::edit(doc, |t| {
            t.set_description(text);
            Ok::<_, taskr_model::Error>(())
        })
        .unwrap();
    };

    // A single fork: replacing a word after accents and emoji.
    let mut task = Task::new(PROJECT_URL, "t", "todo", Timestamp(0));
    task.description = CollabText::new("café 🎉 the quick fox");
    let mut doc = task.new_doc().unwrap();
    edit(&mut doc, "café 🎉 the slow fox");
    assert_eq!(
        Task::load(&doc).unwrap().description.as_str(),
        "café 🎉 the slow fox"
    );
    edit(&mut doc, "café 🎉🚀 the slow fox — ñ");
    assert_eq!(
        Task::load(&doc).unwrap().description.as_str(),
        "café 🎉🚀 the slow fox — ñ"
    );

    // Two forks editing different words around multi-byte characters.
    let (mut a, mut b) = task_on_two_forks(&task);
    edit(&mut a, "café 🎉 the slow fox");
    edit(&mut b, "café 🎉 the quick 🦊");
    assert_eq!(
        merged(&mut a, &mut b).description.as_str(),
        "café 🎉 the slow 🦊"
    );
}
