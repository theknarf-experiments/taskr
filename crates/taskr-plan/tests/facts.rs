//! Turning documents into a planning problem: no solver involved.

mod common;

use common::*;
use jiff::civil::date;
use taskr_plan::{Half, HalfDay, PlanError, Problem, UnplannedReason, Warning};

#[test]
fn selects_open_estimated_tasks_and_writes_facts() {
    let p = project(2);
    let a = task(10, Some(2));
    let mut b = task(11, Some(3));
    depends(&mut b, 10);
    b.1.priority = Some(5);
    b.1.deadline = Some(ts(date(2027, 1, 6))); // Wednesday: ends by slot 6
    let mut c = task(12, Some(1));
    c.1.pinned_start = Some(ts(date(2027, 1, 11))); // next Monday: slot 10
    let mut done = task(13, Some(4));
    done.1.status = "done".into();
    let mut d = task(14, Some(1));
    depends(&mut d, 13); // done: satisfied

    let mut previous = std::collections::BTreeMap::new();
    previous.insert(
        url(10),
        HalfDay {
            date: date(2027, 1, 5),
            half: Half::Pm,
        },
    );
    let options = taskr_plan::Options {
        previous,
        ..options()
    };
    let problem = Problem::new(&p, &[a, b, c, done, d], &options).unwrap();

    assert_eq!(problem.horizon, 40); // 28 days = 20 workdays
    assert!(problem.unplanned.is_empty());
    assert_eq!(
        problem.facts(),
        "horizon(40).\ncapacity(2).\n\
         task(0). dur(0,2).\nweight(0,1). rank(0,4).\nprev(0,3).\n\
         task(1). dur(1,3).\nweight(1,2). rank(1,3).\ndeadline(1,6).\ndep(1,0).\n\
         task(2). dur(2,1).\nweight(2,1). rank(2,2).\npinned(2,10).\n\
         task(3). dur(3,1).\nweight(3,1). rank(3,1).\n"
    );
}

#[test]
fn tasks_without_estimates_and_their_dependents_are_unplanned() {
    let p = project(1);
    let a = task(10, None);
    let mut b = task(11, Some(2));
    depends(&mut b, 10);
    let mut c = task(12, Some(2));
    depends(&mut c, 11);
    let d = task(13, Some(2));
    let problem = Problem::new(&p, &[a, b, c, d], &options()).unwrap();

    assert_eq!(problem.tasks.len(), 1);
    assert_eq!(problem.tasks[0].url, url(13));
    let reasons: Vec<_> = problem
        .unplanned
        .iter()
        .map(|u| (u.task, u.reason.clone()))
        .collect();
    assert_eq!(
        reasons,
        [
            (url(10), UnplannedReason::NoEstimate),
            (url(11), UnplannedReason::WaitsFor(vec![url(10)])),
            (url(12), UnplannedReason::WaitsFor(vec![url(11)])),
        ]
    );
}

#[test]
fn priorities_become_ranked_weights() {
    let p = project(1);
    let mut tasks: Vec<_> = (0..4).map(|n| task(10 + n, Some(1))).collect();
    tasks[0].1.priority = Some(100);
    tasks[1].1.priority = Some(-3);
    tasks[2].1.priority = None;
    tasks[3].1.priority = Some(100);
    let problem = Problem::new(&p, &tasks, &options()).unwrap();
    let weights: Vec<i64> = problem.tasks.iter().map(|t| t.weight).collect();
    assert_eq!(weights, [3, 2, 1, 3]);
}

#[test]
fn pins_in_the_past_start_today_and_pins_past_the_horizon_stretch_it() {
    let p = project(1);
    let mut a = task(10, Some(2));
    a.1.pinned_start = Some(ts(date(2026, 12, 1)));
    let mut b = task(11, Some(4));
    b.1.pinned_start = Some(ts(date(2027, 3, 1)));
    let problem = Problem::new(&p, &[a, b], &options()).unwrap();
    assert_eq!(problem.tasks[0].pinned, Some(0));
    assert_eq!(
        problem.warnings,
        [Warning::PinInPast {
            task: url(10),
            pinned: date(2026, 12, 1)
        }]
    );
    // 2027-03-01 is 8 weeks on: slot 80, plus 4.
    assert_eq!(problem.tasks[1].pinned, Some(80));
    assert_eq!(problem.horizon, 84);
}

#[test]
fn past_deadlines_are_negative_boundaries() {
    let p = project(1);
    let mut a = task(10, Some(2));
    a.1.deadline = Some(ts(date(2026, 12, 31))); // Thursday before
    let problem = Problem::new(&p, &[a], &options()).unwrap();
    assert_eq!(problem.tasks[0].deadline_slot, Some(-2));
}

#[test]
fn cycles_are_refused() {
    let p = project(1);
    let mut a = task(10, Some(1));
    let mut b = task(11, Some(1));
    depends(&mut a, 11);
    depends(&mut b, 10);
    match Problem::new(&p, &[a, b], &options()) {
        Err(PlanError::Cycle(path)) => assert_eq!(path, [url(10), url(11), url(10)]),
        other => panic!("expected a cycle, got {other:?}"),
    }
}
