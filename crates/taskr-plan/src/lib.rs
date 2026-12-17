//! taskr's planner (design §15): when should each open task be worked on, and which deadlines
//! are at risk.
//!
//! Open tasks with an [`estimate`](taskr_model::Task::estimate) are placed on a calendar of
//! half-day slots on the project's working days ([`calendar`]), respecting dependencies, the
//! project's capacity (tasks in parallel) and pinned starts. Deadlines are soft: the solver
//! minimizes priority-weighted lateness, so when not everything fits, the plan says what slips and
//! by how much. A previous plan can be passed in, and tasks then move as little as possible from
//! it. The whole optimization, levels and all, is the ASP program `schedule.lp`, solved with
//! clingo.
//!
//! Plans are computed, never stored. The solver runs single-threaded with fixed settings and a
//! budget counted in conflicts rather than seconds ([`Options::conflict_limit`]), so the same
//! documents and options give the same plan on every machine. Only the wall-clock safety net
//! ([`Options::time_limit`]) can make a run machine-dependent; the plan says when it fired
//! ([`Plan::stopped_by`]).
//!
//! The crate builds without a C++ toolchain: [`Problem`] (task selection, weights, the facts),
//! the [`calendar`] and the plan types are pure Rust. [`plan`] needs the `clingo` feature.

pub mod calendar;
mod problem;
#[cfg(feature = "clingo")]
mod solve;

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use taskr_model::DocUrl;

pub use calendar::{Calendar, Half, HalfDay};
pub use problem::{Item, Problem};

/// The ASP program, `schedule.lp`.
pub const PROGRAM: &str = include_str!("schedule.lp");

/// The default [`Options::time_limit`].
pub const DEFAULT_TIME_LIMIT: Duration = Duration::from_secs(5);

/// The default [`Options::conflict_limit`]: proves small backlogs (about ten tasks) optimal and
/// stops larger ones within a few seconds, typically with every deadline already settled.
pub const DEFAULT_CONFLICT_LIMIT: u64 = 20_000;

/// What to plan for.
#[derive(Debug, Clone)]
pub struct Options {
    /// The first day of the plan.
    pub today: Date,
    /// How timestamps (deadlines, pins) map to local dates.
    pub time_zone: TimeZone,
    /// Overrides the project's [`horizon_days`](taskr_model::Planning::horizon_days).
    pub horizon_days: Option<u32>,
    /// Stop searching after this many solver conflicts and return the best plan found so far.
    /// Deterministic: the same on every machine.
    pub conflict_limit: u64,
    /// Stop searching after this long and return the best plan found so far: a safety net for
    /// slow machines and large backlogs.
    pub time_limit: Duration,
    /// Where tasks started in the previous plan ([`Plan::starts`]); the new plan keeps them close.
    pub previous: BTreeMap<DocUrl, HalfDay>,
}

impl Options {
    pub fn new(today: Date, time_zone: TimeZone) -> Self {
        Self {
            today,
            time_zone,
            horizon_days: None,
            conflict_limit: DEFAULT_CONFLICT_LIMIT,
            time_limit: DEFAULT_TIME_LIMIT,
            previous: BTreeMap::new(),
        }
    }
}

/// Why planning failed.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    /// The tasks' dependencies form a cycle (the path starts and ends with the same task). The
    /// model refuses to create one, but merged edits from two peers can.
    #[error("dependency cycle among the planned tasks")]
    Cycle(Vec<DocUrl>),
    /// The pins can't all hold together with dependencies and capacity. `pins` is a smallest set
    /// of pinned tasks found that conflict; empty if the conflict involves no pin.
    #[error("the pinned starts can't all be met")]
    Infeasible { pins: Vec<DocUrl> },
    /// No plan was found within the time limit.
    #[error("no plan found within the time limit")]
    Timeout,
    /// clingo failed.
    #[error("solver: {0}")]
    Solver(String),
}

/// A computed plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub today: Date,
    /// Usable slots: `0..horizon_slots` (half-days).
    pub horizon_slots: i64,
    pub capacity: u32,
    /// Planned tasks, by start (then by end and task URL).
    pub entries: Vec<Entry>,
    /// Tasks with a deadline that the plan misses: planned late, or not planned at all.
    pub at_risk: Vec<AtRisk>,
    /// Open tasks the plan doesn't place, and why.
    pub unplanned: Vec<Unplanned>,
    pub warnings: Vec<Warning>,
    /// Whether the solver proved this plan optimal.
    pub optimal: bool,
    /// Which limit stopped the search before it proved the plan optimal.
    pub stopped_by: Option<Limit>,
    /// What the plan costs at each optimization level.
    pub cost: Cost,
}

/// A search limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// [`Options::conflict_limit`]: deterministic.
    Conflicts,
    /// [`Options::time_limit`]: depends on the machine.
    Time,
}

impl Limit {
    pub fn as_str(self) -> &'static str {
        match self {
            Limit::Conflicts => "conflicts",
            Limit::Time => "time",
        }
    }
}

/// A plan's cost at each level of `schedule.lp`'s optimization, most important first. Lower is
/// better; a level only matters when all levels above it are equal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cost {
    /// Weights of the tasks that didn't fit in the horizon.
    pub unplanned: i64,
    /// Lateness in slots times weight, summed.
    pub lateness: i64,
    /// Slots moved from the previous plan, summed.
    pub movement: i64,
    /// Start slot times weight, summed.
    pub start: i64,
    /// Start slot times age rank, summed.
    pub age: i64,
}

