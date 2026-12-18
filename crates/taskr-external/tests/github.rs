//! taskr-external against the local GitHub fake: pulling, the derived-id merge across stores,
//! rate limits, publishing and pushing. No test talks to the real GitHub.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use taskr_external::auth::{Token, TokenSource, find_token_with};
use taskr_external::http::Client;
use taskr_external::mirror::{Field, Values};
use taskr_external::mock::MockGithub;
use taskr_external::pull::{PullOptions, PullReport, sync};
use taskr_external::{Error, GithubConfig, derive, github, write};
use taskr_model::{
    DocUrl, ExternalState, Position, Project, Status, StatusCategory, Task, Timestamp,
};
use taskr_sync::Repo;
use tempfile::TempDir;

const REPO: &str = "acme/widgets";

struct Store {
    _dir: TempDir,
    repo: Repo,
}

impl Store {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::open(dir.path().join("store")).unwrap();
        Self { _dir: dir, repo }
    }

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
}

/// A store with a project (with a `cancelled` and a `review` status) and external `gh` on the
/// mock.
fn setup(mock: &MockGithub, f: impl FnOnce(&mut GithubConfig)) -> Store {
    let store = Store::new();
    let mut project = Project::new("Widgets", "WID");
    project
        .add_status(
            Status::new("review", "Review", StatusCategory::Active),
            Position::After("doing"),
        )
        .unwrap();
    project
        .add_status(
            Status::new("cancelled", "Cancelled", StatusCategory::Cancelled),
            Position::Last,
        )
        .unwrap();
    let mut cfg = GithubConfig::new(REPO).unwrap();
    cfg.api_url = Some(mock.url());
    f(&mut cfg);
    project.externals.insert("gh".into(), cfg.to_external());
    store.repo.create_value(&project).unwrap();
    store
}

fn client(mock: &MockGithub) -> Client {
    Client::new(&mock.url(), Token::new("tok", TokenSource::Given))
}

fn pull(store: &Store, mock: &MockGithub, full: bool) -> PullReport {
    sync(
        &store.repo,
        store.project_url(),
        "gh",
        &client(mock),
        &PullOptions {
            full,
            now: Timestamp::now(),
        },
    )
    .unwrap()
}

// --- Tokens ----------------------------------------------------------------------------------

/// A fake `gh` that logs its arguments and prints a token for `auth token`.
fn fake_gh(dir: &Path, exit: i32) -> std::path::PathBuf {
    let log = dir.join("gh.log");
    let path = dir.join("gh");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nif [ \"$1 $2\" = \"auth token\" ]; then echo gho_fromgh; fi\nexit {exit}\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn tokens_come_from_the_environment_in_order_then_gh() {
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(dir.path(), 0);
    let log = dir.path().join("gh.log");
    let env = |vars: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };

    let t = find_token_with(
        "github.com",
        env(&[
            ("GITHUB_TOKEN", "c"),
            ("GH_TOKEN", "b"),
            ("TASKR_GITHUB_TOKEN", "a"),
        ]),
        gh.as_os_str(),
    )
    .unwrap();
    assert_eq!(t.source, TokenSource::Env("TASKR_GITHUB_TOKEN"));
    let t = find_token_with(
        "github.com",
        env(&[("GITHUB_TOKEN", "c"), ("GH_TOKEN", "b")]),
        gh.as_os_str(),
    )
    .unwrap();
    assert_eq!(t.source, TokenSource::Env("GH_TOKEN"));
    // Blank values don't count.
    let t = find_token_with(
        "github.com",
        env(&[("GITHUB_TOKEN", "c"), ("GH_TOKEN", "  ")]),
        gh.as_os_str(),
    )
    .unwrap();
    assert_eq!(t.source, TokenSource::Env("GITHUB_TOKEN"));
    // Debug never shows the secret.
    let secret = Token::new("ghp_supersecret", TokenSource::Given);
    assert!(!format!("{secret:?}").contains("supersecret"));
    assert!(format!("{t:?}").contains("redacted"));
    assert!(
        !log.exists(),
        "gh must not run when the environment has a token"
    );

    // Nothing in the environment: `gh auth token --hostname <host>`, and nothing else.
    let t = find_token_with("ghe.example.com", env(&[]), gh.as_os_str()).unwrap();
    assert_eq!(t.source, TokenSource::GhCli);
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "auth token --hostname ghe.example.com\n"
    );

    // gh not logged in, or not installed: a clear error.
    let failing = tempfile::tempdir().unwrap();
    let gh = fake_gh(failing.path(), 1);
    let e = find_token_with("github.com", env(&[]), gh.as_os_str()).unwrap_err();
    assert!(matches!(e, Error::NoToken { .. }));
    assert!(e.to_string().contains("gh auth login"));
    let e = find_token_with(
        "github.com",
        env(&[]),
        failing.path().join("no-such-gh").as_os_str(),
    )
    .unwrap_err();
    assert_eq!(e.kind(), "no_token");
}

