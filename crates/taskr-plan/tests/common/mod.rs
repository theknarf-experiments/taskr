//! Building projects and tasks in memory for the planner tests.

#![allow(dead_code)]

use jiff::civil::{Date, date};
use jiff::tz::TimeZone;
use taskr_model::{DocUrl, Planning, Project, Task, Timestamp};
use taskr_plan::Options;

pub const PROJECT: DocUrl = DocUrl::from_bytes([1; 16]);

/// Monday.
pub fn today() -> Date {
    date(2027, 1, 4)
}

pub fn options() -> Options {
    Options::new(today(), TimeZone::UTC)
}

pub fn url(n: u8) -> DocUrl {
    DocUrl::from_bytes([n; 16])
}

/// Midnight UTC of `d`.
pub fn ts(d: Date) -> Timestamp {
    Timestamp(
        d.to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
            .as_millisecond(),
    )
}

pub fn project(capacity: u32) -> Project {
    let mut p = Project::new("Plan", "PLN");
    p.set_planning(Planning {
        capacity,
        horizon_days: 28,
        ..Planning::default()
    })
    .unwrap();
    p
}

/// Task `n` with `estimate` half-days, created at `n` (so lower `n` is older).
pub fn task(n: u8, estimate: Option<u32>) -> (DocUrl, Task) {
    let mut t = Task::new(
        PROJECT,
        format!("task {n}"),
        "todo",
        Timestamp(i64::from(n)),
    );
    t.estimate = estimate;
    (url(n), t)
}

pub fn depends(task: &mut (DocUrl, Task), on: u8) {
    let this = task.0;
    task.1.add_dependency(this, url(on)).unwrap();
}
