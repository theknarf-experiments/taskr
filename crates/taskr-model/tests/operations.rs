//! Domain operations on projects and tasks: happy paths, refusals and history.

use std::collections::BTreeMap;

use taskr_model::{
    DocUrl, Error, ExternalState, HistoryEntry, Link, LinkKind, MAX_ESTIMATE, Planning, Position,
    Project, Status, StatusCategory, Task, Timestamp, Weekday, check_dependency,
};

fn url(n: u8) -> DocUrl {
    DocUrl::from_bytes([n; 16])
}

fn ids(project: &Project) -> Vec<&str> {
    project.workflow.iter().map(|s| s.id.as_str()).collect()
}

fn task() -> Task {
    Task::new(url(1), "Title", "todo", Timestamp(0))
}

// --- Workflow --------------------------------------------------------------------------------

#[test]
fn looks_up_statuses() {
    let project = Project::new("taskr", "TSK");
    assert_eq!(project.status("doing").unwrap().name, "Doing");
    assert!(project.status("nope").is_none());
    let done: Vec<_> = project
        .statuses_in(StatusCategory::Done)
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(done, ["done"]);
    let cancelled: Vec<_> = project
        .statuses_in(StatusCategory::Cancelled)
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(cancelled, ["cancelled"]);
    project.validate().unwrap();
}

#[test]
fn adds_statuses_at_a_position() {
    let mut project = Project::new("taskr", "TSK");
    let review = Status::new("review", "Review", StatusCategory::Active);
    project
        .add_status(review, Position::After("doing"))
        .unwrap();
    project
        .add_status(
            Status::new("backlog", "Backlog", StatusCategory::Todo),
            Position::First,
        )
        .unwrap();
    project
        .add_status(
            Status::new("wont_do", "Won't do", StatusCategory::Cancelled),
            Position::Last,
        )
        .unwrap();
    assert_eq!(
        ids(&project),
        [
            "backlog",
            "todo",
            "doing",
            "review",
            "done",
            "cancelled",
            "wont_do"
        ]
    );
    project.validate().unwrap();
}

#[test]
fn refuses_bad_statuses() {
    let mut project = Project::new("taskr", "TSK");
    let status = |id: &str| Status::new(id, "Name", StatusCategory::Active);

    assert!(matches!(
        project.add_status(status("doing"), Position::Last),
        Err(Error::DuplicateStatus(id)) if id == "doing"
    ));
    for bad in ["", "In Review", "-x", "Review", "a.b"] {
        assert!(
            matches!(
                project.add_status(status(bad), Position::Last),
                Err(Error::InvalidStatusId(_))
            ),
            "{bad:?}"
        );
    }
    assert!(matches!(
        project.add_status(status("qa"), Position::After("nope")),
        Err(Error::UnknownStatus(_))
    ));
    assert!(matches!(
        project.add_status(
            Status::new("qa", " ", StatusCategory::Active),
            Position::Last
        ),
        Err(Error::Empty("status name"))
    ));
    assert_eq!(project.workflow, Project::default_workflow());
}

#[test]
fn removes_statuses_but_keeps_the_last_done_one() {
    let mut project = Project::new("taskr", "TSK");
    assert_eq!(project.remove_status("doing").unwrap().id, "doing");
    assert_eq!(project.remove_status("todo").unwrap().id, "todo");
    assert!(matches!(
        project.remove_status("done"),
        Err(Error::LastStatus { id, category: StatusCategory::Done }) if id == "done"
    ));
    assert!(matches!(
        project.remove_status("nope"),
        Err(Error::UnknownStatus(_))
    ));

    // With a second done status, either can go.
    project
        .add_status(
            Status::new("shipped", "Shipped", StatusCategory::Done),
            Position::Last,
        )
        .unwrap();
    project.remove_status("done").unwrap();
    assert_eq!(ids(&project), ["cancelled", "shipped"]);
}