// --- Pulling -----------------------------------------------------------------------------------

#[test]
fn the_first_pull_imports_issues_in_scope() {
    let mock = MockGithub::start();
    mock.require_token("tok");
    mock.add_issue(REPO, "Open bug", |i| {
        i.body = Some("Steps:\r\n1. click".into());
        i.labels = vec!["Bug".into(), "good first issue".into()];
        i.assignees = vec!["octocat".into()];
        i.milestone_due = Some("2027-03-01T08:00:00Z".into());
    });
    mock.add_issue(REPO, "Closed one", |i| {
        i.state = "closed".into();
        i.state_reason = Some("completed".into());
    });
    mock.add_issue(REPO, "A pull request", |i| i.is_pr = true);
    let store = setup(&mock, |_| {});

    let report = pull(&store, &mock, false);
    assert!(report.full);
    // The closed issue isn't even listed (`state=open`); the pull request is skipped.
    assert_eq!((report.created, report.skipped), (1, 1));
    assert!(mock.requests()[0].path.contains("state=open"));
    let (url, task) = store.task_by_title("Open bug");
    assert_eq!(task.description.as_str(), "Steps:\n1. click");
    assert_eq!(task.status, "todo");
    assert_eq!(
        task.tags.keys().cloned().collect::<Vec<_>>(),
        ["bug", "good-first-issue"]
    );
    assert_eq!(task.assignee.as_deref(), Some("octocat"));
    assert_eq!(task.deadline, github::parse_time("2027-03-01T08:00:00Z"));
    let link = &task.external["gh"];
    assert_eq!(link.key.as_deref(), Some("acme/widgets#1"));
    assert_eq!(link.state, ExternalState::Linked);
    assert!(!link.explicit);
    assert!(link.synced_at.is_some());
    // The document URL is derived from the project, the external and the issue.
    let node = &mock.issue(REPO, 1).node_id;
    assert_eq!(url, derive::task_url(store.project_url(), "gh", node));
    assert!(mock.writes().is_empty(), "a pull only reads");

    // Including PRs and closed issues imports them too.
    let mock2 = MockGithub::start();
    mock2.add_issue(REPO, "Closed one", |i| {
        i.state = "closed".into();
        i.state_reason = Some("not_planned".into());
    });
    mock2.add_issue(REPO, "A pull request", |i| i.is_pr = true);
    let store2 = setup(&mock2, |c| {
        c.include_closed = true;
        c.include_prs = true;
    });
    let report = pull(&store2, &mock2, false);
    assert_eq!((report.created, report.skipped), (2, 0));
    assert_eq!(store2.task_by_title("Closed one").1.status, "cancelled");
}

