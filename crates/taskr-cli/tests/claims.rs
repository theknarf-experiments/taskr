//! End-to-end tests of filters (`taskr list`) and claims (`claim`, `claim --next`, `next`,
//! `release`), with the clock pinned through `TASKR_NOW`.

use std::path::PathBuf;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;
use tempfile::TempDir;

/// The clock the tests run at (tasks are due in 2027).
const NOW: &str = "2027-01-01T00:00:00Z";
const NOW_MS: i64 = 1_798_761_600_000;
const MINUTE: i64 = 60_000;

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

    /// `taskr` with this env's store and config at [`NOW`].
    fn cmd(&self) -> Command {
        self.cmd_at(NOW)
    }

    fn cmd_at(&self, now: &str) -> Command {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("taskr"));
        cmd.env("TASKR_DATA_DIR", self.data_dir())
            .env("TASKR_CONFIG", self.dir.path().join("config.toml"))
            .env("TASKR_NOW", now)
            .env("NO_COLOR", "1")
            .env_remove("TASKR_PROJECT")
            .env_remove("TASKR_AS")
            .env_remove("TASKR_LOG");
        cmd
    }

    fn ok_at(&self, now: &str, project: &str, args: &[&str]) -> Value {
        let out = self
            .cmd_at(now)
            .args(["--json", "-p", project])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "taskr {args:?} failed ({:?}):\n{}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        parse_one(&out.stdout)
    }

    fn ok(&self, project: &str, args: &[&str]) -> Value {
        self.ok_at(NOW, project, args)
    }

    fn err_at(&self, now: &str, project: &str, args: &[&str], code: i32) -> Value {
        let out = self
            .cmd_at(now)
            .args(["--json", "-p", project])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(code),
            "taskr {args:?}:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        parse_one(&out.stdout)["error"].clone()
    }

    fn err(&self, project: &str, args: &[&str], code: i32) -> Value {
        self.err_at(NOW, project, args, code)
    }

    fn project(&self) -> String {
        let out = self
            .cmd()
            .args(["--json", "project", "new", "Claims", "--key", "TSK"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        parse_one(&out)["url"].as_str().unwrap().to_owned()
    }

    /// Adds a task; its short id.
    fn add(&self, project: &str, title: &str, args: &[&str]) -> String {
        let mut all = vec!["add", title];
        all.extend_from_slice(args);
        self.ok(project, &all)["id"].as_str().unwrap().to_owned()
    }

    /// The ids `taskr list args…` prints, in order.
    fn list(&self, project: &str, args: &[&str]) -> Vec<String> {
        let mut all = vec!["list"];
        all.extend_from_slice(args);
        ids(&self.ok(project, &all))
    }
}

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

fn owned(ids: &[&String]) -> Vec<String> {
    ids.iter().map(|s| (*s).clone()).collect()
}

fn at(offset_ms: i64) -> String {
    (NOW_MS + offset_ms).to_string()
}

#[test]
fn list_filters() {
    let env = Env::new();
    let p = env.project();
    let a = env.add(
        &p,
        "Write the parser",
        &[
            "--priority",
            "5",
            "--tag",
            "backend",
            "--due",
            "2027-01-10T12:00:00Z",
        ],
    );
    let b = env.add(&p, "Document it", &["--priority", "1", "--dep", &a]);
    let c = env.add(&p, "Login page", &["--due", "2027-03-01T12:00:00Z"]);
    env.ok(&p, &["edit", &c, "--assignee", "tester"]);
    let d = env.add(&p, "Old chore", &[]);
    env.ok(&p, &["done", &d]);

    // Default: open tasks; priority first (unset last), then due date.
    assert_eq!(env.list(&p, &[]), owned(&[&a, &b, &c]));
    assert_eq!(env.list(&p, &["ready:true"]), owned(&[&a, &c]));
    assert_eq!(env.list(&p, &["blocked:true"]), owned(&[&b]));
    assert_eq!(env.list(&p, &["assignee:me"]), owned(&[&c]));
    assert_eq!(
        env.list(&p, &["--as", "someone-else", "assignee:me"]),
        Vec::<String>::new()
    );
    assert_eq!(
        env.list(&p, &["assignee:none", "open:true"]),
        owned(&[&a, &b])
    );
    assert_eq!(env.list(&p, &["priority:>=2"]), owned(&[&a]));
    // A filter replaces the default: done tasks match too.
    assert_eq!(env.list(&p, &["priority:none"]), owned(&[&c, &d]));
    assert_eq!(env.list(&p, &["done:true"]), owned(&[&d]));
    assert_eq!(env.list(&p, &["due:<now+30d"]), owned(&[&a]));
    assert_eq!(env.list(&p, &["due:2027-03-01"]), owned(&[&c]));
    assert_eq!(env.list(&p, &["due:none"]), owned(&[&b, &d]));
    // Negation (a leading `-` is a filter term, not an option), ORs, free text.
    assert_eq!(
        env.list(&p, &["-tag:backend", "open:true"]),
        owned(&[&b, &c])
    );
    assert_eq!(
        env.list(&p, &["status:todo,done", "-priority:none"]),
        owned(&[&a, &b])
    );
    assert_eq!(env.list(&p, &["LOGIN"]), owned(&[&c]));
    assert_eq!(env.list(&p, &["open:true tag:backend"]), owned(&[&a]));
    // Finishing the dependency unblocks.
    env.ok(&p, &["done", &a]);
    assert_eq!(env.list(&p, &["ready:true"]), owned(&[&b, &c]));

    env.cmd()
        .args(["-p", &p, "list", "tag:nothing"])
        .assert()
        .success()
        .stdout("No tasks match.\n");
}

#[test]
fn explain_prints_the_datalog() {
    let env = Env::new();
    let p = env.project();
    let out = env.ok(&p, &["list", "--explain", "ready:true", "tag:backend"]);
    assert_eq!(out["filter"], "ready:true tag:backend");
    let datalog = out["datalog"].as_str().unwrap();
    assert!(datalog.contains(".rule"), "{datalog}");
    assert!(datalog.contains("ready(T)"), "{datalog}");
    assert!(datalog.contains("\"backend\""), "{datalog}");
    // Without a filter: the default.
    let out = env.ok(&p, &["list", "--explain"]);
    assert_eq!(out["filter"], "open:true");
    // Human: the program alone; no project needed.
    env.cmd()
        .args(["list", "--explain", "priority:>3"])
        .assert()
        .success()
        .stdout(predicate::str::contains("matches(T)"));
}

#[test]
fn filter_syntax_errors_exit_2() {
    let env = Env::new();
    let p = env.project();
    let e = env.err(&p, &["list", "ready:true", "stauts:todo"], 2);
    assert_eq!(e["kind"], "filter_syntax");
    assert_eq!(e["filter"], "ready:true stauts:todo");
    assert_eq!(e["errors"][0]["start"], 11);
    let report = e["report"].as_str().unwrap();
    assert!(report.contains("stauts:todo"), "{report}");
    assert!(report.contains("status"), "a suggestion: {report}");
    // For people: the ariadne report on stderr, no colors off a terminal.
    env.cmd()
        .args(["-p", &p, "list", "priority:>high"])
        .assert()
        .code(2)
        .stdout("")
        .stderr(
            predicate::str::contains("invalid filter `priority:>high`")
                .and(predicate::str::contains("priority:>high"))
                .and(predicate::str::contains("\x1b[").not()),
        );
    // Every filter-taking command.
    assert_eq!(
        env.err(&p, &["claim", "--next", "tag:"], 2)["kind"],
        "filter_syntax"
    );
    assert_eq!(
        env.err(&p, &["list", "--explain", "bogus:x"], 2)["kind"],
        "filter_syntax"
    );
}

#[test]
fn claim_renew_release() {
    let env = Env::new();
    let p = env.project();
    let a = env.add(&p, "Task A", &[]);

    let c = env.ok(&p, &["--as", "alice", "claim", &a]);
    assert_eq!(c["id"], a.as_str());
    assert_eq!(c["claim"]["by"], "alice");
    assert_eq!(c["claim"]["until"], "2027-01-01T00:30:00Z");
    assert_eq!(env.list(&p, &["ready:true"]), Vec::<String>::new());
    assert_eq!(env.list(&p, &["claimed:true"]), owned(&[&a]));
    assert_eq!(
        env.list(&p, &["--as", "alice", "claimed_by:me"]),
        owned(&[&a])
    );

    // Someone else can't claim, renew or release it.
    let e = env.err(&p, &["--as", "bob", "claim", &a], 1);
    assert_eq!(e["kind"], "claimed");
    assert_eq!(e["by"], "alice");
    assert_eq!(e["until"], "2027-01-01T00:30:00Z");
    assert_eq!(
        env.err(&p, &["--as", "bob", "claim", &a, "--renew"], 1)["kind"],
        "claimed"
    );
    assert_eq!(
        env.err(&p, &["--as", "bob", "release", &a], 1)["kind"],
        "claimed"
    );

    // The holder renews from a later clock.
    let r = env.ok_at(
        &at(20 * MINUTE),
        &p,
        &["--as", "alice", "claim", &a, "--renew", "--for", "2h"],
    );
    assert_eq!(r["claim"]["until"], "2027-01-01T02:20:00Z");
    env.cmd()
        .args(["-p", &p, "--as", "alice", "claim", &a, "--renew"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("Renewed TSK-"));

    // Release; then there's nothing to renew or release.
    let r = env.ok(&p, &["--as", "alice", "release", &a]);
    assert_eq!(r["claim"], Value::Null);
    assert_eq!(
        env.err(&p, &["--as", "alice", "claim", &a, "--renew"], 1)["kind"],
        "not_claimed"
    );
    env.cmd()
        .args(["-p", &p, "--as", "alice", "release", &a])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("Not claimed: TSK-"));

    // `done` ends the claim; a finished task can't be claimed.
    env.ok(&p, &["--as", "alice", "claim", &a]);
    assert_eq!(env.ok(&p, &["done", &a])["claim"], Value::Null);
    assert_eq!(env.err(&p, &["claim", &a], 1)["kind"], "task_closed");

    // Bad input.
    assert_eq!(
        env.err(&p, &["claim", &a, "--for", "soon"], 1)["kind"],
        "invalid_duration"
    );
    assert_eq!(env.err(&p, &["claim"], 2)["kind"], "usage");
    assert_eq!(
        env.err(&p, &["claim", "--next", "--renew"], 2)["kind"],
        "usage"
    );
}

#[test]
fn claim_next_takes_the_best_ready_task() {
    let env = Env::new();
    let p = env.project();
    let low = env.add(&p, "Low", &["--priority", "1"]);
    let none = env.add(&p, "Unprioritised", &[]);
    let high_late = env.add(
        &p,
        "High, due later",
        &["--priority", "5", "--due", "2027-02-01T12:00:00Z"],
    );
    let high_soon = env.add(
        &p,
        "High, due sooner",
        &["--priority", "5", "--due", "2027-01-15T12:00:00Z"],
    );
    let high_undated = env.add(&p, "High, no due date", &["--priority", "5"]);
    let blocked = env.add(&p, "Blocked", &["--priority", "9", "--dep", &low]);
    let tagged = env.add(&p, "Tagged", &["--tag", "agent"]);

    // A filter narrows the candidates (ANDed with ready:true).
    let t = env.ok(&p, &["--as", "w", "claim", "--next", "tag:agent"]);
    assert_eq!(t["id"], tagged.as_str());
    let e = env.err(&p, &["--as", "w", "claim", "--next", "tag:agent"], 1);
    assert_eq!(e["kind"], "nothing_ready");
    assert_eq!(e["filter"], "tag:agent");

    // Priority (highest first), then due date (soonest first, none last), then oldest first;
    // `blocked` is skipped until its dependency is done. `next` is the same command.
    let mut order = Vec::new();
    for i in 0..5 {
        let args: &[&str] = if i % 2 == 0 {
            &["--as", "w", "claim", "--next"]
        } else {
            &["--as", "w", "next", "--for", "1h"]
        };
        let t = env.ok(&p, args);
        assert_eq!(t["claim"]["by"], "w");
        order.push(t["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        order,
        owned(&[&high_soon, &high_late, &high_undated, &low, &none])
    );
    let e = env.err(&p, &["--as", "w", "claim", "--next"], 1);
    assert_eq!(e["kind"], "nothing_ready");
    env.cmd()
        .args(["-p", &p, "claim", "--next"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no ready task to claim"));

    env.ok(&p, &["done", &low]);
    assert_eq!(env.ok(&p, &["claim", "--next"])["id"], blocked.as_str());
}

#[test]
fn expired_leases_are_claimable_again() {
    let env = Env::new();
    let p = env.project();
    let a = env.add(&p, "Task A", &[]);
    env.ok(&p, &["--as", "crashed", "claim", &a, "--for", "30m"]);

    // Still running a minute before it ends.
    let before = at(29 * MINUTE);
    assert_eq!(
        env.err_at(&before, &p, &["--as", "bob", "claim", "--next"], 1)["kind"],
        "nothing_ready"
    );
    assert_eq!(
        env.err_at(&before, &p, &["--as", "bob", "claim", &a], 1)["kind"],
        "claimed"
    );
    // Over at its end: ready again, and anyone may claim it.
    let after = at(30 * MINUTE);
    let list = env.ok_at(&after, &p, &["list", "ready:true"]);
    assert_eq!(ids(&list), owned(&[&a]));
    let t = env.ok_at(&after, &p, &["--as", "bob", "claim", "--next"]);
    assert_eq!(t["id"], a.as_str());
    assert_eq!(t["claim"]["by"], "bob");
    assert_eq!(t["claim"]["until"], "2027-01-01T01:00:00Z");
}

/// Workers racing on one store (no server: each waits its turn for the store) never get the
/// same task.
#[test]
fn racing_workers_get_different_tasks() {
    let env = Env::new();
    let p = env.project();
    let tasks: Vec<String> = (0..4)
        .map(|i| env.add(&p, &format!("Task {i}"), &["--priority", "1"]))
        .collect();

    let got: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let (env, p) = (&env, &p);
                s.spawn(move || {
                    let worker = format!("worker-{i}");
                    for _ in 0..50 {
                        let out = env
                            .cmd()
                            .args(["--json", "-p", p, "--as", &worker, "claim", "--next"])
                            .output()
                            .unwrap();
                        match out.status.code() {
                            Some(0) => {
                                let t = parse_one(&out.stdout);
                                assert_eq!(t["claim"]["by"], worker.as_str());
                                return t["id"].as_str().unwrap().to_owned();
                            }
                            // The store is busy with another worker: try again.
                            Some(3) => std::thread::sleep(std::time::Duration::from_millis(50)),
                            other => panic!(
                                "{worker}: {other:?} {}",
                                String::from_utf8_lossy(&out.stdout)
                            ),
                        }
                    }
                    panic!("{worker}: the store stayed locked");
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut got_sorted = got.clone();
    got_sorted.sort();
    let mut want = tasks;
    want.sort();
    assert_eq!(got_sorted, want, "each worker got its own task: {got:?}");
}
