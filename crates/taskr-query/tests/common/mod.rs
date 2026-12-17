//! A small fixture backlog shared by the tests.

#![allow(dead_code)]

use std::collections::BTreeSet;

use taskr_model::{Board, Claim, DocUrl, Project, Status, StatusCategory, Task, Timestamp};
use taskr_query::Doc;

/// 2027-01-01T00:00:00Z.
pub const NOW: i64 = 1_798_761_600_000;
pub const HOUR: i64 = 3_600_000;
pub const DAY: i64 = 24 * HOUR;
pub const ME: &str = "bob";

/// A deterministic URL from a small number.
pub fn url(n: u8) -> DocUrl {
    let mut bytes = [0u8; 16];
    bytes[0] = 0xa0;
    bytes[15] = n;
    DocUrl::from_bytes(bytes)
}

pub fn project() -> Project {
    let mut p = Project::new("Fixture", "FIX");
    p.workflow = vec![
        Status::new("todo", "To do", StatusCategory::Todo),
        Status::new("doing", "Doing", StatusCategory::Active),
        Status::new("review", "Review", StatusCategory::Active),
        Status::new("done", "Done", StatusCategory::Done),
        Status::new("wontfix", "Won't fix", StatusCategory::Cancelled),
    ];
    p
}

pub const PROJECT: u8 = 1;
pub const A: u8 = 10; // Set up CI: todo, infra, p5, ada
pub const B: u8 = 11; // Fix login bug: doing, backend+bug, p10, bob, due 2027-01-10
pub const C: u8 = 12; // Write docs: todo, depends on A
pub const D: u8 = 13; // Release: done
pub const E: u8 = 14; // Old idea: wontfix (cancelled)
pub const F: u8 = 15; // Deploy: todo, depends on D and E (both finished)
pub const G: u8 = 16; // Refactor auth: todo, claimed by carol for an hour
pub const H: u8 = 17; // Chain: todo, depends on C
pub const I: u8 = 18; // Orphan: todo, depends on an unknown task
pub const UNKNOWN: u8 = 99;
pub const BOARD: u8 = 2;

pub fn task(title: &str, status: &str, created_days_ago: i64) -> Task {
    Task::new(
        url(PROJECT),
        title,
        status,
        Timestamp(NOW - created_days_ago * DAY),
    )
}

fn tags(t: &mut Task, tags: &[&str]) {
    for tag in tags {
        t.add_tag(tag).unwrap();
    }
}

fn dep(t: &mut Task, this: u8, on: u8) {
    t.add_dependency(url(this), url(on)).unwrap();
}

pub fn backlog() -> Vec<(DocUrl, Doc)> {
    let mut a = task("Set up CI", "todo", 10);
    tags(&mut a, &["infra"]);
    a.priority = Some(5);
    a.assignee = Some("ada".into());

    let mut b = task("Fix login bug", "doing", 5);
    tags(&mut b, &["backend", "bug"]);
    b.priority = Some(10);
    b.assignee = Some(ME.into());
    b.deadline = Some(Timestamp(NOW + 9 * DAY));
    b.set_description("Users can't log in with SSO");

    let mut c = task("Write docs", "todo", 4);
    dep(&mut c, C, A);
    tags(&mut c, &["docs"]);

    let d = task("Release", "done", 30);
    let e = task("Old idea", "wontfix", 60);

    let mut f = task("Deploy", "todo", 3);
    dep(&mut f, F, D);
    dep(&mut f, F, E);
    f.deadline = Some(Timestamp(NOW - DAY)); // overdue

    let mut g = task("Refactor auth", "todo", 2);
    g.claim = Some(Claim {
        by: "carol".into(),
        until: Timestamp(NOW + HOUR),
    });
    tags(&mut g, &["backend"]);

    let mut h = task("Chain", "todo", 1);
    dep(&mut h, H, C);

    let mut i = task("Orphan", "todo", 0);
    dep(&mut i, I, UNKNOWN);

    let mut docs = vec![(url(PROJECT), Doc::Project(project()))];
    for (n, t) in [
        (A, a),
        (B, b),
        (C, c),
        (D, d),
        (E, e),
        (F, f),
        (G, g),
        (H, h),
        (I, i),
    ] {
        docs.push((url(n), Doc::Task(t)));
    }
    docs
}

/// The task URLs (as strings) of the given fixture tasks.
pub fn set(tasks: &[u8]) -> BTreeSet<String> {
    tasks.iter().map(|n| url(*n).to_string()).collect()
}

pub fn now() -> Timestamp {
    Timestamp(NOW)
}

pub fn empty_board() -> Board {
    Board::new(url(PROJECT), "Fixture board")
}

/// A seeded xorshift generator for generated backlogs.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

