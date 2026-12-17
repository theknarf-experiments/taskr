//! The solver end to end (needs the `clingo` feature).

#![cfg(feature = "clingo")]

mod common;

use common::*;
use jiff::civil::date;
use taskr_model::{DocUrl, Task};
use taskr_plan::{AtRisk, Half, HalfDay, Options, Plan, PlanError, UnplannedReason, plan};

fn solve(capacity: u32, tasks: &[(DocUrl, Task)]) -> Plan {
    solve_with(capacity, tasks, &options())
}

fn solve_with(capacity: u32, tasks: &[(DocUrl, Task)], options: &Options) -> Plan {
    let plan = plan(&project(capacity), tasks, options).unwrap();
    assert!(plan.optimal, "small problems are solved to optimality");
    plan
}

fn start(plan: &Plan, n: u8) -> i64 {
    plan.entry(url(n)).expect("planned").start_slot
}

fn end(plan: &Plan, n: u8) -> i64 {
    plan.entry(url(n)).expect("planned").end_slot
}

/// No slot has more than `capacity` tasks.
fn assert_capacity(plan: &Plan, capacity: usize) {
    for slot in 0..plan.horizon_slots {
        let busy = plan
            .entries
            .iter()
            .filter(|e| e.start_slot <= slot && slot < e.end_slot)
            .count();
        assert!(busy <= capacity, "slot {slot} has {busy} tasks");
    }
}

#[test]
fn a_chain_respects_dependencies() {
    // 12 depends on 11 depends on 10; capacity to spare, so only the dependencies order them.
    let a = task(10, Some(3));
    let mut b = task(11, Some(2));
    depends(&mut b, 10);
    let mut c = task(12, Some(1));
    depends(&mut c, 11);
    let plan = solve(3, &[c, b, a]);
    assert_eq!(start(&plan, 10), 0);
    assert_eq!(start(&plan, 11), end(&plan, 10));
    assert_eq!(start(&plan, 12), end(&plan, 11));
    let e = plan.entry(url(11)).unwrap();
    assert_eq!(
        (e.start, e.finish),
        (
            HalfDay {
                date: date(2027, 1, 5),
                half: Half::Pm
            },
            HalfDay {
                date: date(2027, 1, 6),
                half: Half::Am
            }
        )
    );
}

#[test]
fn capacity_one_serializes() {
    let tasks: Vec<_> = (10..14).map(|n| task(n, Some(2))).collect();
    let plan = solve(1, &tasks);
    assert_capacity(&plan, 1);
    let mut starts: Vec<i64> = plan.entries.iter().map(|e| e.start_slot).collect();
    starts.sort();
    assert_eq!(starts, [0, 2, 4, 6]);
    // Equal priority: oldest first.
    assert_eq!(start(&plan, 10), 0);
    assert_eq!(start(&plan, 13), 6);
}

#[test]
fn capacity_two_parallelizes() {
    let tasks: Vec<_> = (10..14).map(|n| task(n, Some(2))).collect();
    let plan = solve(2, &tasks);
    assert_capacity(&plan, 2);
    let mut starts: Vec<i64> = plan.entries.iter().map(|e| e.start_slot).collect();
    starts.sort();
    assert_eq!(starts, [0, 0, 2, 2]);
}

#[test]
fn pinned_tasks_stay_put_and_others_flow_around_them() {
    let mut pinned = task(10, Some(2));
    pinned.1.pinned_start = Some(ts(date(2027, 1, 5))); // Tuesday morning: slot 2
    let mut after = task(11, Some(1));
    depends(&mut after, 10);
    let free = task(12, Some(2));
    let plan = solve(1, &[pinned, after, free]);
    assert_eq!(start(&plan, 10), 2);
    assert!(plan.entry(url(10)).unwrap().pinned);
    assert_eq!(start(&plan, 12), 0);
    assert_eq!(start(&plan, 11), 4);
}

#[test]
fn impossible_deadlines_are_at_risk_and_priority_wins() {
    // Two day-long tasks both due end of Monday, one lane: one of them must slip a day.
    let mut low = task(10, Some(2));
    low.1.deadline = Some(ts(date(2027, 1, 4)));
    low.1.priority = Some(1);
    let mut high = task(11, Some(2));
    high.1.deadline = Some(ts(date(2027, 1, 4)));
    high.1.priority = Some(9);
    let plan = solve(1, &[low, high]);
    assert_eq!(start(&plan, 11), 0, "higher priority gets the earlier slot");
    assert_eq!(plan.entry(url(11)).unwrap().late_by_slots, 0);
    assert_eq!(start(&plan, 10), 2);
    assert_eq!(plan.entry(url(10)).unwrap().late_by_slots, 2);
    assert_eq!(
        plan.at_risk,
        [AtRisk {
            task: url(10),
            deadline: date(2027, 1, 4),
            late_by_slots: Some(2),
        }]
    );
    assert_eq!(plan.cost.unplanned, 0, "everything planned");
    assert_eq!(plan.cost.lateness, 2 * 2, "two slots late at weight 2");
}

