//! taskr-external against the local Jira fake (Cloud and Server): pulling, incremental pulls in
//! the user's time zone, pushing through transitions, publishing with the issue property, and
//! credentials. No test talks to a real Jira.

use taskr_external::auth::{Token, TokenSource};
use taskr_external::config::Deployment;
use taskr_external::http::{Auth, Client};
use taskr_external::mirror::Field;
use taskr_external::mock_jira::MockJira;
use taskr_external::pull::{PullOptions, PullReport, local_differences, sync};
use taskr_external::{ExternalConfig, JiraConfig, Tracker, jira, write};
use taskr_model::{
    DocUrl, ExternalState, Position, Project, Status, StatusCategory, Task, Timestamp,
};
use taskr_sync::Repo;
use tempfile::TempDir;

const KEY: &str = "ABC";

struct Store {
    _dir: TempDir,
    repo: Repo,
}

impl Store {
    fn project(&self) -> Project {
        self.repo
            .get::<Project>(self.project_url())
            .unwrap()
            .unwrap()
    }

    fn project_url(&self) -> DocUrl {
        self.repo
            .list()
            .unwrap()
            .into_iter()
            .find(|u| self.repo.get::<Project>(*u).is_ok_and(|p| p.is_some()))
            .unwrap()
    }

    fn tasks(&self) -> Vec<(DocUrl, Task)> {
        self.project()
            .tasks
            .keys()
            .map(|&u| (u, self.repo.get::<Task>(u).unwrap().unwrap()))
            .collect()
    }

    fn task_by_title(&self, title: &str) -> (DocUrl, Task) {
        self.tasks()
            .into_iter()
            .find(|(_, t)| t.title == title)
            .unwrap_or_else(|| panic!("no task titled {title}"))
    }

    fn cfg(&self) -> JiraConfig {
        match ExternalConfig::of(&self.project(), "jira").unwrap() {
            ExternalConfig::Jira(c) => c,
            other => panic!("{other:?}"),
        }
    }
}

/// A store with a project (with a `review` status) and external `jira` on the mock.
fn setup(mock: &MockJira, cloud: bool, f: impl FnOnce(&mut JiraConfig)) -> Store {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::open(dir.path().join("store")).unwrap();
    let mut project = Project::new("Widgets", "WID");
    project
        .add_status(
            Status::new("review", "Review", StatusCategory::Active),
            Position::After("doing"),
        )
        .unwrap();
    let mut cfg = JiraConfig::new(&mock.url(), KEY).unwrap();
    cfg.deployment = if cloud {
        Deployment::Cloud
    } else {
        Deployment::Server
    };
    f(&mut cfg);
    project.externals.insert("jira".into(), cfg.to_external());
    repo.create_value(&project).unwrap();
    Store { _dir: dir, repo }
}

fn client(mock: &MockJira) -> Client {
    Client::jira(
        &mock.url(),
        Auth::Basic {
            user: "me@acme.io".into(),
            token: Token::new("tok", TokenSource::Given),
        },
    )
}

fn pull(store: &Store, mock: &MockJira, full: bool) -> PullReport {
    sync(
        &store.repo,
        store.project_url(),
        "jira",
        &client(mock),
        &PullOptions {
            full,
            now: Timestamp::now(),
        },
    )
    .unwrap()
}

fn searches(mock: &MockJira) -> Vec<String> {
    mock.requests()
        .into_iter()
        .filter(|r| r.path.contains("/search"))
        .map(|r| r.path)
        .collect()
}