#[test]
fn incremental_pulls_keep_local_edits_until_upstream_changes() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "First", |i| i.body = Some("one".into()));
    mock.add_issue(REPO, "Second", |_| {});
    let store = setup(&mock, |_| {});
    pull(&store, &mock, false);

    // The next pull is incremental; once it has an ETag, an unchanged repo costs one
    // conditional request answered with 304.
    assert!(!pull(&store, &mock, false).full);
    mock.clear_log();
    let report = pull(&store, &mock, false);
    assert!(!report.full);
    assert!(report.not_modified);
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].path.contains("since="));
    assert!(requests[0].path.contains("state=all"));
    assert!(requests[0].header("if-none-match").is_some());

    // Local edits to the first issue's task.
    let (first, _) = store.task_by_title("First");
    store
        .repo
        .edit::<Task, _>(first, |t| {
            t.set_title("First (local)", "me", Timestamp(1))?;
            t.set_description("one, edited locally");
            Ok(())
        })
        .unwrap();
    // Upstream changes only the second: the first keeps its local edits.
    mock.update_issue(REPO, 2, |i| i.title = "Second v2".into());
    let report = pull(&store, &mock, false);
    assert_eq!((report.updated, report.created), (1, 0));
    let task = store.repo.get::<Task>(first).unwrap().unwrap();
    assert_eq!(task.title, "First (local)");
    assert_eq!(
        taskr_external::pull::local_differences(&task, "gh"),
        [Field::Title, Field::Description]
    );
    store.task_by_title("Second v2");

    // Upstream changes the first's title: it overwrites the local edit, which stays in the
    // history; the description (unchanged upstream) stays local.
    mock.update_issue(REPO, 1, |i| i.title = "First v2".into());
    let report = pull(&store, &mock, false);
    assert_eq!(report.tasks[0].overwrote, ["title"]);
    let task = store.repo.get::<Task>(first).unwrap().unwrap();
    assert_eq!(task.title, "First v2");
    assert_eq!(task.description.as_str(), "one, edited locally");
    let h = task.history.last().unwrap();
    assert_eq!(
        (h.field.as_str(), h.from.as_deref(), h.by.as_str()),
        ("title", Some("First (local)"), "external:gh")
    );

    // Closing upstream moves the task to done, even though closed issues aren't imported.
    mock.update_issue(REPO, 1, |i| {
        i.state = "closed".into();
        i.state_reason = Some("completed".into());
    });
    pull(&store, &mock, false);
    assert_eq!(
        store.repo.get::<Task>(first).unwrap().unwrap().status,
        "done"
    );
    assert!(mock.writes().is_empty());
}

#[test]
fn deleted_and_out_of_scope_issues_are_detached() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "Will be deleted", |_| {});
    mock.add_issue(REPO, "Will be gone", |_| {});
    mock.add_issue(REPO, "Will be closed", |_| {});
    mock.add_issue(REPO, "Stays", |_| {});
    let store = setup(&mock, |_| {});
    assert_eq!(pull(&store, &mock, false).created, 4);

    mock.delete_issue(REPO, 1, 404);
    mock.delete_issue(REPO, 2, 410);
    mock.update_issue(REPO, 3, |i| {
        i.state = "closed".into();
        i.state_reason = Some("not_planned".into());
    });
    let report = pull(&store, &mock, true);
    assert!(report.full);
    assert_eq!(report.detached, 2);
    let state = |title: &str| store.task_by_title(title).1.external["gh"].state;
    assert_eq!(state("Will be deleted"), ExternalState::Detached);
    assert_eq!(state("Will be gone"), ExternalState::Detached);
    // Closed is not gone: still linked, now cancelled.
    assert_eq!(state("Will be closed"), ExternalState::Linked);
    assert_eq!(store.task_by_title("Will be closed").1.status, "cancelled");
    assert_eq!(state("Stays"), ExternalState::Linked);
    // Tasks are never deleted.
    assert_eq!(store.tasks().len(), 4);
    assert!(mock.writes().is_empty());
}