#[test]
fn deadlines_beat_priority() {
    // The low-priority task has a deadline only met if it goes first.
    let mut urgent = task(10, Some(2));
    urgent.1.deadline = Some(ts(date(2027, 1, 4)));
    urgent.1.priority = Some(1);
    let mut important = task(11, Some(2));
    important.1.priority = Some(9);
    let plan = solve(1, &[urgent, important]);
    assert_eq!(start(&plan, 10), 0);
    assert!(plan.at_risk.is_empty());
}

#[test]
fn re_planning_keeps_tasks_in_place() {
    let tasks: Vec<_> = (10..15).map(|n| task(n, Some(2))).collect();
    let first = solve(1, &tasks);

    // A tiny change: a new, more important task. Without the previous plan it jumps the queue…
    let mut more = tasks.clone();
    let mut new = task(20, Some(1));
    new.1.priority = Some(5);
    more.push(new);
    let fresh = solve(1, &more);
    assert_eq!(start(&fresh, 20), 0);

    // …with it, everything planned before stays where it was and the new task fits in after.
    let options = Options {
        previous: first.starts(),
        ..options()
    };
    let stable = solve_with(1, &more, &options);
    for e in &first.entries {
        assert_eq!(
            stable.entry(e.task).unwrap().start_slot,
            e.start_slot,
            "{}",
            e.task
        );
    }
    assert_eq!(start(&stable, 20), 10);
    assert_eq!(stable.cost.movement, 0, "nothing moved");
}

#[test]
fn same_input_same_plan() {
    let mut tasks: Vec<_> = (10..20)
        .map(|n| task(n, Some(u32::from(n % 3) + 1)))
        .collect();
    tasks[3].1.priority = Some(2);
    tasks[7].1.deadline = Some(ts(date(2027, 1, 6)));
    let a = solve(2, &tasks);
    tasks.reverse();
    let b = solve(2, &tasks);
    assert_eq!(a, b);
}

#[test]
fn a_search_cut_short_by_the_conflict_limit_is_still_deterministic() {
    // Too big to prove optimal in 500 conflicts.
    let mut tasks: Vec<_> = (10..40)
        .map(|n| task(n, Some(u32::from(n % 5) + 1)))
        .collect();
    for (i, t) in tasks.iter_mut().enumerate() {
        t.1.priority = Some(i64::try_from(i % 4).unwrap());
        if i % 3 == 0 {
            t.1.deadline = Some(ts(date(2027, 1, 4 + i8::try_from(i / 2).unwrap())));
        }
    }
    let options = Options {
        conflict_limit: 500,
        time_limit: std::time::Duration::from_secs(60),
        ..options()
    };
    let a = plan(&project(3), &tasks, &options).unwrap();
    assert!(!a.optimal);
    assert_eq!(a.stopped_by, Some(taskr_plan::Limit::Conflicts));
    assert!(a.unplanned.is_empty());
    let b = plan(&project(3), &tasks, &options).unwrap();
    assert_eq!(a, b);
}

#[test]
fn conflicting_pins_are_reported() {
    let mut a = task(10, Some(2));
    a.1.pinned_start = Some(ts(date(2027, 1, 5)));
    let mut b = task(11, Some(2));
    b.1.pinned_start = Some(ts(date(2027, 1, 5)));
    // Pinned elsewhere, not part of the conflict.
    let mut c = task(12, Some(1));
    c.1.pinned_start = Some(ts(date(2027, 1, 8)));
    match plan(&project(1), &[a, b, c], &options()) {
        Err(PlanError::Infeasible { pins }) => assert_eq!(pins, [url(10), url(11)]),
        other => panic!("expected infeasible, got {other:?}"),
    }
}

#[test]
fn a_pin_before_its_dependency_can_finish_is_infeasible() {
    let a = task(10, Some(4));
    let mut b = task(11, Some(1));
    depends(&mut b, 10);
    b.1.pinned_start = Some(ts(date(2027, 1, 4)));
    match plan(&project(1), &[a, b], &options()) {
        Err(PlanError::Infeasible { pins }) => assert_eq!(pins, [url(11)]),
        other => panic!("expected infeasible, got {other:?}"),
    }
}

#[test]
fn what_does_not_fit_is_beyond_the_horizon() {
    // 28 days = 40 slots, one lane: 30 + 20 slots don't both fit, so the more important one
    // goes in, and what waits for the other can't be planned either.
    let big = task(10, Some(30));
    let mut bigger = task(11, Some(20));
    bigger.1.priority = Some(9);
    let mut waits = task(12, Some(2));
    depends(&mut waits, 10);
    waits.1.deadline = Some(ts(date(2027, 1, 15)));
    let none = task(13, None);
    let mut small = task(14, Some(1));
    small.1.priority = Some(3);
    let plan = solve(1, &[big, bigger, waits, none, small]);
    assert!(plan.entry(url(11)).is_some());
    assert!(plan.entry(url(14)).is_some());
    assert_eq!(
        plan.at_risk,
        [AtRisk {
            task: url(12),
            deadline: date(2027, 1, 15),
            late_by_slots: None,
        }]
    );
    let unplanned: Vec<_> = plan
        .unplanned
        .iter()
        .map(|u| (u.task, u.reason.clone()))
        .collect();
    assert_eq!(
        unplanned,
        [
            (url(10), UnplannedReason::BeyondHorizon),
            (url(12), UnplannedReason::BeyondHorizon),
            (url(13), UnplannedReason::NoEstimate),
        ]
    );
}
