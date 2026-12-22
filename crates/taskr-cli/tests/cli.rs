//! End-to-end tests: the real `taskr` binary, each test with its own store and config.

use std::path::PathBuf;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;
use taskr_model::{DocUrl, Document, Project, Task, Timestamp};
use taskr_sync::Repo;
use tempfile::TempDir;

/// A private store and config for one test.
struct Env {
    dir: TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "name = \"tester\"\n").unwrap();
        Self { dir }
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    /// `taskr` with this env's store and config, and nothing from the caller's environment.
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("taskr"));
        cmd.env("TASKR_DATA_DIR", self.data_dir())
            .env("TASKR_CONFIG", self.dir.path().join("config.toml"))
            .env("NO_COLOR", "1")
            .env_remove("TASKR_PROJECT")
            .env_remove("TASKR_AS");
        cmd
    }

    /// `taskr --json -p <project> args…`, which must succeed; its JSON output.
    fn ok(&self, project: &str, args: &[&str]) -> Value {
        let out = self
            .cmd()
            .args(["--json", "-p", project])
            .args(args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        parse_one(&out)
    }

    /// `taskr --json -p <project> args…`, which must fail with `code`; its `error` object.
    fn err(&self, project: &str, args: &[&str], code: i32) -> Value {
        let out = self
            .cmd()
            .args(["--json", "-p", project])
            .args(args)
            .assert()
            .code(code)
            .get_output()
            .stdout
            .clone();
        parse_one(&out)["error"].clone()
    }

    /// A new project; its URL.
    fn project(&self, name: &str, key: &str) -> String {
        let out = self
            .cmd()
            .args(["--json", "project", "new", name, "--key", key])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        parse_one(&out)["url"].as_str().unwrap().to_owned()
    }
}

/// Exactly one JSON value on stdout.
fn parse_one(out: &[u8]) -> Value {
    let text = std::str::from_utf8(out).unwrap();
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let value = values.next().expect("no JSON output").unwrap();
    assert!(values.next().is_none(), "more than one JSON value: {text}");
    value
}