#[test]
fn the_first_pull_imports_issues_in_scope_on_cloud() {
    let mock = MockJira::cloud();
    mock.add_user("557058:ada", "ada", "Ada Lovelace");
    mock.add_issue(KEY, "Open one", |i| {
        i.description = Some("Body\r\nline two".into());
        i.labels = vec!["Backend".into()];
        i.assignee = Some("557058:ada".into());
        i.duedate = Some("2027-03-01".into());
    });
    mock.add_issue(KEY, "Started", |i| i.set_status("In Progress", None));
    mock.add_issue(KEY, "Finished", |i| i.set_status("Done", None));
    mock.add_issue("OTHER", "Elsewhere", |_| {});
    mock.set_page_size(1);
    mock.require_auth("Basic bWVAYWNtZS5pbzp0b2s="); // me@acme.io:tok

    let store = setup(&mock, true, |_| {});
    let report = pull(&store, &mock, false);
    assert_eq!((report.created, report.skipped), (2, 0), "{report:?}");
    assert!(report.full);
    assert_eq!(report.repo, "ABC @ 127.0.0.1");

    let (_, task) = store.task_by_title("Open one");
    assert_eq!(task.description.as_str(), "Body\nline two");
    assert_eq!(task.status, "todo");
    assert_eq!(task.tags.keys().cloned().collect::<Vec<_>>(), ["backend"]);
    assert_eq!(task.assignee.as_deref(), Some("Ada Lovelace"));
    assert_eq!(task.deadline, jira::parse_due("2027-03-01"));
    let link = &task.external["jira"];
    assert_eq!(link.key.as_deref(), Some("ABC-1"));
    assert_eq!(link.id.as_deref(), Some("10001"));
    assert_eq!(
        link.url.as_deref(),
        Some(format!("{}/browse/ABC-1", mock.url()).as_str())
    );
    assert_eq!(store.task_by_title("Started").1.status, "doing");

    // Cloud's enhanced search, paged by token; nothing written.
    let s = searches(&mock);
    assert!(
        s.iter().all(|p| p.starts_with("/rest/api/2/search/jql?")),
        "{s:?}"
    );
    assert!(
        s.iter().any(|p| p.contains("nextPageToken=page-1")),
        "{s:?}"
    );
    assert!(mock.writes().is_empty());
}

#[test]
fn server_pages_by_start_at_and_include_closed_imports_done_issues() {
    let mock = MockJira::server();
    mock.add_issue(KEY, "Open", |_| {});
    mock.add_issue(KEY, "Done", |i| i.set_status("Done", None));
    mock.add_issue(KEY, "Dropped", |i| i.set_status("Closed", Some("Won't Do")));
    mock.set_page_size(2);
    let store = setup(&mock, false, |c| c.include_closed = true);
    let report = pull(&store, &mock, false);
    assert_eq!(report.created, 3);
    assert_eq!(store.task_by_title("Done").1.status, "done");
    assert_eq!(store.task_by_title("Dropped").1.status, "cancelled");
    let s = searches(&mock);
    assert!(
        s.iter().all(|p| p.starts_with("/rest/api/2/search?")),
        "{s:?}"
    );
    assert!(s.iter().any(|p| p.contains("startAt=2")), "{s:?}");
}

#[test]
fn incremental_pulls_use_the_users_time_zone_and_keep_local_edits() {
    let mock = MockJira::cloud();
    mock.set_time_zone("Europe/Oslo");
    mock.add_issue(KEY, "First", |_| {});
    mock.add_issue(KEY, "Second", |_| {});
    let store = setup(&mock, true, |_| {});
    pull(&store, &mock, false);
    let (url, _) = store.task_by_title("First");

    // A local edit stays while Jira's title doesn't change.
    let project = store.project();
    store
        .repo
        .edit::<Task, _>(url, |t| {
            t.set_title("Local title", "me", Timestamp(1)).map(|_| ())?;
            t.set_status(&project, "review", "me", Timestamp(1))
                .map(|_| ())
        })
        .unwrap();

    mock.tick(30);
    mock.update_issue("ABC-2", |i| i.summary = "Second, renamed".into());
    mock.clear_log();
    let report = pull(&store, &mock, false);
    assert!(!report.full);
    assert_eq!(report.updated, 1, "{report:?}");
    assert_eq!(store.task_by_title("Local title").1.status, "review");
    store.task_by_title("Second, renamed");
    assert_eq!(
        local_differences(&store.task_by_title("Local title").1, "jira"),
        [Field::Title, Field::Status]
    );

    // The JQL date is the newest update minus the overlap, in Oslo time (UTC+1 in January).
    let s = searches(&mock);
    assert_eq!(s.len(), 1, "{s:?}");
    let jql = taskr_external::mock::query_params(s[0].split_once('?').unwrap().1)["jql"].clone();
    // Issue 2 was created at minute 3 (00:03Z): since = 23:53Z the day before = 00:53 Oslo.
    assert!(jql.contains("updated >= \"2026/01/01 00:53\""), "{jql}");
    assert!(
        !jql.contains("statusCategory"),
        "incremental lists every state: {jql}"
    );

    // Jira closes the first as won't do: the next pull overwrites the local status.
    mock.tick(5);
    mock.update_issue("ABC-1", |i| i.set_status("Closed", Some("Won't Do")));
    let report = pull(&store, &mock, false);
    assert_eq!(report.updated, 1);
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    assert_eq!(task.status, "cancelled");
    assert_eq!(task.title, "Local title", "the title didn't change in Jira");
}