#[test]
fn a_query_lists_through_search_and_leaving_it_detaches() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "Backend thing", |i| i.labels = vec!["backend".into()]);
    mock.add_issue(REPO, "Frontend thing", |i| {
        i.labels = vec!["frontend".into()]
    });
    let store = setup(&mock, |c| c.query = Some("label:backend".into()));
    let report = pull(&store, &mock, false);
    assert_eq!(report.created, 1);
    assert!(mock.requests()[0].path.starts_with("/search/issues?q="));
    store.task_by_title("Backend thing");

    mock.update_issue(REPO, 1, |i| i.labels.clear());
    let report = pull(&store, &mock, true);
    assert_eq!(report.detached, 1);
}

#[test]
fn status_labels_map_open_issues_to_statuses() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "In review", |i| {
        i.labels = vec!["Needs Review".into(), "ui".into()]
    });
    mock.add_issue(REPO, "Plain", |_| {});
    let store = setup(&mock, |c| {
        c.add_status_label("needs review=review").unwrap()
    });
    pull(&store, &mock, false);
    let (_, task) = store.task_by_title("In review");
    assert_eq!(task.status, "review");
    // A status label is not a tag.
    assert_eq!(task.tags.keys().cloned().collect::<Vec<_>>(), ["ui"]);
    assert_eq!(store.task_by_title("Plain").1.status, "todo");

    mock.update_issue(REPO, 2, |i| i.labels = vec!["needs review".into()]);
    pull(&store, &mock, false);
    assert_eq!(store.task_by_title("Plain").1.status, "review");
}

#[test]
fn listings_are_paged() {
    let mock = MockGithub::start();
    mock.set_page_size(2);
    for n in 0..5 {
        mock.add_issue(REPO, &format!("Issue {n}"), |_| {});
    }
    let store = setup(&mock, |_| {});
    assert_eq!(pull(&store, &mock, false).created, 5);
    assert_eq!(mock.requests().len(), 3);
    assert!(mock.requests()[1].path.contains("page=2"));
}

#[test]
fn rate_limits_are_waited_out_or_reported() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "One", |_| {});
    let store = setup(&mock, |_| {});

    // A short Retry-After (the secondary limit) is waited out.
    mock.inject(
        429,
        &[("retry-after", "1")],
        r#"{"message":"You have exceeded a secondary rate limit"}"#,
    );
    let started = std::time::Instant::now();
    assert_eq!(pull(&store, &mock, false).created, 1);
    assert!(started.elapsed() >= std::time::Duration::from_secs(1));

    // A used-up quota is an error saying when it resets.
    mock.inject(
        403,
        &[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1893456000"),
        ],
        r#"{"message":"API rate limit exceeded"}"#,
    );
    let e = sync(
        &store.repo,
        store.project_url(),
        "gh",
        &client(&mock),
        &PullOptions {
            full: true,
            now: Timestamp::now(),
        },
    )
    .unwrap_err();
    assert_eq!(e.kind(), "rate_limited");
    assert!(e.to_string().contains("2030-01-01"), "{e}");

    // A long Retry-After isn't waited out.
    let mut c = client(&mock);
    c.max_retry_wait = std::time::Duration::from_secs(5);
    mock.inject(
        429,
        &[("retry-after", "3600")],
        r#"{"message":"slow down"}"#,
    );
    let e = github::fetch_issue(&c, &GithubConfig::new(REPO).unwrap(), 1).unwrap_err();
    assert!(e.to_string().contains("retry in 3600s"), "{e}");

    // A bad token is an auth error.
    mock.require_token("other");
    let e = github::fetch_issue(&client(&mock), &GithubConfig::new(REPO).unwrap(), 1).unwrap_err();
    assert_eq!(e.kind(), "github_auth");
}

