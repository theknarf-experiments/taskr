//! End-to-end tests for planning: estimates and pins on tasks, `taskr project planning`, and
//! (with the `plan` feature) `taskr plan`.

use assert_cmd::Command;
use serde_json::{Value, json};
use tempfile::TempDir;

/// A private store and config; dates read in UTC.
struct Env {
    dir: TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "name = \"tester\"\n").unwrap();
        Self { dir }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("taskr"));
        cmd.env("TASKR_DATA_DIR", self.dir.path().join("data"))
            .env("TASKR_CONFIG", self.dir.path().join("config.toml"))
            .env("NO_COLOR", "1")
            .env("TZ", "UTC")
            .env_remove("TASKR_PROJECT")
            .env_remove("TASKR_AS");
        cmd
    }

    fn run(&self, project: &str, args: &[&str], code: i32) -> Value {
        let out = self
            .cmd()
            .args(["--json", "-p", project])
            .args(args)
            .assert()
            .code(code)
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    }

    fn ok(&self, project: &str, args: &[&str]) -> Value {
        self.run(project, args, 0)
    }

    fn err(&self, project: &str, args: &[&str]) -> Value {
        self.run(project, args, 1)["error"].clone()
    }

    fn project(&self) -> String {
        let out = self
            .cmd()
            .args(["--json", "project", "new", "Plan", "--key", "PLN"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let v: Value = serde_json::from_slice(&out).unwrap();
        v["url"].as_str().unwrap().to_owned()
    }

    /// Adds a task; its short id.
    fn add(&self, project: &str, args: &[&str]) -> String {
        let v = self.ok(project, &[&["add"], args].concat());
        v["id"].as_str().unwrap().to_owned()
    }
}

#[test]
fn estimates_and_pins_are_edited_and_recorded() {
    let env = Env::new();
    let p = env.project();
    let a = env.add(&p, &["Spec", "--estimate", "1.5"]);
    assert_eq!(env.ok(&p, &["show", &a])["estimate"], 3);

    let t = env.ok(&p, &["edit", &a, "--estimate", "2d", "--pin", "2027-01-05"]);
    assert_eq!(t["estimate"], 4);
    assert_eq!(t["pinned_start"], "2027-01-05T00:00:00Z");
    let fields: Vec<&str> = t["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["field"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["estimate", "pinned_start"]);

    let t = env.ok(&p, &["edit", &a, "--no-estimate", "--unpin"]);
    assert_eq!(t["estimate"], Value::Null);
    assert_eq!(t["pinned_start"], Value::Null);

    assert_eq!(
        env.err(&p, &["edit", &a, "--estimate", "1.25"])["kind"],
        "invalid_estimate"
    );
}

#[test]
fn planning_settings() {
    let env = Env::new();
    let p = env.project();
    assert_eq!(
        env.ok(&p, &["project", "planning"]),
        json!({"capacity": 1, "workdays": ["mon", "tue", "wed", "thu", "fri"],
               "horizon_days": 60, "default": true})
    );
    let v = env.ok(
        &p,
        &[
            "project",
            "planning",
            "--capacity",
            "2",
            "--horizon",
            "30",
            "--workdays",
            "sun,mon,tue",
        ],
    );
    assert_eq!(
        v,
        json!({"capacity": 2, "workdays": ["mon", "tue", "sun"], "horizon_days": 30,
               "default": false})
    );
    assert_eq!(
        env.err(&p, &["project", "planning", "--capacity", "0"])["kind"],
        "invalid_planning"
    );
    assert_eq!(
        env.err(&p, &["project", "planning", "--workdays", "someday"])["kind"],
        "invalid_planning"
    );
    assert_eq!(
        env.ok(&p, &["project", "planning", "--reset"])["default"],
        true
    );
}

#[cfg(feature = "plan")]
#[test]
fn plan_json() {
    let env = Env::new();
    let p = env.project();
    let design = env.add(&p, &["Design", "--estimate", "2", "--priority", "3"]);
    let build = env.add(
        &p,
        &[
            "Build",
            "--estimate",
            "1",
            "--dep",
            &design,
            "--due",
            "2027-01-05",
        ],
    );
    let urgent = env.add(&p, &["Hotfix", "--estimate", "1", "--due", "2027-01-04"]);
    let someday = env.add(&p, &["Someday"]);
    let waits = env.add(&p, &["After someday", "--estimate", "1", "--dep", &someday]);

    // 2027-01-04 is a Monday. One lane: the hotfix is due today and goes first; the build
    // can't make Tuesday after two days of design.
    let plan = env.ok(&p, &["plan", "--today", "2027-01-04", "--days", "14"]);
    assert_eq!(plan["today"], "2027-01-04");
    assert_eq!(plan["horizon_days"], 14);
    assert_eq!(plan["horizon_slots"], 20);
    assert_eq!(plan["optimal"], true);
    assert_eq!(plan["stopped_by"], Value::Null);
    let rows: Vec<(String, String, String, String, String)> = plan["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let s = |k: &str| e[k].as_str().unwrap().to_owned();
            (
                s("id"),
                s("start"),
                s("start_half"),
                s("finish"),
                s("finish_half"),
            )
        })
        .collect();
    let row = |id: &str, a: &str, ah: &str, b: &str, bh: &str| {
        (id.to_owned(), a.into(), ah.into(), b.into(), bh.into())
    };
    assert_eq!(
        rows,
        [
            row(&urgent, "2027-01-04", "am", "2027-01-04", "pm"),
            row(&design, "2027-01-05", "am", "2027-01-06", "pm"),
            row(&build, "2027-01-07", "am", "2027-01-07", "pm"),
        ]
    );
    let build_entry = &plan["entries"][2];
    assert_eq!(build_entry["estimate"], 2);
    assert_eq!(build_entry["deadline"], "2027-01-05");
    assert_eq!(build_entry["late_by_slots"], 4);
    assert_eq!(build_entry["pinned"], false);
    assert_eq!(
        plan["at_risk"],
        json!([{"id": build, "url": build_entry["url"], "title": "Build",
                "deadline": "2027-01-05", "late_by_slots": 4}])
    );
    let unplanned: Vec<(&str, &str)> = plan["unplanned"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| (u["title"].as_str().unwrap(), u["reason"].as_str().unwrap()))
        .collect();
    assert!(unplanned.contains(&("Someday", "no_estimate")));
    assert!(unplanned.contains(&("After someday", "waits_for_unplanned")));
    let after = plan["unplanned"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == waits.as_str())
        .unwrap();
    assert_eq!(after["waits_for"], json!([someday]));

    // Same input, same plan; and a previous plan is accepted.
    let again = env.ok(&p, &["plan", "--today", "2027-01-04", "--days", "14"]);
    assert_eq!(again, plan);
    let file = env.dir.path().join("previous.json");
    std::fs::write(&file, plan.to_string()).unwrap();
    let stable = env.ok(
        &p,
        &[
            "plan",
            "--today",
            "2027-01-04",
            "--days",
            "14",
            "--previous",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(stable["entries"], plan["entries"]);
    assert_eq!(stable["cost"]["movement"], 0);

    // Two pins on the same morning with one lane can't both hold.
    env.ok(&p, &["edit", &design, "--pin", "2027-01-11"]);
    env.ok(&p, &["edit", &urgent, "--pin", "2027-01-11"]);
    let err = env.err(&p, &["plan", "--today", "2027-01-04"]);
    assert_eq!(err["kind"], "plan_infeasible");
    let mut pins: Vec<String> = err["pins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    pins.sort();
    let mut expected = vec![design.clone(), urgent.clone()];
    expected.sort();
    assert_eq!(pins, expected);
}

#[cfg(feature = "plan")]
#[test]
fn plan_human() {
    let env = Env::new();
    let p = env.project();
    let a = env.add(&p, &["Write it", "--estimate", "1"]);
    let out = env
        .cmd()
        .args(["-p", &p, "plan", "--today", "2027-01-04"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("Plan from 2027-01-04 for 60 days, 1 task at a time"));
    assert!(
        text.contains(&format!("{a}  2027-01-04 am  2027-01-04 pm  1d")),
        "{text}"
    );
}

#[cfg(not(feature = "plan"))]
#[test]
fn plan_is_unavailable_without_the_feature() {
    let env = Env::new();
    let p = env.project();
    assert_eq!(env.err(&p, &["plan"])["kind"], "plan_unavailable");
}