impl Plan {
    /// Each planned task's start, to pass as [`Options::previous`] for a stable re-plan.
    pub fn starts(&self) -> BTreeMap<DocUrl, HalfDay> {
        self.entries.iter().map(|e| (e.task, e.start)).collect()
    }

    /// The entry for `task`, if it is planned.
    pub fn entry(&self, task: DocUrl) -> Option<&Entry> {
        self.entries.iter().find(|e| e.task == task)
    }
}

/// One planned task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub task: DocUrl,
    /// First slot worked.
    pub start_slot: i64,
    /// Slot boundary after the last slot worked (`start_slot + estimate`).
    pub end_slot: i64,
    /// The half-day it starts.
    pub start: HalfDay,
    /// The last half-day it is worked on.
    pub finish: HalfDay,
    /// In half-days (slots).
    pub estimate: i64,
    pub pinned: bool,
    pub deadline: Option<Date>,
    /// Half-days past the end of the deadline's day; 0 if on time or no deadline.
    pub late_by_slots: i64,
}

/// A task whose deadline the plan misses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtRisk {
    pub task: DocUrl,
    pub deadline: Date,
    /// Half-days late as planned; `None` if the task isn't planned at all.
    pub late_by_slots: Option<i64>,
}

/// An open task that isn't planned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unplanned {
    pub task: DocUrl,
    pub reason: UnplannedReason,
    pub deadline: Option<Date>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnplannedReason {
    /// The task has no estimate.
    NoEstimate,
    /// It depends on these open tasks, which aren't planned.
    WaitsFor(Vec<DocUrl>),
    /// It doesn't fit in the horizon.
    BeyondHorizon,
}

impl UnplannedReason {
    /// A stable machine-readable name.
    pub fn kind(&self) -> &'static str {
        match self {
            UnplannedReason::NoEstimate => "no_estimate",
            UnplannedReason::WaitsFor(_) => "waits_for_unplanned",
            UnplannedReason::BeyondHorizon => "beyond_horizon",
        }
    }
}

/// Something about the input the plan worked around.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Warning {
    /// The task is pinned to a date before today; it is planned from today instead.
    PinInPast { task: DocUrl, pinned: Date },
}

/// Plan `tasks` (the project's task documents; others may be missing).
#[cfg(feature = "clingo")]
pub fn plan(
    project: &taskr_model::Project,
    tasks: &[(DocUrl, taskr_model::Task)],
    options: &Options,
) -> Result<Plan, PlanError> {
    let problem = Problem::new(project, tasks, options)?;
    let solved = solve::solve(&problem, options.conflict_limit, options.time_limit)?;
    Ok(problem.assemble(&solved.starts, solved.stopped_by))
}

impl Problem {
    /// The plan from the solver's start slot per task (`None`: not placed).
    /// `stopped_by` is the limit that ended the search, if it didn't prove optimality.
    pub fn assemble(&self, starts: &[Option<i64>], stopped_by: Option<Limit>) -> Plan {
        let mut cost = Cost::default();
        let mut entries = Vec::new();
        let mut at_risk = Vec::new();
        let mut unplanned = self.unplanned.clone();
        for (item, start) in self.tasks.iter().zip(starts) {
            let Some(start) = *start else {
                cost.unplanned += item.weight;
                unplanned.push(Unplanned {
                    task: item.url,
                    reason: UnplannedReason::BeyondHorizon,
                    deadline: item.deadline,
                });
                if let (Some(deadline), Some(slot)) = (item.deadline, item.deadline_slot)
                    && slot <= self.horizon
                {
                    at_risk.push(AtRisk {
                        task: item.url,
                        deadline,
                        late_by_slots: None,
                    });
                }
                continue;
            };
            let end = start + item.duration;
            let late = item.deadline_slot.map_or(0, |l| (end - l).max(0));
            cost.lateness += late * item.weight;
            cost.movement += item.previous.map_or(0, |p| (start - p).abs());
            cost.start += start * item.weight;
            cost.age += start * item.rank;
            if let (Some(deadline), true) = (item.deadline, late > 0) {
                at_risk.push(AtRisk {
                    task: item.url,
                    deadline,
                    late_by_slots: Some(late),
                });
            }
            entries.push(Entry {
                task: item.url,
                start_slot: start,
                end_slot: end,
                start: self.calendar.half_day(start),
                finish: self.calendar.half_day(end - 1),
                estimate: item.duration,
                pinned: item.pinned.is_some(),
                deadline: item.deadline,
                late_by_slots: late,
            });
        }
        entries.sort_by_key(|e| (e.start_slot, e.end_slot, e.task));
        // Latest first; unplanned (unknown lateness) before all.
        at_risk.sort_by_key(|r| {
            (
                std::cmp::Reverse(r.late_by_slots.unwrap_or(i64::MAX)),
                r.task,
            )
        });
        unplanned.sort_by_key(|u| u.task);
        Plan {
            today: self.calendar.today(),
            horizon_slots: self.horizon,
            capacity: self.capacity,
            entries,
            at_risk,
            unplanned,
            warnings: self.warnings.clone(),
            optimal: stopped_by.is_none(),
            stopped_by,
            cost,
        }
    }
}