/// Two machines import the same issue independently, then sync: one task, sane contents.
#[test]
fn concurrent_imports_merge_into_one_task() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "Shared issue", |i| {
        i.body = Some("Café 🎉 body".into());
        i.labels = vec!["bug".into()];
    });
    let a = setup(&mock, |_| {});
    let project = a.project_url();
    // B has the same project (synced before either pulled).
    let b = Store::new();
    b.repo
        .save(project, &a.repo.load(project).unwrap().unwrap())
        .unwrap();

    pull(&a, &mock, false);
    pull(&b, &mock, false);
    // A edits its copy right after importing; B too, another field.
    let (url, _) = a.task_by_title("Shared issue");
    a.repo
        .edit::<Task, _>(url, |t| {
            t.set_description("Café 🎉 body, with A's note");
            Ok(())
        })
        .unwrap();
    let b_project = b.project();
    b.repo
        .edit::<Task, _>(url, |t| {
            t.set_status(&b_project, "doing", "b", Timestamp(9))
                .map(|_| ())
        })
        .unwrap();

    // Sync both ways (what peers do: exchange the documents' histories).
    exchange(&a.repo, &b.repo, project);
    exchange(&a.repo, &b.repo, url);

    for store in [&a, &b] {
        let tasks = store.tasks();
        assert_eq!(tasks.len(), 1, "one task, not two");
        let task = &tasks[0].1;
        assert_eq!(task.title, "Shared issue");
        // Both machines' edits survive: they built on the same objects.
        assert_eq!(task.description.as_str(), "Café 🎉 body, with A's note");
        assert_eq!(task.status, "doing");
        assert_eq!(task.tags.keys().cloned().collect::<Vec<_>>(), ["bug"]);
        assert_eq!(task.history.len(), 1, "{:?}", task.history);
        assert_eq!(task.external["gh"].base["title"], "Shared issue");
    }
    assert!(mock.writes().is_empty());
}

/// The same, but the issue changed between the two imports: still one task, each field one
/// machine's value whole, and the next pull brings it up to date.
#[test]
fn concurrent_imports_of_different_versions_merge_cleanly() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "Version one", |i| i.body = Some("body one".into()));
    let a = setup(&mock, |_| {});
    let project = a.project_url();
    let b = Store::new();
    b.repo
        .save(project, &a.repo.load(project).unwrap().unwrap())
        .unwrap();

    pull(&a, &mock, false);
    mock.update_issue(REPO, 1, |i| {
        i.title = "Version two".into();
        i.body = Some("body two".into());
    });
    pull(&b, &mock, false);
    let url = a.tasks()[0].0;
    exchange(&a.repo, &b.repo, project);
    exchange(&a.repo, &b.repo, url);

    for store in [&a, &b] {
        let tasks = store.tasks();
        assert_eq!(tasks.len(), 1);
        let task = &tasks[0].1;
        assert!(["Version one", "Version two"].contains(&task.title.as_str()));
        assert!(
            ["body one", "body two"].contains(&task.description.as_str()),
            "no interleaved text: {:?}",
            task.description
        );
        assert!(task.history.is_empty());
    }
    // Same winner on both sides.
    assert_eq!(a.tasks()[0].1, b.tasks()[0].1);
    // A full pull settles it on the issue's current values.
    pull(&a, &mock, true);
    let task = a.repo.get::<Task>(url).unwrap().unwrap();
    assert_eq!(task.title, "Version two");
    assert_eq!(task.description.as_str(), "body two");
}

fn exchange(a: &Repo, b: &Repo, url: DocUrl) {
    let da = a.load(url).unwrap().unwrap();
    let db = b.load(url).unwrap().unwrap();
    a.save(url, &db).unwrap();
    b.save(url, &da).unwrap();
}

// --- Writing ---------------------------------------------------------------------------------------

fn local_task(store: &Store, title: &str, f: impl FnOnce(&mut Task)) -> DocUrl {
    let mut task = Task::new(store.project_url(), title, "todo", Timestamp(1));
    f(&mut task);
    let url = store.repo.create_value(&task).unwrap();
    store
        .repo
        .edit::<Project, _>(store.project_url(), |p| {
            p.add_task(url, Timestamp(1));
            Ok(())
        })
        .unwrap();
    url
}

