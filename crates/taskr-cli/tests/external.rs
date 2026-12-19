//! End-to-end tests of `taskr external …` against the local GitHub fake (taskr-external's
//! `mock`), with real `taskr` processes. Nothing here talks to the real GitHub: every external
//! points at the fake with `--api-url`, and the caller's token variables and `PATH` are replaced.

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use serde_json::Value;
use taskr_external::mock::MockGithub;
use taskr_external::mock_jira::MockJira;
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(60);
const REPO: &str = "acme/widgets";
const TOKEN: &str = "test-token";

fn taskr_bin() -> PathBuf {
    assert_cmd::cargo::cargo_bin!("taskr").to_path_buf()
}

/// A private store and config, an empty `bin` directory as `PATH` (a fake `gh` can go there),
/// and no GitHub token unless a test sets one.
struct Env {
    dir: TempDir,
    token: Option<String>,
    /// More environment variables (Jira credentials).
    extra: Vec<(String, String)>,
}

impl Env {
    fn new() -> Self {
        Self::with_config("")
    }

    fn with_config(extra: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            format!("name = \"tester\"\n{extra}\n"),
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        Self {
            dir,
            token: Some(TOKEN.to_owned()),
            extra: Vec::new(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn envs(&self, cmd: &mut StdCommand) {
        cmd.env("TASKR_DATA_DIR", self.path("data"))
            .env("TASKR_CONFIG", self.path("config.toml"))
            .env("NO_COLOR", "1")
            .env("PATH", self.path("bin"))
            .env_remove("TASKR_PROJECT")
            .env_remove("TASKR_AS")
            .env_remove("TASKR_LOG")
            .env_remove("TASKR_GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env("HOME", self.path("home"))
            .env_remove("NETRC")
            .env_remove("JIRA_CONFIG_FILE")
            .env_remove("TASKR_JIRA_TOKEN")
            .env_remove("JIRA_API_TOKEN")
            .env_remove("TASKR_JIRA_USER")
            .env_remove("JIRA_USER")
            .env_remove("JIRA_EMAIL")
            .env_remove("TASKR_JIRA_AUTH");
        if let Some(token) = &self.token {
            cmd.env("GH_TOKEN", token);
        }
        for (k, v) in &self.extra {
            cmd.env(k, v);
        }
    }

    fn cmd(&self) -> Command {
        let mut std = StdCommand::new(taskr_bin());
        self.envs(&mut std);
        let mut cmd = Command::from_std(std);
        cmd.timeout(TIMEOUT * 2);
        cmd
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.cmd().arg("--json").args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "taskr {args:?} failed ({:?}):\n{}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        parse_one(&out.stdout)
    }

    fn err(&self, args: &[&str], code: i32) -> Value {
        let out = self.run(args);
        assert_eq!(
            out.status.code(),
            Some(code),
            "taskr {args:?}:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        parse_one(&out.stdout)["error"].clone()
    }

    /// `taskr args…` without `--json`; its stdout.
    fn text(&self, args: &[&str]) -> String {
        let out = self.cmd().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A project with external `gh` on the mock; its URL.
    fn project_with_github(&self, mock: &MockGithub, extra: &[&str]) -> String {
        let url = self.ok(&["project", "new", "Widgets", "--key", "WID"])["url"]
            .as_str()
            .unwrap()
            .to_owned();
        let api = mock.url();
        let mut args = vec![
            "-p",
            &url,
            "external",
            "add",
            "gh",
            "github",
            "--repo",
            REPO,
            "--api-url",
            &api,
        ];
        args.extend_from_slice(extra);
        self.ok(&args);
        url
    }

    /// The project's tasks (`list` of every task) by title.
    fn task_ids(&self, project: &str) -> Vec<(String, String)> {
        let mut rows: Vec<(String, String)> = self.ok(&["-p", project, "list", "open:true,false"])
            ["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["title"].as_str().unwrap().to_owned(),
                    t["id"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        rows.sort();
        rows
    }

    fn id_of(&self, project: &str, title: &str) -> String {
        self.task_ids(project)
            .into_iter()
            .find(|(t, _)| t == title)
            .unwrap_or_else(|| panic!("no task {title}"))
            .1
    }

    fn serve(&self) -> Serve {
        let mut cmd = StdCommand::new(taskr_bin());
        self.envs(&mut cmd);
        cmd.args(["--json", "serve", "--no-iroh", "--no-veilid"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut serve = Serve {
            child: Some(child),
            lines,
        };
        serve.wait_event("ready");
        serve
    }

    /// A fake `gh` in `PATH` that logs its arguments and prints `token` for `auth token`.
    fn fake_gh(&self, token: &str) -> PathBuf {
        let log = self.path("gh.log");
        let path = self.path("bin").join("gh");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nif [ \"$1 $2\" = \"auth token\" ]; then echo {token}; exit 0; fi\nexit 1\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        log
    }
}

fn parse_one(out: &[u8]) -> Value {
    let text = String::from_utf8_lossy(out);
    serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("not one JSON value ({e}):\n{text}"))
}

struct Serve {
    child: Option<Child>,
    lines: Receiver<String>,
}

impl Serve {
    fn wait_event(&mut self, event: &str) -> Value {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    let v: Value = serde_json::from_str(&line)
                        .unwrap_or_else(|e| panic!("serve printed a non-JSON line ({e}): {line}"));
                    if v["event"] == event {
                        return v;
                    }
                }
                Err(RecvTimeoutError::Timeout) => panic!("serve: no `{event}` event in time"),
                Err(RecvTimeoutError::Disconnected) => panic!("serve exited before `{event}`"),
            }
        }
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = StdCommand::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
            let deadline = Instant::now() + TIMEOUT;
            while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn mock() -> MockGithub {
    let mock = MockGithub::start();
    mock.require_token(TOKEN);
    mock
}

fn assert_only_gets(mock: &MockGithub) {
    let writes = mock.writes();
    assert!(
        writes.is_empty(),
        "expected only GET requests, got {:?}",
        writes
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect::<Vec<_>>()
    );
}

// --- Configuration -----------------------------------------------------------------------------

#[test]
fn externals_are_added_listed_shown_and_removed() {
    let mock = mock();
    let env = Env::new();
    let p = env.project_with_github(
        &mock,
        &["--status-label", "in progress=doing", "--include-closed"],
    );

    let list = env.ok(&["-p", &p, "external", "list"]);
    assert_eq!(list["externals"][0]["name"], "gh");
    assert_eq!(list["externals"][0]["repo"], REPO);
    let show = env.ok(&["-p", &p, "external", "show", "gh"]);
    assert_eq!(show["status_labels"]["in progress"], "doing");
    assert_eq!(show["include_closed"], true);
    assert_eq!(show["linked_tasks"], 0);

    // Mistakes are caught before anything is written.
    let e = env.err(
        &["-p", &p, "external", "add", "gh", "github", "--repo", REPO],
        1,
    );
    assert_eq!(e["kind"], "external_exists");
    let e = env.err(
        &["-p", &p, "external", "add", "x", "github", "--repo", "nope"],
        1,
    );
    assert_eq!(e["kind"], "external_config");
    let e = env.err(
        &[
            "-p",
            &p,
            "external",
            "add",
            "x",
            "github",
            "--repo",
            REPO,
            "--status-label",
            "a=nosuch",
        ],
        1,
    );
    assert_eq!(e["kind"], "external_config");
    let e = env.err(&["-p", &p, "external", "show", "nope"], 1);
    assert_eq!(e["kind"], "unknown_external");

    // The token is never stored: not in the project document, not in the cache.
    mock.add_issue(REPO, "One", |_| {});
    env.ok(&["-p", &p, "external", "sync"]);
    for entry in walk(&env.path("data")) {
        let bytes = std::fs::read(&entry).unwrap();
        assert!(
            !bytes.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()),
            "the token leaked into {}",
            entry.display()
        );
    }

    let removed = env.ok(&["-p", &p, "external", "remove", "gh"]);
    assert_eq!(removed["detached"], 1);
    assert_eq!(
        env.ok(&["-p", &p, "external", "list"])["externals"],
        serde_json::json!([])
    );
    // The task stays.
    assert_eq!(env.task_ids(&p).len(), 1);
    assert_only_gets(&mock);
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else if !path.to_string_lossy().ends_with(".sock") {
            out.push(path);
        }
    }
    out
}

// --- Tokens -------------------------------------------------------------------------------------

#[test]
fn the_token_comes_from_gh_when_the_environment_has_none() {
    let mock = mock();
    mock.add_issue(REPO, "Via gh", |_| {});
    let mut env = Env::new();
    let p = env.project_with_github(&mock, &[]);
    env.token = None;

    // No token anywhere (and no gh): a clear error.
    let e = env.err(&["-p", &p, "external", "sync"], 1);
    assert_eq!(e["kind"], "no_token");
    assert!(e["message"].as_str().unwrap().contains("gh auth login"));

    // gh on PATH: its token is used, and `gh auth token --hostname …` is all that runs.
    let log = env.fake_gh(TOKEN);
    let out = env.ok(&["-p", &p, "external", "sync"]);
    assert_eq!(out["externals"][0]["created"], 1);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.is_empty());
    for line in calls.lines() {
        assert_eq!(line, "auth token --hostname github.com");
    }

    // A token in the environment wins; gh isn't asked.
    std::fs::remove_file(&log).unwrap();
    env.token = Some(TOKEN.to_owned());
    env.ok(&["-p", &p, "external", "sync"]);
    assert!(!log.exists());
    // A wrong token is reported as such.
    env.token = Some("wrong".to_owned());
    let e = env.err(&["-p", &p, "external", "sync"], 1);
    assert_eq!(e["kind"], "github_auth");
    assert_only_gets(&mock);
}

// --- Pulling ------------------------------------------------------------------------------------

#[test]
fn sync_imports_issues_and_only_reads() {
    let mock = mock();
    mock.add_issue(REPO, "Fix the frobnicator", |i| {
        i.body = Some("It wobbles.".into());
        i.labels = vec!["bug".into(), "In Progress".into()];
        i.assignees = vec!["octocat".into()];
    });
    mock.add_issue(REPO, "Plain issue", |_| {});
    mock.add_issue(REPO, "A PR", |i| i.is_pr = true);
    let env = Env::new();
    let p = env.project_with_github(&mock, &["--status-label", "in progress=doing"]);

    let out = env.ok(&["-p", &p, "external", "sync"]);
    let r = &out["externals"][0];
    assert_eq!(
        (r["created"].as_u64(), r["skipped"].as_u64()),
        (Some(2), Some(1))
    );
    assert_eq!(r["full"], true);
    assert!(r["tasks"][0]["id"].as_str().unwrap().starts_with("WID-"));

    let id = env.id_of(&p, "Fix the frobnicator");
    let task = env.ok(&["-p", &p, "show", &id]);
    assert_eq!(task["status"], "doing");
    assert_eq!(task["tags"], serde_json::json!(["bug"]));
    assert_eq!(task["assignee"], "octocat");
    assert_eq!(task["description"], "It wobbles.");
    assert_eq!(task["external"][0]["key"], "acme/widgets#1");
    assert_eq!(task["external"][0]["state"], "linked");
    assert_eq!(
        task["external"][0]["url"],
        "https://github.com/acme/widgets/issues/1"
    );
    // `show` for people lists the link, and the external key works as a task id.
    let text = env.text(&["-p", &p, "show", "acme/widgets#1"]);
    assert!(text.contains("external"), "{text}");
    assert!(
        text.contains("gh  acme/widgets#1  linked  synced"),
        "{text}"
    );
    assert!(
        text.contains("https://github.com/acme/widgets/issues/1"),
        "{text}"
    );

    // Again: nothing new.
    let out = env.ok(&["-p", &p, "external", "sync", "gh"]);
    assert_eq!(out["externals"][0]["created"], 0);
    assert_eq!(out["externals"][0]["full"], false);
    // The filter shorthand still works over imported tasks.
    let doing = env.ok(&["-p", &p, "list", "status:doing"]);
    assert_eq!(doing["tasks"].as_array().unwrap().len(), 1);

    // Every request was a GET, with the token.
    assert_only_gets(&mock);
    assert!(
        mock.requests()
            .iter()
            .all(|r| r.header("authorization") == Some("Bearer test-token"))
    );
    // Human output counts per external.
    let text = env.text(&["-p", &p, "external", "sync"]);
    assert!(
        text.contains("gh (acme/widgets): 0 created, 0 updated, 0 detached"),
        "{text}"
    );
}

#[test]
fn local_edits_show_in_status_and_diff_and_push_sends_them() {
    let mock = mock();
    mock.add_issue(REPO, "Upstream title", |i| i.body = Some("Body".into()));
    let env = Env::new();
    let p = env.project_with_github(&mock, &[]);
    env.ok(&["-p", &p, "external", "sync"]);
    let id = env.id_of(&p, "Upstream title");

    env.ok(&[
        "-p",
        &p,
        "edit",
        &id,
        "--title",
        "Better title",
        "--tag",
        "ui",
    ]);
    let status = env.ok(&["-p", &p, "external", "status"]);
    assert_eq!(
        status["links"][0]["differs_locally"],
        serde_json::json!(["title", "tags"])
    );
    let diff = env.ok(&["-p", &p, "external", "diff", &id]);
    let title = diff["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["field"] == "title")
        .unwrap();
    assert_eq!(
        (title["local"].as_str(), title["upstream"].as_str()),
        (Some("Better title"), Some("Upstream title"))
    );
    assert_eq!(title["changed_locally"], true);

    // A pull doesn't touch local edits while upstream is unchanged.
    env.ok(&["-p", &p, "external", "sync"]);
    assert_eq!(env.ok(&["-p", &p, "show", &id])["title"], "Better title");

    // Dry run: shows the change, sends nothing.
    let dry = env.ok(&[
        "-p",
        &p,
        "external",
        "push",
        &id,
        "--field",
        "title",
        "--dry-run",
    ]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["request"], serde_json::json!({"title": "Better title"}));
    let text = env.text(&["-p", &p, "external", "push", &id, "--dry-run"]);
    assert!(text.contains("Would push"), "{text}");
    assert_only_gets(&mock);

    // Push only the title.
    let out = env.ok(&["-p", &p, "external", "push", &id, "--field", "title"]);
    assert_eq!(out["pushed"], true);
    let writes = mock.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, "PATCH");
    assert_eq!(
        serde_json::from_str::<Value>(&writes[0].body).unwrap(),
        serde_json::json!({"title": "Better title"})
    );
    assert_eq!(mock.issue(REPO, 1).title, "Better title");
    assert!(mock.issue(REPO, 1).labels.is_empty(), "tags weren't pushed");
    let status = env.ok(&["-p", &p, "external", "status", &id]);
    assert_eq!(
        status["links"][0]["differs_locally"],
        serde_json::json!(["tags"])
    );

    // Now the rest; then nothing is left to push.
    env.ok(&["-p", &p, "external", "push", &id]);
    assert_eq!(mock.issue(REPO, 1).labels, ["ui"]);
    let again = env.ok(&["-p", &p, "external", "push", &id]);
    assert_eq!(again["pushed"], false);
    assert_eq!(mock.writes().len(), 2);

    // Done locally → push closes the issue as completed.
    env.ok(&["-p", &p, "done", &id]);
    env.ok(&["-p", &p, "external", "push", &id, "--field", "status"]);
    let issue = mock.issue(REPO, 1);
    assert_eq!(
        (issue.state.as_str(), issue.state_reason.as_deref()),
        ("closed", Some("completed"))
    );

    // An upstream change to a locally edited field wins at the next pull, with history.
    env.ok(&["-p", &p, "edit", &id, "-d", "Local body"]);
    mock.update_issue(REPO, 1, |i| i.body = Some("Upstream body v2".into()));
    let sync = env.ok(&["-p", &p, "external", "sync"]);
    assert_eq!(
        sync["externals"][0]["tasks"][0]["overwrote"],
        serde_json::json!(["description"])
    );
    let task = env.ok(&["-p", &p, "show", &id]);
    assert_eq!(task["description"], "Upstream body v2");
    let h = task["history"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        (h["field"].as_str(), h["from"].as_str()),
        (Some("description"), Some("Local body"))
    );
    assert_eq!(h["by"], "external:gh");

    let e = env.err(&["-p", &p, "external", "push", &id, "--field", "bogus"], 1);
    assert_eq!(e["kind"], "invalid_field");
}

// --- Publish, link, unlink, comment ----------------------------------------------------------------

#[test]
fn publish_creates_one_issue_and_links_it() {
    let mock = mock();
    let env = Env::new();
    let p = env.project_with_github(&mock, &[]);
    let id = env.ok(&[
        "-p",
        &p,
        "add",
        "Made locally",
        "-d",
        "Details.",
        "--tag",
        "api",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let dry = env.ok(&[
        "-p",
        &p,
        "external",
        "publish",
        &id,
        "--to",
        "gh",
        "--labels",
        "--dry-run",
    ]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["request"]["title"], "Made locally");
    assert_eq!(dry["request"]["labels"], serde_json::json!(["api"]));
    assert!(
        dry["request"]["body"]
            .as_str()
            .unwrap()
            .contains("<!-- taskr:automerge:")
    );
    assert_only_gets(&mock);

    let out = env.ok(&[
        "-p", &p, "external", "publish", &id, "--to", "gh", "--labels",
    ]);
    assert_eq!(out["issue"]["key"], "acme/widgets#1");
    assert_eq!(mock.writes().len(), 1);
    assert_eq!(mock.issue(REPO, 1).labels, ["api"]);
    let task = env.ok(&["-p", &p, "show", &id]);
    assert_eq!(task["external"][0]["key"], "acme/widgets#1");
    assert_eq!(task["external"][0]["explicit"], true);
    assert_eq!(
        task["external"][0]["differs_locally"],
        serde_json::json!([])
    );
    let e = env.err(&["-p", &p, "external", "publish", &id, "--to", "gh"], 1);
    assert_eq!(e["kind"], "already_linked");

    // The next pull finds nothing new (no duplicate task for the published issue).
    let sync = env.ok(&["-p", &p, "external", "sync"]);
    assert_eq!(sync["externals"][0]["created"], 0);
    assert_eq!(env.task_ids(&p).len(), 1);
    assert_eq!(mock.writes().len(), 1);
}

#[test]
fn a_publish_retried_after_a_crash_links_the_existing_issue() {
    let mock = mock();
    mock.set_search_lags(true);
    let env = Env::new();
    let p = env.project_with_github(&mock, &[]);
    let out = env.ok(&["-p", &p, "add", "Crashy"]);
    let (id, url) = (
        out["id"].as_str().unwrap().to_owned(),
        out["url"].as_str().unwrap().to_owned(),
    );
    // A previous publish created the issue (marker and all) and crashed before linking.
    mock.add_issue(REPO, "Crashy", |i| {
        i.body = Some(format!("<!-- taskr:{url} -->"));
    });

    let dry = env.ok(&[
        "-p",
        &p,
        "external",
        "publish",
        &id,
        "--to",
        "gh",
        "--dry-run",
    ]);
    assert_eq!(dry["existing"], "acme/widgets#1");
    let out = env.ok(&["-p", &p, "external", "publish", &id, "--to", "gh"]);
    assert_eq!(out["issue"]["key"], "acme/widgets#1");
    assert_only_gets(&mock);
    assert_eq!(mock.issues(REPO).len(), 1);
}

#[test]
fn link_unlink_and_comment() {
    let mock = mock();
    mock.add_issue(REPO, "Existing issue", |i| i.labels = vec!["triage".into()]);
    let env = Env::new();
    // A query no issue matches: nothing is imported, linking is explicit.
    let p = env.project_with_github(&mock, &["--query", "label:none"]);
    let id = env.ok(&["-p", &p, "add", "Local idea"])["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let dry = env.ok(&[
        "-p",
        &p,
        "external",
        "link",
        &id,
        "gh:acme/widgets#1",
        "--dry-run",
    ]);
    assert_eq!(dry["changes"][0]["field"], "title");
    assert_eq!(env.ok(&["-p", &p, "show", &id])["title"], "Local idea");
    let out = env.ok(&["-p", &p, "external", "link", &id, "gh:acme/widgets#1"]);
    assert_eq!(out["key"], "acme/widgets#1");
    let task = env.ok(&["-p", &p, "show", &id]);
    assert_eq!(task["title"], "Existing issue");
    assert_eq!(task["tags"], serde_json::json!(["triage"]));

    // One issue, one task.
    let other = env.ok(&["-p", &p, "add", "Another"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let e = env.err(
        &["-p", &p, "external", "link", &other, "gh:acme/widgets#1"],
        1,
    );
    assert_eq!(e["kind"], "already_linked");
    let e = env.err(
        &["-p", &p, "external", "link", &other, "gh:someone/else#1"],
        1,
    );
    assert_eq!(e["kind"], "invalid_input");
    let e = env.err(
        &["-p", &p, "external", "link", &other, "gh:acme/widgets#99"],
        1,
    );
    assert_eq!(e["kind"], "github_not_found");

    // A full pull keeps the explicit link although the issue is outside the query.
    let sync = env.ok(&["-p", &p, "external", "sync", "--full"]);
    assert_eq!(sync["externals"][0]["detached"], 0);

    // Comments: dry run, then for real (the external defaults to the task's only link).
    let dry = env.ok(&[
        "-p",
        &p,
        "external",
        "comment",
        &id,
        "Looking into it",
        "--dry-run",
    ]);
    assert_eq!(dry["dry_run"], true);
    assert_only_gets(&mock);
    let out = env.ok(&[
        "-p",
        &p,
        "external",
        "comment",
        &id,
        "gh",
        "Fixed in abc123",
    ]);
    assert!(
        out["comment_url"]
            .as_str()
            .unwrap()
            .contains("issuecomment")
    );
    assert_eq!(
        mock.comments(),
        [(REPO.to_owned(), 1, "Fixed in abc123".to_owned())]
    );

    // Unlink: the task stays, detached; writes to GitHub are refused.
    let out = env.ok(&["-p", &p, "external", "unlink", &id, "gh"]);
    assert_eq!(out["unlinked"], true);
    assert_eq!(
        env.ok(&["-p", &p, "show", &id])["external"][0]["state"],
        "detached"
    );
    let e = env.err(&["-p", &p, "external", "comment", &id, "gh", "hello"], 1);
    assert_eq!(e["kind"], "not_linked");
    let e = env.err(&["-p", &p, "external", "push", &id, "gh"], 1);
    assert_eq!(e["kind"], "not_linked");
    assert_eq!(mock.writes().len(), 1);
}

// --- serve ----------------------------------------------------------------------------------------

#[test]
fn serve_pulls_on_its_interval_when_configured() {
    let mock = mock();
    mock.add_issue(REPO, "First", |_| {});
    let env = Env::with_config("[external]\ninterval = \"1s\"\n");
    let p = env.project_with_github(&mock, &[]);

    let mut serve = env.serve();
    let first = serve.wait_event("external_sync");
    assert_eq!(first["created"], 1);
    assert_eq!(first["external"], "gh");
    mock.add_issue(REPO, "Second", |_| {});
    loop {
        let next = serve.wait_event("external_sync");
        if next["created"] == 1 {
            break;
        }
    }
    // Commands relay to the server and see the imported tasks.
    let titles: Vec<String> = env.task_ids(&p).into_iter().map(|(t, _)| t).collect();
    assert_eq!(titles, ["First", "Second"]);
    assert_only_gets(&mock);
}

#[test]
fn a_relayed_command_uses_the_clients_token() {
    let mock = mock();
    mock.add_issue(REPO, "One", |_| {});
    let mut env = Env::new();
    let p = env.project_with_github(&mock, &[]);
    // The server has no token; the client has one.
    env.token = None;
    let _serve = env.serve();
    env.token = Some(TOKEN.to_owned());
    let out = env.ok(&["-p", &p, "external", "sync"]);
    assert_eq!(out["externals"][0]["created"], 1);
    // Without one on either side: a clear error from the server.
    env.token = None;
    let e = env.err(&["-p", &p, "external", "sync"], 1);
    assert_eq!(e["kind"], "no_token");
}

// --- Jira ---------------------------------------------------------------------------------------

/// `me@acme.io:jira-token`, as basic auth sends it.
const JIRA_BASIC: &str = "Basic bWVAYWNtZS5pbzpqaXJhLXRva2Vu";

fn jira_env() -> Env {
    let mut env = Env::new();
    env.token = None;
    env.extra = vec![
        ("JIRA_API_TOKEN".into(), "jira-token".into()),
        ("JIRA_USER".into(), "me@acme.io".into()),
    ];
    env
}

/// A project with Jira external `jira` (Cloud) on the mock; its URL.
fn project_with_jira(env: &Env, mock: &MockJira, extra: &[&str]) -> String {
    let url = env.ok(&["project", "new", "Widgets", "--key", "WID"])["url"]
        .as_str()
        .unwrap()
        .to_owned();
    let site = mock.url();
    let mut args = vec![
        "-p",
        &url,
        "external",
        "add",
        "jira",
        "jira",
        "--url",
        &site,
        "--key",
        "ABC",
        "--deployment",
        "cloud",
    ];
    args.extend_from_slice(extra);
    env.ok(&args);
    url
}

#[test]
fn jira_externals_are_added_with_their_own_flags() {
    let env = jira_env();
    let p = env.ok(&["project", "new", "Widgets", "--key", "WID"])["url"]
        .as_str()
        .unwrap()
        .to_owned();
    fn add<'a>(p: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec!["-p", p, "external", "add", "j", "jira"];
        args.extend_from_slice(extra);
        args
    }
    let e = env.err(&add(&p, &["--url", "https://acme.atlassian.net"]), 1);
    assert_eq!(e["kind"], "external_config");
    assert!(e["message"].as_str().unwrap().contains("--key"));
    let e = env.err(
        &add(
            &p,
            &[
                "--url",
                "acme.atlassian.net",
                "--key",
                "ABC",
                "--repo",
                "o/r",
            ],
        ),
        1,
    );
    assert_eq!(e["kind"], "external_config");
    assert!(e["message"].as_str().unwrap().contains("--repo"));
    let e = env.err(
        &add(
            &p,
            &[
                "--url",
                "acme.atlassian.net",
                "--key",
                "ABC",
                "--jql",
                "a = b ORDER BY c",
            ],
        ),
        1,
    );
    assert_eq!(e["kind"], "external_config");
    let e = env.err(
        &add(
            &p,
            &[
                "--url",
                "acme.atlassian.net",
                "--key",
                "ABC",
                "--status-map",
                "Review=nope",
            ],
        ),
        1,
    );
    assert_eq!(e["kind"], "external_config");
    let e = env.err(
        &[
            "-p", &p, "external", "add", "g", "github", "--repo", "o/r", "--key", "ABC",
        ],
        1,
    );
    assert_eq!(e["kind"], "external_config");

    let out = env.ok(&add(
        &p,
        &[
            "--url",
            "acme.atlassian.net",
            "--key",
            "abc",
            "--jql",
            "labels = backend",
            "--status-map",
            "In Review=doing",
            "--issue-type",
            "Bug",
        ],
    ));
    assert_eq!(out["kind"], "jira");
    assert_eq!(out["url"], "https://acme.atlassian.net");
    assert_eq!(out["project"], "ABC");
    assert_eq!(out["deployment"], "cloud");
    assert_eq!(out["status_map"]["In Review"], "doing");
    let text = env.text(&["-p", &p, "external", "show", "j"]);
    assert!(text.contains("jql             labels = backend"), "{text}");
    assert!(text.contains("issue type      Bug"), "{text}");
    let text = env.text(&["-p", &p, "external", "list"]);
    assert!(
        text.contains("j  jira  ABC @ acme.atlassian.net  (labels = backend)"),
        "{text}"
    );
}

#[test]
fn jira_credentials_come_from_the_environment_or_netrc() {
    let mock = MockJira::cloud();
    mock.require_auth(JIRA_BASIC);
    mock.add_issue("ABC", "One", |_| {});
    let mut env = jira_env();
    let p = project_with_jira(&env, &mock, &[]);

    env.extra.clear();
    let e = env.err(&["-p", &p, "external", "sync"], 1);
    assert_eq!(e["kind"], "no_token");
    assert!(
        e["message"].as_str().unwrap().contains("JIRA_API_TOKEN"),
        "{e}"
    );

    // A token without a user: Cloud needs the email.
    env.extra = vec![("JIRA_API_TOKEN".into(), "jira-token".into())];
    let e = env.err(&["-p", &p, "external", "sync"], 1);
    assert_eq!(e["kind"], "external_config");
    assert!(e["message"].as_str().unwrap().contains("JIRA_USER"), "{e}");

    // ~/.netrc's entry for the site has both.
    env.extra.clear();
    std::fs::create_dir_all(env.path("home")).unwrap();
    std::fs::write(
        env.path("home").join(".netrc"),
        "machine 127.0.0.1 login me@acme.io password jira-token\n",
    )
    .unwrap();
    let out = env.ok(&["-p", &p, "external", "sync"]);
    assert_eq!(out["externals"][0]["created"], 1);

    // Wrong credentials are reported as Jira's refusal.
    env.extra = vec![
        ("JIRA_API_TOKEN".into(), "wrong".into()),
        ("JIRA_USER".into(), "me@acme.io".into()),
    ];
    let e = env.err(&["-p", &p, "external", "sync"], 1);
    assert_eq!(e["kind"], "jira_auth");
}

#[test]
fn jira_sync_diff_push_publish_link_and_comment() {
    let mock = MockJira::cloud();
    mock.require_auth(JIRA_BASIC);
    mock.add_user("557058:ada", "ada", "Ada Lovelace");
    mock.add_issue("ABC", "Upstream title", |i| {
        i.description = Some("Body".into());
        i.labels = vec!["backend".into()];
    });
    mock.add_issue("ABC", "Started", |i| i.set_status("In Progress", None));
    let env = jira_env();
    let p = project_with_jira(&env, &mock, &[]);

    let out = env.ok(&["-p", &p, "external", "sync"]);
    assert_eq!(out["externals"][0]["created"], 2);
    assert_eq!(out["externals"][0]["repo"], "ABC @ 127.0.0.1");
    assert!(mock.writes().is_empty());
    let id = env.id_of(&p, "Upstream title");
    assert_eq!(
        env.ok(&["-p", &p, "show", &env.id_of(&p, "Started")])["status"],
        "doing"
    );

    // Local edits: status, diff, then push through a transition.
    env.ok(&[
        "-p",
        &p,
        "edit",
        &id,
        "--title",
        "Better title",
        "--assignee",
        "Ada Lovelace",
        "--due",
        "2027-02-01",
    ]);
    env.ok(&["-p", &p, "done", &id]);
    let status = env.ok(&["-p", &p, "external", "status", &id]);
    assert_eq!(
        status["links"][0]["differs_locally"],
        serde_json::json!(["title", "status", "assignee", "deadline"])
    );
    let text = env.text(&["-p", &p, "external", "diff", &id]);
    assert!(
        text.contains(
            "title        local \"Better title\"  jira \"Upstream title\"  (changed locally"
        ),
        "{text}"
    );
    let dry = env.ok(&["-p", &p, "external", "push", &id, "--dry-run"]);
    assert_eq!(dry["pushed"], false);
    assert_eq!(dry["request"]["transition"]["to"], "Done");
    assert_eq!(dry["request"]["fields"]["duedate"], "2027-02-01");
    assert!(mock.writes().is_empty(), "a dry run writes nothing");
    let out = env.ok(&["-p", &p, "external", "push", &id]);
    assert_eq!(out["pushed"], true);
    let issue = mock.issue("ABC-1");
    assert_eq!(issue.summary, "Better title");
    assert_eq!(issue.status, "Done");
    assert_eq!(issue.resolution.as_deref(), Some("Done"));
    assert_eq!(issue.assignee.as_deref(), Some("557058:ada"));
    let status = env.ok(&["-p", &p, "external", "status", &id]);
    assert_eq!(status["links"][0]["differs_locally"], serde_json::json!([]));

    // Publish a local task; the retry finds it by its property.
    let local = env.ok(&["-p", &p, "add", "Local idea", "--tag", "ui"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let dry = env.ok(&[
        "-p",
        &p,
        "external",
        "publish",
        &local,
        "--to",
        "jira",
        "--labels",
        "--dry-run",
    ]);
    assert_eq!(dry["request"]["fields"]["summary"], "Local idea");
    assert_eq!(
        dry["request"]["fields"]["labels"],
        serde_json::json!(["ui"])
    );
    let out = env.ok(&[
        "-p", &p, "external", "publish", &local, "--to", "jira", "--labels",
    ]);
    assert_eq!(out["issue"]["key"], "ABC-3");
    assert_eq!(
        mock.issue("ABC-3").properties["taskr"]["task"],
        env.ok(&["-p", &p, "show", &local])["url"]
    );
    let e = env.err(
        &["-p", &p, "external", "publish", &local, "--to", "jira"],
        1,
    );
    assert_eq!(e["kind"], "already_linked");

    // Link: by key or bare number, to this project only.
    mock.add_issue("ABC", "Existing", |_| {});
    let other = env.ok(&["-p", &p, "add", "To link"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let e = env.err(&["-p", &p, "external", "link", &other, "jira:XYZ-4"], 1);
    assert_eq!(e["kind"], "invalid_input");
    let e = env.err(&["-p", &p, "external", "link", &other, "jira:ABC-1"], 1);
    assert_eq!(e["kind"], "already_linked");
    let e = env.err(&["-p", &p, "external", "link", &other, "jira:99"], 1);
    assert_eq!(e["kind"], "jira_not_found");
    let out = env.ok(&["-p", &p, "external", "link", &other, "jira:4"]);
    assert_eq!(out["key"], "ABC-4");
    assert_eq!(env.ok(&["-p", &p, "show", &other])["title"], "Existing");

    // Comment.
    let out = env.ok(&["-p", &p, "external", "comment", &other, "Hello Jira"]);
    assert!(
        out["comment_url"]
            .as_str()
            .unwrap()
            .contains("/browse/ABC-4?focusedCommentId=")
    );
    assert_eq!(
        mock.comments(),
        [("ABC-4".to_owned(), "Hello Jira".to_owned())]
    );

    // The next sync sees nothing new.
    let out = env.ok(&["-p", &p, "external", "sync", "--full"]);
    assert_eq!(out["externals"][0]["created"], 0);
    assert_eq!(out["externals"][0]["updated"], 0);
}