#[test]
fn full_pulls_detach_deleted_and_out_of_scope_issues() {
    let mock = MockJira::cloud();
    mock.add_issue(KEY, "Keep", |i| i.labels = vec!["backend".into()]);
    mock.add_issue(KEY, "Delete me", |i| i.labels = vec!["backend".into()]);
    mock.add_issue(KEY, "Relabel me", |i| i.labels = vec!["backend".into()]);
    mock.add_issue(KEY, "Close me", |i| i.labels = vec!["backend".into()]);
    mock.add_issue(KEY, "Not mine", |_| {});
    let store = setup(&mock, true, |c| c.jql = Some("labels = backend".into()));
    assert_eq!(pull(&store, &mock, false).created, 4);

    mock.delete_issue("ABC-2");
    mock.update_issue("ABC-3", |i| i.labels.clear());
    mock.update_issue("ABC-4", |i| i.set_status("Done", None));
    let report = pull(&store, &mock, true);
    assert_eq!(report.detached, 2, "{report:?}");
    for title in ["Delete me", "Relabel me"] {
        assert_eq!(
            store.task_by_title(title).1.external["jira"].state,
            ExternalState::Detached
        );
    }
    assert_eq!(store.task_by_title("Close me").1.status, "done");
    assert_eq!(
        store.task_by_title("Keep").1.external["jira"].state,
        ExternalState::Linked
    );
    // Missing issues are fetched by id, not key.
    assert!(
        mock.requests()
            .iter()
            .any(|r| r.path.starts_with("/rest/api/2/issue/10002?"))
    );
}

#[test]
fn push_edits_fields_and_moves_the_status_through_a_transition() {
    let mock = MockJira::cloud();
    mock.add_user("557058:ada", "ada", "Ada Lovelace");
    mock.add_issue(KEY, "Title", |i| i.labels = vec!["Backend".into()]);
    let store = setup(&mock, true, |_| {});
    pull(&store, &mock, false);
    let (url, _) = store.task_by_title("Title");
    let project = store.project();
    store
        .repo
        .edit::<Task, _>(url, |t| {
            t.set_title("New title", "me", Timestamp(1))?;
            t.set_description("New body");
            t.add_tag("ui")?;
            t.set_assignee(Some("ada lovelace"), "me", Timestamp(1))?;
            t.set_deadline(jira::parse_due("2027-05-01"), "me", Timestamp(1));
            t.set_status(&project, "cancelled", "me", Timestamp(1))
                .map(|_| ())
        })
        .unwrap();

    let c = client(&mock);
    let tracker = Tracker::new(ExternalConfig::Jira(store.cfg()), &c);
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    let item = tracker.fetch(&project, "ABC-1", "10001").unwrap();
    mock.clear_log();
    let plan = tracker
        .plan_push(&project, &task, &item, &tracker.pushable())
        .unwrap();
    assert!(mock.writes().is_empty(), "planning only reads");
    let fields: Vec<&str> = plan.changes.iter().map(|c| c.field).collect();
    assert_eq!(
        fields,
        [
            "title",
            "description",
            "status",
            "tags",
            "assignee",
            "deadline"
        ]
    );
    assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
    assert_eq!(plan.request["transition"]["resolution"], "Won't Do");
    assert_eq!(
        plan.request["fields"]["labels"],
        serde_json::json!(["Backend", "ui"])
    );

    let answer = tracker.push(&project, &plan).unwrap();
    let issue = mock.issue("ABC-1");
    assert_eq!(issue.summary, "New title");
    assert_eq!(issue.description.as_deref(), Some("New body"));
    assert_eq!(issue.labels, ["Backend", "ui"]);
    assert_eq!(issue.assignee.as_deref(), Some("557058:ada"));
    assert_eq!(issue.duedate.as_deref(), Some("2027-05-01"));
    assert_eq!(
        (issue.category.as_str(), issue.resolution.as_deref()),
        ("done", Some("Won't Do"))
    );
    let writes: Vec<String> = mock
        .writes()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        writes,
        [
            "PUT /rest/api/2/issue/ABC-1",
            "POST /rest/api/2/issue/ABC-1/transitions"
        ]
    );

    // Absorbing the answer: the base moves, nothing differs any more.
    write::absorb_item(
        &store.repo,
        url,
        &project,
        "jira",
        &answer,
        false,
        Timestamp(2),
    )
    .unwrap();
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    assert!(
        local_differences(&task, "jira").is_empty(),
        "{:?}",
        task.external["jira"].base
    );
    assert_eq!(task.assignee.as_deref(), Some("Ada Lovelace"));
    // And the next pull changes nothing.
    assert_eq!(pull(&store, &mock, true).updated, 0);
}