#[test]
fn publish_creates_once_and_a_retry_finds_the_marker() {
    let mock = MockGithub::start();
    mock.set_search_lags(true);
    let store = setup(&mock, |c| {
        c.add_status_label("needs review=review").unwrap()
    });
    let url = local_task(&store, "Local task", |t| {
        t.set_description("Made here.");
        t.add_tag("ui").unwrap();
        t.status = "review".into();
    });
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    let cfg = GithubConfig::of(&store.project(), "gh").unwrap();
    let c = client(&mock);

    let plan = write::plan_publish(&c, &cfg, &store.project(), url, &task, true).unwrap();
    assert!(plan.existing.is_none());
    assert_eq!(
        plan.create["labels"],
        serde_json::json!(["needs review", "ui"])
    );
    assert!(mock.writes().is_empty(), "planning only reads");
    let issue = write::publish(&c, &cfg, &plan).unwrap();
    assert_eq!(mock.writes().len(), 1);
    assert_eq!(issue.marker(), Some(url));

    // A crash before linking: the retry finds the issue by its marker (in the recent issues,
    // since search lags) and creates nothing.
    let plan = write::plan_publish(&c, &cfg, &store.project(), url, &task, true).unwrap();
    assert_eq!(plan.existing.as_ref().map(|i| i.number), Some(issue.number));
    write::publish(&c, &cfg, &plan).unwrap();
    assert_eq!(mock.writes().len(), 1);
    assert_eq!(mock.issues(REPO).len(), 1);

    write::link_published(
        &store.repo,
        url,
        &store.project(),
        &cfg,
        "gh",
        &issue,
        Timestamp(5),
    )
    .unwrap();
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    assert!(task.external["gh"].explicit);
    assert!(taskr_external::pull::local_differences(&task, "gh").is_empty());
    // The next pull sees no change.
    let report = pull(&store, &mock, true);
    assert_eq!((report.created, report.updated), (0, 0));
    assert_eq!(mock.writes().len(), 1);
}

#[test]
fn push_sends_only_the_chosen_differing_fields() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "Upstream title", |i| {
        i.body = Some("upstream body".into());
        i.labels = vec!["Bug".into(), "in progress".into()];
    });
    let store = setup(&mock, |c| c.add_status_label("in progress=doing").unwrap());
    pull(&store, &mock, false);
    let (url, _) = store.task_by_title("Upstream title");
    assert_eq!(
        store.repo.get::<Task>(url).unwrap().unwrap().status,
        "doing"
    );
    let project = store.project();
    store
        .repo
        .edit::<Task, _>(url, |t| {
            t.set_title("Local title", "me", Timestamp(2))?;
            t.set_description("local body");
            t.add_tag("ui")?;
            t.set_status(&project, "done", "me", Timestamp(2))?;
            Ok(())
        })
        .unwrap();
    let cfg = GithubConfig::of(&store.project(), "gh").unwrap();
    let c = client(&mock);
    let issue = github::fetch_issue(&c, &cfg, 1).unwrap();
    let task = store.repo.get::<Task>(url).unwrap().unwrap();

    let plan = write::plan_push(&task, &store.project(), &cfg, &issue, &[Field::Title]);
    assert_eq!(plan.patch.keys().collect::<Vec<_>>(), ["title"]);
    let plan = write::plan_push(
        &task,
        &store.project(),
        &cfg,
        &issue,
        &[Field::Status, Field::Tags],
    );
    assert_eq!(plan.patch["state"], "closed");
    assert_eq!(plan.patch["state_reason"], "completed");
    // The status label goes, Bug keeps its spelling, ui is added.
    assert_eq!(plan.patch["labels"], serde_json::json!(["Bug", "ui"]));
    assert!(mock.writes().is_empty());

    let plan = write::plan_push(
        &task,
        &store.project(),
        &cfg,
        &issue,
        &[Field::Title, Field::Status],
    );
    let answer = write::push(&c, &cfg, &plan).unwrap();
    let changes = write::absorb(
        &store.repo,
        url,
        &store.project(),
        &cfg,
        "gh",
        &answer,
        false,
        Timestamp(3),
    )
    .unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    let up = mock.issue(REPO, 1);
    assert_eq!(
        (up.title.as_str(), up.state.as_str()),
        ("Local title", "closed")
    );
    assert_eq!(up.body.as_deref(), Some("upstream body"), "not pushed");
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    // Pushed fields no longer differ; the others still do.
    assert_eq!(
        taskr_external::pull::local_differences(&task, "gh"),
        [Field::Description, Field::Tags]
    );
    let diff = write::diff(
        &task,
        &task.external["gh"],
        &github::map_issue(&answer, &cfg, &store.project()),
    );
    assert!(
        diff.iter()
            .find(|d| d.field == "description")
            .unwrap()
            .changed_locally
    );
    assert!(!diff.iter().find(|d| d.field == "title").unwrap().differs);
}