#[test]
fn renames_and_moves_statuses() {
    let mut project = Project::new("taskr", "TSK");
    project.rename_status("doing", "In progress").unwrap();
    assert_eq!(project.status("doing").unwrap().name, "In progress");
    assert!(matches!(
        project.rename_status("nope", "x"),
        Err(Error::UnknownStatus(_))
    ));
    assert!(matches!(
        project.rename_status("doing", ""),
        Err(Error::Empty(_))
    ));

    project.move_status("done", Position::First).unwrap();
    assert_eq!(ids(&project), ["done", "todo", "doing", "cancelled"]);
    project
        .move_status("done", Position::After("todo"))
        .unwrap();
    assert_eq!(ids(&project), ["todo", "done", "doing", "cancelled"]);
    project.move_status("todo", Position::Last).unwrap();
    assert_eq!(ids(&project), ["done", "doing", "cancelled", "todo"]);
    project
        .move_status("todo", Position::After("todo"))
        .unwrap();
    assert_eq!(ids(&project), ["done", "doing", "cancelled", "todo"]);

    assert!(matches!(
        project.move_status("todo", Position::After("nope")),
        Err(Error::UnknownStatus(_))
    ));
    assert!(matches!(
        project.move_status("nope", Position::First),
        Err(Error::UnknownStatus(_))
    ));
    assert_eq!(ids(&project), ["done", "doing", "cancelled", "todo"]);
}

#[test]
fn validate_catches_merged_duplicates_and_empty_workflows() {
    let mut project = Project::new("taskr", "TSK");
    project
        .workflow
        .push(Status::new("todo", "Again", StatusCategory::Todo));
    assert!(matches!(project.validate(), Err(Error::DuplicateStatus(_))));
    project.workflow.clear();
    assert!(matches!(project.validate(), Err(Error::EmptyWorkflow)));
}

// --- Membership ------------------------------------------------------------------------------

#[test]
fn adds_and_removes_tasks_and_boards() {
    let mut project = Project::new("taskr", "TSK");
    assert!(project.add_task(url(2), Timestamp(5)));
    assert!(!project.add_task(url(2), Timestamp(6)), "idempotent");
    assert_eq!(project.tasks[&url(2)].added_at, Timestamp(5));
    assert!(project.remove_task(url(2)));
    assert!(!project.remove_task(url(2)));

    project.add_board(url(3), "Sprint").unwrap();
    project.add_board(url(3), "Sprint 2").unwrap();
    assert_eq!(project.boards[&url(3)].name, "Sprint 2");
    assert!(matches!(
        project.add_board(url(4), " "),
        Err(Error::Empty(_))
    ));
    assert!(project.remove_board(url(3)));
    assert!(!project.remove_board(url(3)));
}

// --- Tracked fields --------------------------------------------------------------------------

#[test]
fn set_status_validates_and_records_history() {
    let project = Project::new("taskr", "TSK");
    let mut task = task();

    assert!(
        task.set_status(&project, "doing", "alice", Timestamp(10))
            .unwrap()
    );
    assert!(
        !task
            .set_status(&project, "doing", "alice", Timestamp(11))
            .unwrap()
    );
    assert!(matches!(
        task.set_status(&project, "nope", "alice", Timestamp(12)),
        Err(Error::UnknownStatus(_))
    ));
    assert_eq!(task.status, "doing");
    assert_eq!(
        task.history,
        [HistoryEntry {
            at: Timestamp(10),
            by: "alice".into(),
            field: "status".into(),
            from: Some("todo".into()),
            to: Some("doing".into()),
        }]
    );
}

#[test]
fn tracked_fields_record_history() {
    let mut task = task();
    let at = Timestamp(1);

    assert!(task.set_title("  New  ", "a", at).unwrap());
    assert_eq!(task.title, "New");
    assert!(!task.set_title("New", "a", at).unwrap());
    assert!(matches!(
        task.set_title(" ", "a", at),
        Err(Error::Empty("title"))
    ));

    assert!(task.set_assignee(Some("bob"), "a", at).unwrap());
    assert!(!task.set_assignee(Some(" bob "), "a", at).unwrap());
    assert!(matches!(
        task.set_assignee(Some(""), "a", at),
        Err(Error::Empty("assignee"))
    ));
    assert!(task.set_assignee(None, "a", at).unwrap());

    assert!(task.set_priority(Some(10), "a", at));
    assert!(!task.set_priority(Some(10), "a", at));
    assert!(task.set_priority(None, "a", at));

    assert!(task.set_deadline(Some(Timestamp(1_000)), "a", at));
    assert!(!task.set_deadline(Some(Timestamp(1_000)), "a", at));
    assert!(task.set_deadline(None, "a", at));

    let changes: Vec<_> = task
        .history
        .iter()
        .map(|h| (h.field.as_str(), h.from.as_deref(), h.to.as_deref()))
        .collect();
    assert_eq!(
        changes,
        [
            ("title", Some("Title"), Some("New")),
            ("assignee", None, Some("bob")),
            ("assignee", Some("bob"), None),
            ("priority", None, Some("10")),
            ("priority", Some("10"), None),
            ("deadline", None, Some("1000")),
            ("deadline", Some("1000"), None),
        ]
    );
}