#[test]
fn push_skips_what_jira_cant_take() {
    let mock = MockJira::server();
    mock.add_issue(KEY, "Title", |_| {});
    let store = setup(&mock, false, |c| {
        c.add_status("In Review=review").unwrap();
    });
    pull(&store, &mock, false);
    let (url, _) = store.task_by_title("Title");
    let project = store.project();
    store
        .repo
        .edit::<Task, _>(url, |t| {
            t.set_assignee(Some("nobody"), "me", Timestamp(1))?;
            t.set_status(&project, "review", "me", Timestamp(1))
                .map(|_| ())
        })
        .unwrap();
    let c = client(&mock);
    let tracker = Tracker::new(ExternalConfig::Jira(store.cfg()), &c);
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    let item = tracker.fetch(&project, "ABC-1", "10001").unwrap();
    let plan = tracker
        .plan_push(&project, &task, &item, &[Field::Status, Field::Assignee])
        .unwrap();
    assert!(plan.is_empty());
    let notes: Vec<String> = plan.skipped.iter().filter_map(|c| c.note.clone()).collect();
    assert!(
        notes[0].contains("In Review"),
        "no In Review status in the workflow: {notes:?}"
    );
    assert!(
        notes[0].contains("Done → Done"),
        "lists what is available: {notes:?}"
    );
    assert!(notes[1].contains("nobody"), "{notes:?}");
}

#[test]
fn publish_sets_the_property_and_a_retry_links_instead_of_duplicating() {
    let mock = MockJira::cloud();
    let store = setup(&mock, true, |_| {});
    let project = store.project();
    let url = store
        .repo
        .create_value(&{
            let mut t = Task::new(store.project_url(), "Local task", "todo", Timestamp(1));
            t.set_description("Some body");
            t.add_tag("ui").unwrap();
            t.set_status(&project, "done", "me", Timestamp(1)).unwrap();
            t
        })
        .unwrap();
    store
        .repo
        .edit::<Project, _>(store.project_url(), |p| {
            p.add_task(url, Timestamp(1));
            Ok(())
        })
        .unwrap();
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    let c = client(&mock);
    let tracker = Tracker::new(ExternalConfig::Jira(store.cfg()), &c);

    let plan = tracker.plan_publish(&project, url, &task, true).unwrap();
    assert!(plan.existing.is_none());
    assert!(plan.then.as_deref().unwrap().contains("`done`"));
    assert!(mock.writes().is_empty(), "planning only reads");
    let (item, note) = tracker.publish(&project, &plan).unwrap();
    assert_eq!(note, None);
    assert_eq!(item.key, "ABC-1");
    assert_eq!(item.marker, Some(url));
    assert_eq!(item.values.status, "done");
    let issue = mock.issue("ABC-1");
    assert_eq!(issue.labels, ["ui"]);
    assert_eq!(issue.description.as_deref(), Some("Some body"));
    assert_eq!(issue.properties["taskr"]["task"], url.to_string());

    // A retry (say after a crash before linking) finds it.
    let again = tracker.plan_publish(&project, url, &task, true).unwrap();
    assert_eq!(
        again.existing.as_ref().map(|i| i.key.as_str()),
        Some("ABC-1")
    );
    let before = mock.writes().len();
    let (item, _) = tracker.publish(&project, &again).unwrap();
    assert_eq!(mock.writes().len(), before, "nothing written");
    write::link_published_item(&store.repo, url, "jira", &item, Timestamp(2)).unwrap();
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    assert!(local_differences(&task, "jira").is_empty());

    // A pull sees the published issue as linked, not new.
    let report = pull(&store, &mock, true);
    assert_eq!((report.created, report.updated), (0, 0), "{report:?}");
}