#[test]
fn link_pulls_values_and_unlink_detaches() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "Existing issue", |i| i.labels = vec!["api".into()]);
    let store = setup(&mock, |c| c.query = Some("label:nothing-matches".into()));
    let url = local_task(&store, "Local", |t| {
        t.add_tag("mine").unwrap();
    });
    let cfg = GithubConfig::of(&store.project(), "gh").unwrap();
    let issue = github::fetch_issue(&client(&mock), &cfg, 1).unwrap();
    let changes = write::link(
        &store.repo,
        url,
        &store.project(),
        &cfg,
        "gh",
        &issue,
        Timestamp(4),
    )
    .unwrap();
    assert!(changes.iter().any(|c| c.field == Field::Title));
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    assert_eq!(task.title, "Existing issue");
    assert_eq!(
        task.tags.keys().cloned().collect::<Vec<_>>(),
        ["api", "mine"]
    );
    assert!(task.external["gh"].explicit);
    assert_eq!(Values::of_task(&task).title, "Existing issue");
    // Outside the query's scope, but linked on purpose: a full pull keeps it linked.
    let report = pull(&store, &mock, true);
    assert_eq!(report.detached, 0);
    assert_eq!(
        store.repo.get::<Task>(url).unwrap().unwrap().external["gh"].state,
        ExternalState::Linked
    );

    assert!(write::unlink(&store.repo, url, "gh").unwrap());
    let task = store.repo.get::<Task>(url).unwrap().unwrap();
    assert_eq!(task.external["gh"].state, ExternalState::Detached);
    assert!(write::linked_issue(&task, "gh").is_err());
    assert!(mock.writes().is_empty());
}

#[test]
fn comments_are_posted() {
    let mock = MockGithub::start();
    mock.add_issue(REPO, "Talk", |_| {});
    let cfg = GithubConfig::new(REPO).unwrap();
    let url = write::comment(&client(&mock), &cfg, 1, "Hello from taskr").unwrap();
    assert!(url.contains("issuecomment"));
    assert_eq!(
        mock.comments(),
        [(REPO.to_owned(), 1, "Hello from taskr".to_owned())]
    );
    assert!(write::comment(&client(&mock), &cfg, 1, "  ").is_err());
}

/// The TLS stack is configured (ring) without panicking for a missing crypto provider: an HTTPS
/// request to a socket that hangs up fails as a network error.
#[test]
fn https_uses_the_ring_provider() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((s, _)) = listener.accept() {
            drop(s);
        }
    });
    let c = Client::new(
        &format!("https://{addr}"),
        Token::new("t", TokenSource::Given),
    );
    let e = c.send("GET", &c.url("/user"), None, None).unwrap_err();
    assert_eq!(e.kind(), "network", "{e}");
}