const WORDS: &[&str] = &[
    "login", "Deploy", "cache", "Auth", "docs", "SSO", "café", "flaky", "test", "ui",
];
const TAGS: &[&str] = &["backend", "frontend", "infra", "bug", "docs", "blocked"];
const PEOPLE: &[&str] = &["ada", "bob", "carol"];
const STATUSES: &[&str] = &["todo", "doing", "review", "done", "wontfix", "gone"];

/// A random backlog of `n` tasks in one (or, with `projects > 1`, several) projects.
pub fn generated(n: usize, projects: u8, seed: u64) -> Vec<(DocUrl, Doc)> {
    let mut rng = Rng::new(seed);
    let mut docs = Vec::new();
    for p in 0..projects {
        let mut project = project();
        project.key = format!("P{p}");
        docs.push((project_url(p), Doc::Project(project)));
    }
    let task_url = |i: usize| {
        let mut bytes = [0u8; 16];
        bytes[0] = 0xb0;
        bytes[8..16].copy_from_slice(&(i as u64).to_be_bytes());
        DocUrl::from_bytes(bytes)
    };
    for i in 0..n {
        let title = format!("{} {} #{i}", rng.pick(WORDS), rng.pick(WORDS));
        let mut t = Task::new(
            project_url((i % projects as usize) as u8),
            title,
            *rng.pick(STATUSES),
            Timestamp(NOW - rng.below(30) as i64 * DAY - rng.below(DAY as u64) as i64),
        );
        if rng.chance(30) {
            t.set_description(&format!("about {}", rng.pick(WORDS)));
        }
        for _ in 0..rng.below(3) {
            t.add_tag(rng.pick(TAGS)).unwrap();
        }
        if rng.chance(60) {
            t.priority = Some(rng.below(12) as i64 - 1);
        }
        if rng.chance(50) {
            t.assignee = Some((*rng.pick(PEOPLE)).to_owned());
        }
        if rng.chance(40) {
            t.deadline = Some(Timestamp(NOW + (rng.below(20) as i64 - 10) * DAY));
        }
        if rng.chance(20) {
            t.claim = Some(Claim {
                by: (*rng.pick(PEOPLE)).to_owned(),
                until: Timestamp(NOW + (rng.below(4) as i64 - 2) * HOUR),
            });
        }
        if i > 0 {
            for _ in 0..rng.below(3) {
                // Mostly earlier tasks (acyclic), sometimes a task that doesn't exist.
                let on = if rng.chance(5) {
                    n + 1000
                } else {
                    rng.below(i as u64) as usize
                };
                let _ = t.add_dependency(task_url(i), task_url(on));
            }
        }
        if rng.chance(10) {
            t.set_meta("k", "v").unwrap();
        }
        docs.push((task_url(i), Doc::Task(t)));
    }
    docs
}

pub fn project_url(p: u8) -> DocUrl {
    let mut bytes = [0u8; 16];
    bytes[0] = 0xc0;
    bytes[15] = p;
    DocUrl::from_bytes(bytes)
}

/// The fixture filters and the tasks each should match. Used by the evaluator and the engine tests.
pub fn cases() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("", vec![A, B, C, D, E, F, G, H, I]),
        ("open:true", vec![A, B, C, F, G, H, I]),
        ("done:true", vec![D, E]),
        ("ready:true", vec![A, B, F]),
        ("blocked:true", vec![C, H, I]),
        ("claimed:true", vec![G]),
        ("-ready:true open:true", vec![C, G, H, I]),
        ("status:todo,doing", vec![A, B, C, F, G, H, I]),
        ("category:active", vec![B]),
        ("category:cancelled,done", vec![D, E]),
        ("tag:backend", vec![B, G]),
        ("tag:backend -tag:bug", vec![G]),
        ("-tag:backend,infra open:true", vec![C, F, H, I]),
        ("assignee:me", vec![B]),
        ("assignee:none open:true", vec![C, F, G, H, I]),
        ("assignee:ada,me", vec![A, B]),
        ("claimed_by:carol", vec![G]),
        ("claimed_by:me", vec![]),
        ("priority:>5", vec![B]),
        ("priority:>=5", vec![A, B]),
        ("priority:none", vec![C, D, E, F, G, H, I]),
        ("-priority:none", vec![A, B]),
        ("due:<now", vec![F]),
        ("due:<2027-01-15", vec![B, F]),
        ("due:2027-01-10", vec![B]),
        ("due:<=today", vec![F]),
        ("due:none open:true", vec![A, C, G, H, I]),
        ("created:>=now-3d", vec![F, G, H, I]),
        ("created:<2026-12-25", vec![A, D, E]),
        ("project:FIX", vec![A, B, C, D, E, F, G, H, I]),
        ("project:NOPE", vec![]),
        ("login", vec![B]),
        ("LOGIN bug", vec![B]),
        ("sso", vec![B]),
        ("-\"o\"", vec![A, D, H]),
        ("\"set up\"", vec![A]),
        ("ready:true,false", vec![A, B, C, D, E, F, G, H, I]),
        ("ready:true category:todo", vec![A, F]),
    ]
}