#[test]
fn set_description_updates_the_text() {
    let mut task = task();
    task.set_description("hello");
    assert_eq!(task.description.as_str(), "hello");
}

// --- Tags, links, meta -----------------------------------------------------------------------

#[test]
fn tags_are_normalized() {
    let mut task = task();
    assert!(task.add_tag(" Backend ").unwrap());
    assert!(!task.add_tag("backend").unwrap());
    assert!(matches!(task.add_tag("  "), Err(Error::Empty("tag"))));
    assert!(matches!(task.add_tag("a b"), Err(Error::InvalidTag(_))));
    assert!(matches!(task.add_tag("a,b"), Err(Error::InvalidTag(_))));
    assert_eq!(task.tags, BTreeMap::from([("backend".into(), true)]));

    assert!(task.remove_tag("BACKEND").unwrap());
    assert!(!task.remove_tag("backend").unwrap());
}

#[test]
fn links_are_deduplicated_by_kind_and_reference() {
    let mut task = task();
    let link = |kind, reference: &str, note: Option<&str>| Link {
        kind,
        reference: reference.into(),
        note: note.map(Into::into),
    };
    assert!(task.add_link(link(LinkKind::Commit, "abc", None)).unwrap());
    assert!(
        !task
            .add_link(link(LinkKind::Commit, "abc", Some("again")))
            .unwrap()
    );
    assert!(task.add_link(link(LinkKind::Url, "abc", None)).unwrap());
    assert!(matches!(
        task.add_link(link(LinkKind::File, " ", None)),
        Err(Error::Empty(_))
    ));
    assert_eq!(task.links.len(), 2);
}

#[test]
fn meta_values_are_set_and_removed() {
    let mut task = task();
    task.set_meta(" agent.run ", "7").unwrap();
    task.set_meta("agent.run", "8").unwrap();
    assert_eq!(
        task.meta,
        BTreeMap::from([("agent.run".into(), "8".into())])
    );
    assert!(matches!(task.set_meta(" ", "x"), Err(Error::Empty(_))));
    assert!(task.remove_meta("agent.run"));
    assert!(!task.remove_meta("agent.run"));
}

// --- Dependencies ----------------------------------------------------------------------------

#[test]
fn dependencies_reject_self() {
    let mut task = task();
    assert!(task.add_dependency(url(2), url(3)).unwrap());
    assert!(!task.add_dependency(url(2), url(3)).unwrap());
    assert!(matches!(
        task.add_dependency(url(2), url(2)),
        Err(Error::SelfDependency)
    ));
    assert!(task.remove_dependency(url(3)));
    assert!(!task.remove_dependency(url(3)));
}

#[test]
fn check_dependency_finds_cycles() {
    // 2 -> 3 -> 4, and 5 -> 3.
    let graph = BTreeMap::from([
        (url(2), vec![url(3)]),
        (url(3), vec![url(4)]),
        (url(5), vec![url(3)]),
    ]);
    let deps_of = |u: DocUrl| graph.get(&u).cloned().unwrap_or_default();

    // 4 -> 2 would close 4 -> 2 -> 3 -> 4.
    match check_dependency(url(4), url(2), deps_of) {
        Err(Error::Cycle { path }) => assert_eq!(path, [url(4), url(2), url(3), url(4)]),
        other => panic!("{other:?}"),
    }
    match check_dependency(url(3), url(2), deps_of) {
        Err(Error::Cycle { path }) => assert_eq!(path, [url(3), url(2), url(3)]),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        check_dependency(url(2), url(2), deps_of),
        Err(Error::SelfDependency)
    ));
    // Diamonds and unknown tasks are fine.
    check_dependency(url(5), url(2), deps_of).unwrap();
    check_dependency(url(2), url(5), deps_of).unwrap();
    check_dependency(url(9), url(8), deps_of).unwrap();
}

// --- Claims ----------------------------------------------------------------------------------

#[test]
fn claims_are_leases() {
    let mut task = task();
    let (t10, t20, t30) = (Timestamp(10), Timestamp(20), Timestamp(30));

    assert_eq!(task.claim_holder(t10), None);
    task.claim("a", t20, t10).unwrap();
    assert_eq!(task.claim_holder(t10), Some("a"));

    // Someone else is refused while the lease is live; the holder renews.
    assert!(matches!(
        task.claim("b", t30, t10),
        Err(Error::ClaimedBy { by, until }) if by == "a" && until == t20
    ));
    task.claim("a", t30, t10).unwrap();
    assert_eq!(task.claim.as_ref().unwrap().until, t30);

    // Expired: no holder, and anyone may claim.
    assert_eq!(task.claim_holder(t30), None);
    task.claim("b", Timestamp(40), t30).unwrap();
    assert_eq!(task.claim_holder(t30), Some("b"));

    assert!(matches!(task.claim("b", t10, t30), Err(Error::ClaimInPast)));
}