#[test]
fn publish_falls_back_when_jira_refuses_properties_on_create() {
    let mock = MockJira::server();
    mock.reject_properties_on_create();
    let store = setup(&mock, false, |_| {});
    let project = store.project();
    let url = store
        .repo
        .create_value(&Task::new(
            store.project_url(),
            "Old Jira",
            "todo",
            Timestamp(1),
        ))
        .unwrap();
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    let c = client(&mock);
    let tracker = Tracker::new(ExternalConfig::Jira(store.cfg()), &c);
    let plan = tracker.plan_publish(&project, url, &task, false).unwrap();
    let (item, _) = tracker.publish(&project, &plan).unwrap();
    assert_eq!(item.marker, Some(url));
    assert_eq!(mock.issues().len(), 1);
}

#[test]
fn link_comment_and_errors() {
    let mock = MockJira::cloud();
    mock.add_issue(KEY, "Existing", |i| i.labels = vec!["a".into()]);
    let store = setup(&mock, true, |_| {});
    let project = store.project();
    let url = store
        .repo
        .create_value(&Task::new(
            store.project_url(),
            "Mine",
            "todo",
            Timestamp(1),
        ))
        .unwrap();
    let c = client(&mock);
    let tracker = Tracker::new(ExternalConfig::Jira(store.cfg()), &c);
    assert_eq!(tracker.parse_ref("1").unwrap(), "ABC-1");
    assert!(tracker.parse_ref("XYZ-1").is_err());
    let item = tracker.fetch(&project, "ABC-1", "").unwrap();
    let changes =
        write::link_item(&store.repo, url, &project, "jira", &item, Timestamp(2)).unwrap();
    assert_eq!(changes.len(), 2, "title and tags: {changes:?}");
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    assert_eq!(task.title, "Existing");
    assert!(task.external["jira"].explicit);

    let comment = tracker.comment("ABC-1", "Hello from taskr").unwrap();
    assert!(
        comment.ends_with("/browse/ABC-1?focusedCommentId=10001"),
        "{comment}"
    );
    assert_eq!(
        mock.comments(),
        [("ABC-1".to_owned(), "Hello from taskr".to_owned())]
    );
    assert!(tracker.comment("ABC-1", " ").is_err());

    let e = tracker.fetch(&project, "ABC-9", "").unwrap_err();
    assert_eq!(e.kind(), "jira_not_found");
    mock.require_auth("Basic other");
    let e = tracker.fetch(&project, "ABC-1", "").unwrap_err();
    assert_eq!(e.kind(), "jira_auth");
    assert!(e.to_string().contains("JIRA_API_TOKEN"), "{e}");
}

#[test]
fn rate_limits_are_waited_out_or_reported() {
    let mock = MockJira::cloud();
    mock.add_issue(KEY, "One", |_| {});
    let store = setup(&mock, true, |_| {});
    mock.inject(
        429,
        &[("Retry-After", "1")],
        r#"{"errorMessages":["Rate limit exceeded."]}"#,
    );
    assert_eq!(pull(&store, &mock, false).created, 1);

    mock.inject(
        429,
        &[("Retry-After", "3600")],
        r#"{"errorMessages":["Rate limit exceeded."]}"#,
    );
    let e = sync(
        &store.repo,
        store.project_url(),
        "jira",
        &client(&mock),
        &PullOptions {
            full: true,
            now: Timestamp::now(),
        },
    )
    .unwrap_err();
    assert_eq!(e.kind(), "rate_limited");
    assert!(
        e.to_string()
            .starts_with("Jira's rate limit was hit; retry in 3600s"),
        "{e}"
    );
}