fn ids(list: &Value) -> Vec<String> {
    list["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn show_clips_long_meta_values_but_json_keeps_them() {
    let env = Env::new();
    let p = env.project("Clip", "CL");
    let notes = format!("Design notes\n{}", "lorem ipsum ".repeat(2000));
    let id = env.ok(&p, &["add", "Notes"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let t = env.ok(&p, &["edit", &id, "--meta", &format!("design={notes}")]);
    assert_eq!(t["meta"]["design"], notes.as_str());
    let out = env
        .cmd()
        .args(["-p", &p, "show", &id])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let out = String::from_utf8(out).unwrap();
    let line = out.lines().find(|l| l.contains("design =")).unwrap();
    let chars = notes.chars().count();
    assert_eq!(
        line.trim(),
        format!("design = Design notes… (2 lines, {chars} chars; --json shows it all)")
    );
    assert!(!out.contains("lorem"), "{out}");
    assert_eq!(env.ok(&p, &["show", &id])["meta"]["design"], notes.as_str());
}

#[test]
fn task_lifecycle() {
    let env = Env::new();
    let p = env.project("taskr", "TSK");

    let a = env.ok(
        &p,
        &[
            "add",
            "Write the parser",
            "--tag",
            "Backend",
            "--priority",
            "5",
        ],
    );
    let a_id = a["id"].as_str().unwrap().to_owned();
    assert!(a_id.starts_with("TSK-"));
    assert_eq!(a["status"], "todo");
    assert_eq!(a["category"], "todo");
    assert_eq!(a["tags"], serde_json::json!(["backend"]));

    let b = env.ok(
        &p,
        &[
            "add",
            "Ship it",
            "-d",
            "All of it",
            "--dep",
            &a_id,
            "--priority",
            "10",
            "--due",
            "2027-01-15T09:00:00Z",
        ],
    );
    let b_id = b["id"].as_str().unwrap().to_owned();
    assert_eq!(b["due"], "2027-01-15T09:00:00Z");
    assert_eq!(b["description"], "All of it");
    assert_eq!(b["depends_on"][0]["id"], a_id.as_str());
    let c = env.ok(&p, &["add", "No priority", "--due", "2027-02-01"]);
    let c_id = c["id"].as_str().unwrap().to_owned();

    // Default list: open tasks by priority (unset last).
    let list = env.ok(&p, &["list"]);
    assert_eq!(ids(&list), [b_id.clone(), a_id.clone(), c_id.clone()]);
    let row = &list["tasks"][0];
    for field in [
        "id",
        "url",
        "title",
        "status",
        "category",
        "priority",
        "tags",
        "assignee",
        "due",
        "created_at",
        "depends_on",
    ] {
        assert!(row.get(field).is_some(), "row lacks {field}: {row}");
    }
    env.cmd()
        .args(["-p", &p, "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ID").and(predicate::str::contains("Ship it")));
    assert_eq!(
        ids(&env.ok(&p, &["list", "tag:backend"])),
        std::slice::from_ref(&a_id)
    );

    // Show, human and JSON; short ids without the key and full URLs resolve too.
    let short = a_id.strip_prefix("TSK-").unwrap();
    assert_eq!(env.ok(&p, &["show", short])["title"], "Write the parser");
    let url = a["url"].as_str().unwrap();
    assert_eq!(env.ok(&p, &["show", url])["id"], a_id.as_str());
    env.cmd()
        .args(["-p", &p, "show", &b_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("All of it").and(predicate::str::contains(&a_id)));

    // Edit.
    let e = env.ok(
        &p,
        &[
            "edit",
            &a_id,
            "--title",
            "Write the lexer",
            "--tag",
            "-backend",
            "--tag",
            "+lexer",
            "--assignee",
            "alice",
            "--meta",
            "agent=claude",
            "--no-priority",
        ],
    );
    assert_eq!(e["title"], "Write the lexer");
    assert_eq!(e["tags"], serde_json::json!(["lexer"]));
    assert_eq!(e["assignee"], "alice");
    assert_eq!(e["priority"], Value::Null);
    assert_eq!(e["meta"]["agent"], "claude");
    let fields: Vec<_> = e["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h["field"].as_str().unwrap(), h["by"].as_str().unwrap()))
        .collect();
    assert_eq!(
        fields,
        [
            ("title", "tester"),
            ("assignee", "tester"),
            ("priority", "tester")
        ]
    );
    let e = env.ok(&p, &["edit", &a_id, "--unset-meta", "agent", "--unassign"]);
    assert_eq!(e["meta"], serde_json::json!({}));
    assert_eq!(e["assignee"], Value::Null);

    // Status sugar; --as is recorded.
    let s = env.ok(&p, &["--as", "bot", "start", &a_id]);
    assert_eq!(s["status"], "doing");
    // Whoever starts it is doing it: the actor, not the login user.
    assert_eq!(s["assignee"], "bot");
    assert_eq!(
        s["history"].as_array().unwrap().last().unwrap()["by"],
        "bot"
    );
    let d = env.ok(&p, &["done", &a_id, "--commit", "abc123", "--pr", "#7"]);
    assert_eq!(d["status"], "done");
    assert_eq!(d["links"][0]["kind"], "commit");
    assert_eq!(d["links"][0]["reference"], "abc123");
    assert_eq!(d["links"][1]["kind"], "pr");
    let x = env.ok(&p, &["add", "Drop me"]);
    let x_id = x["id"].as_str().unwrap().to_owned();
    assert_eq!(env.ok(&p, &["cancel", &x_id])["status"], "cancelled");
    let e = env.err(&p, &["status", &c_id, "review"], 1);
    assert_eq!(e["kind"], "unknown_status");
    assert_eq!(
        e["valid"],
        serde_json::json!(["todo", "doing", "done", "cancelled"])
    );
    assert_eq!(ids(&env.ok(&p, &["list"])), [b_id.clone(), c_id.clone()]);

    // Links.
    let l = env.ok(
        &p,
        &[
            "link",
            &c_id,
            "--url",
            "https://example.com",
            "--note",
            "spec",
        ],
    );
    assert_eq!(l["links"][0]["kind"], "url");
    assert_eq!(l["links"][0]["note"], "spec");

    // Dependencies: B -> A exists; A -> B would close a cycle.
    let e = env.err(&p, &["dep", "add", &a_id, &b_id], 1);
    assert_eq!(e["kind"], "dependency_cycle");
    assert_eq!(e["path"], serde_json::json!([a_id, b_id, a_id]));
    let e = env.err(&p, &["dep", "add", &a_id, &a_id], 1);
    assert_eq!(e["kind"], "self_dependency");
    let ok = env.ok(&p, &["dep", "add", &c_id, &b_id]);
    assert_eq!(ok["depends_on"][0]["id"], b_id.as_str());
    let ok = env.ok(&p, &["dep", "rm", &b_id, &a_id]);
    assert_eq!(ok["depends_on"], serde_json::json!([]));
}

#[test]
fn workflow_commands() {
    let env = Env::new();
    let p = env.project("flow", "FLO");
    let statuses = |v: &Value| -> Vec<String> {
        v["workflow"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let w = env.ok(
        &p,
        &[
            "workflow",
            "add",
            "review",
            "--name",
            "Review",
            "--category",
            "active",
            "--after",
            "doing",
        ],
    );
    assert_eq!(
        statuses(&w),
        ["todo", "doing", "review", "done", "cancelled"]
    );
    // Without a cancelled status, cancel has nowhere to go.
    let w = env.ok(&p, &["workflow", "rm", "cancelled"]);
    assert_eq!(statuses(&w), ["todo", "doing", "review", "done"]);
    let t = env.ok(&p, &["add", "Nowhere to go"]);
    let e = env.err(&p, &["cancel", t["id"].as_str().unwrap()], 1);
    assert_eq!(e["kind"], "no_status_in_category");
    let w = env.ok(
        &p,
        &[
            "workflow",
            "add",
            "wontfix",
            "--name",
            "Won't fix",
            "--category",
            "cancelled",
        ],
    );
    assert_eq!(statuses(&w), ["todo", "doing", "review", "done", "wontfix"]);
    let w = env.ok(&p, &["workflow", "move", "review", "--first"]);
    assert_eq!(statuses(&w), ["review", "todo", "doing", "done", "wontfix"]);
    let w = env.ok(&p, &["workflow", "move", "review", "--after", "doing"]);
    assert_eq!(statuses(&w), ["todo", "doing", "review", "done", "wontfix"]);
    let w = env.ok(&p, &["workflow", "rename", "review", "In review"]);
    assert_eq!(w["workflow"][2]["name"], "In review");

    // cancel now has a status to go to.
    let t = env.ok(&p, &["add", "Drop me"]);
    let id = t["id"].as_str().unwrap();
    assert_eq!(env.ok(&p, &["status", id, "review"])["category"], "active");
    let e = env.err(&p, &["workflow", "rm", "review"], 1);
    assert_eq!(e["kind"], "status_in_use");
    assert_eq!(env.ok(&p, &["cancel", id])["status"], "wontfix");
    let w = env.ok(&p, &["workflow", "rm", "review"]);
    assert_eq!(statuses(&w), ["todo", "doing", "done", "wontfix"]);

    let e = env.err(&p, &["workflow", "rm", "done"], 1);
    assert_eq!(e["kind"], "last_status");
    let e = env.err(
        &p,
        &[
            "workflow",
            "add",
            "Bad Id",
            "--name",
            "x",
            "--category",
            "todo",
        ],
        1,
    );
    assert_eq!(e["kind"], "invalid_status_id");
    let e = env.err(&p, &["workflow", "move", "nope", "--last"], 1);
    assert_eq!(e["kind"], "unknown_status");
    // A clap error with --json is JSON too.
    let e = env.err(&p, &["workflow", "move", "todo"], 2);
    assert_eq!(e["kind"], "usage");
}

#[test]
fn boards_and_projects() {
    let env = Env::new();
    let p = env.project("alpha", "ALP");
    env.project("beta", "BET");

    let list = env.ok(&p, &["project", "list"]);
    let names: Vec<_> = list["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "beta"]);

    let b = env.ok(&p, &["board", "new", "Sprint"]);
    assert_eq!(b["name"], "Sprint");
    let e = env.err(&p, &["board", "new", "sprint"], 1);
    assert_eq!(e["kind"], "duplicate_board");
    assert_eq!(
        env.ok(&p, &["board", "list"])["boards"][0]["name"],
        "Sprint"
    );
    let shown = env.ok(&p, &["board", "show", "sprint"]);
    assert_eq!(shown["url"], b["url"]);
    assert_eq!(shown["components"], serde_json::json!([]));
    assert_eq!(
        env.err(&p, &["board", "show", "nope"], 1)["kind"],
        "not_found"
    );

    let show = env.ok(&p, &["project", "show"]);
    assert_eq!(show["key"], "ALP");
    assert_eq!(show["boards"][0]["name"], "Sprint");
    env.cmd()
        .args(["project", "new", "gamma"])
        .assert()
        .success()
        .stdout(predicate::str::contains("TASKR_PROJECT = \"automerge:"));
}

#[test]
fn project_selection() {
    let env = Env::new();
    let alpha = env.project("alpha", "ALP");
    let beta = env.project("beta", "BET");

    // No project: the error lists the local ones.
    let out = env
        .cmd()
        .args(["--json", "list"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let e = &parse_one(&out)["error"];
    assert_eq!(e["kind"], "no_project");
    assert_eq!(e["projects"].as_array().unwrap().len(), 2);
    env.cmd()
        .arg("list")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("alpha").and(predicate::str::contains("beta")));

    // The env var selects; the flag wins over it.
    let key = |out: &[u8]| parse_one(out)["key"].as_str().unwrap().to_owned();
    let out = env
        .cmd()
        .env("TASKR_PROJECT", &alpha)
        .args(["--json", "project", "show"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(key(&out), "ALP");
    let out = env
        .cmd()
        .env("TASKR_PROJECT", &alpha)
        .args(["--json", "--project", &beta, "project", "show"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(key(&out), "BET");

    let missing = DocUrl::random().to_string();
    assert_eq!(env.err(&missing, &["list"], 1)["kind"], "project_not_found");
    assert_eq!(env.err("bogus", &["list"], 1)["kind"], "invalid_url");
}

#[test]
fn short_id_errors() {
    let env = Env::new();
    // Two tasks whose ids differ only in the last byte share a long URL prefix.
    let (project, first) = {
        let repo = Repo::open(env.data_dir()).unwrap();
        let project = repo.create_value(&Project::new("ids", "IDS")).unwrap();
        let now = Timestamp::now();
        let mut urls = Vec::new();
        for last in [1u8, 2] {
            let mut bytes = [0x42u8; 16];
            bytes[15] = last;
            let url = DocUrl::from_bytes(bytes);
            let task = Task::new(project, format!("task {last}"), "todo", now);
            repo.create_with(url, task.new_doc().unwrap()).unwrap();
            repo.edit::<Project, _>(project, |p| Ok(p.add_task(url, now)))
                .unwrap();
            urls.push(url);
        }
        (project.to_string(), urls[0])
    };
    let prefix = &first.body()[..6];

    let e = env.err(&project, &["show", prefix], 1);
    assert_eq!(e["kind"], "ambiguous");
    let candidates = e["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["title"], "task 1");
    assert!(candidates[0]["id"].as_str().unwrap().starts_with("IDS-"));

    // The displayed short ids are unambiguous.
    let list = env.ok(&project, &["list"]);
    for id in ids(&list) {
        env.ok(&project, &["show", &id]);
    }

    assert_eq!(
        env.err(&project, &["show", "zzzzzz"], 1)["kind"],
        "not_found"
    );
    assert_eq!(
        env.err(&project, &["show", "IDS-0OIl"], 1)["kind"],
        "invalid_id"
    );
    assert_eq!(env.err(&project, &["show", "ab"], 1)["kind"], "invalid_id");
}

#[test]
fn store_locked() {
    let env = Env::new();
    let _repo = Repo::open(env.data_dir()).unwrap();
    let out = env
        .cmd()
        .args(["--json", "project", "list"])
        .assert()
        .code(3)
        .get_output()
        .stdout
        .clone();
    assert_eq!(parse_one(&out)["error"]["kind"], "store_locked");
    env.cmd()
        .args(["project", "list"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("in use by another taskr"));
}