#[test]
fn release_only_by_the_holder() {
    let mut task = task();
    assert!(!task.release("a").unwrap());
    task.claim("a", Timestamp(20), Timestamp(10)).unwrap();
    assert!(matches!(task.release("b"), Err(Error::ClaimedBy { .. })));
    assert!(task.release("a").unwrap());
    assert_eq!(task.claim, None);
}

// --- External links --------------------------------------------------------------------------

#[test]
fn external_link_states() {
    let mut task = task();
    task.mark_external_pending_create("gh");
    assert_eq!(task.external["gh"].state, ExternalState::PendingCreate);

    task.mark_external_linked(
        "gh",
        "#42",
        "I_42",
        Some("https://github.com/o/r/issues/42".into()),
        Timestamp(5),
    );
    let link = &task.external["gh"];
    assert_eq!(link.state, ExternalState::Linked);
    assert_eq!(link.key.as_deref(), Some("#42"));
    assert_eq!(link.synced_at, Some(Timestamp(5)));

    task.mark_external_detached("gh").unwrap();
    assert_eq!(task.external["gh"].state, ExternalState::Detached);
    assert_eq!(task.external["gh"].key.as_deref(), Some("#42"));
    assert!(matches!(
        task.mark_external_detached("jira"),
        Err(Error::UnknownExternal(_))
    ));
}

// --- Planning --------------------------------------------------------------------------------

#[test]
fn estimates_are_validated_and_recorded() {
    let mut t = task();
    let at = Timestamp(5);
    assert!(t.set_estimate(Some(4), "ann", at).unwrap());
    assert!(!t.set_estimate(Some(4), "ann", at).unwrap());
    assert!(matches!(
        t.set_estimate(Some(0), "ann", at),
        Err(Error::InvalidEstimate(0))
    ));
    assert!(t.set_estimate(Some(MAX_ESTIMATE + 1), "ann", at).is_err());
    assert_eq!(t.estimate, Some(4));
    assert!(t.set_estimate(None, "bob", at).unwrap());
    let fields: Vec<_> = t
        .history
        .iter()
        .map(|h| (h.field.as_str(), h.from.as_deref(), h.to.as_deref()))
        .collect();
    assert_eq!(
        fields,
        [("estimate", None, Some("4")), ("estimate", Some("4"), None)]
    );
}

#[test]
fn pins_are_recorded() {
    let mut t = task();
    assert!(t.set_pinned_start(Some(Timestamp(1000)), "ann", Timestamp(1)));
    assert!(!t.set_pinned_start(Some(Timestamp(1000)), "ann", Timestamp(2)));
    assert!(t.set_pinned_start(None, "ann", Timestamp(3)));
    assert_eq!(t.pinned_start, None);
    let last = t.history.last().unwrap();
    assert_eq!(last.field, "pinned_start");
    assert_eq!(last.from.as_deref(), Some("1000"));
    assert_eq!(last.to, None);
}

#[test]
fn planning_settings_are_validated() {
    let mut p = Project::new("taskr", "TSK");
    assert_eq!(p.planning(), Planning::default());
    assert_eq!(p.planning().capacity, 1);
    let bad = |f: fn(&mut Planning)| {
        let mut planning = Planning::default();
        f(&mut planning);
        planning
    };
    let mut p2 = p.clone();
    assert!(p2.set_planning(bad(|s| s.capacity = 0)).is_err());
    assert!(p2.set_planning(bad(|s| s.horizon_days = 0)).is_err());
    assert!(p2.set_planning(bad(|s| s.workdays.clear())).is_err());
    assert_eq!(p2, p, "refused settings change nothing");

    let settings = Planning {
        capacity: 3,
        workdays: vec![Weekday::Fri, Weekday::Mon, Weekday::Mon],
        horizon_days: 10,
    };
    assert!(p.set_planning(settings.clone()).unwrap());
    assert!(!p.set_planning(settings).unwrap());
    assert_eq!(p.planning().workdays, [Weekday::Mon, Weekday::Fri]);
    assert_eq!("Tuesday".parse::<Weekday>().unwrap(), Weekday::Tue);
    assert!("someday".parse::<Weekday>().is_err());
}
