//! From documents to a planning problem: which tasks are placed, their weights, deadlines, pins
//! and dependencies in slots, and the ASP facts for them. Pure: no solver needed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use jiff::civil::Date;
use taskr_model::{DocUrl, Project, StatusCategory, Task};

use crate::calendar::{Calendar, HalfDay};
use crate::{Options, PlanError, Unplanned, UnplannedReason, Warning};

/// One task to place. Its index in [`Problem::tasks`] is its id in the ASP program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub url: DocUrl,
    /// Estimate in slots (half-days).
    pub duration: i64,
    /// Priority weight: 1 for no priority, then 2, 3, … by ascending distinct priority.
    pub weight: i64,
    /// Tie-break: the oldest task has the highest rank.
    pub rank: i64,
    pub deadline: Option<Date>,
    /// The slot boundary the task should end by.
    pub deadline_slot: Option<i64>,
    pub pinned: Option<i64>,
    pub previous: Option<i64>,
    /// Indices of the items this one depends on.
    pub deps: Vec<usize>,
}

/// A planning problem: the calendar, the tasks to place and the ones left out.
#[derive(Debug, Clone)]
pub struct Problem {
    pub calendar: Calendar,
    /// Usable slots: `0..horizon`.
    pub horizon: i64,
    pub capacity: u32,
    /// The tasks to place, ordered by URL.
    pub tasks: Vec<Item>,
    /// Open tasks that are not placed, and why.
    pub unplanned: Vec<Unplanned>,
    pub warnings: Vec<Warning>,
}

fn is_open(project: &Project, task: &Task) -> bool {
    // A status that left the workflow counts as open, as in `taskr list`.
    !matches!(
        project.status(&task.status).map(|s| s.category),
        Some(StatusCategory::Done | StatusCategory::Cancelled)
    )
}

impl Problem {
    /// The problem for `tasks` (the project's task documents) as of `options.today`.
    ///
    /// Open tasks with an estimate are placed. Open tasks without one are unplanned, and so is
    /// every task that (transitively) depends on one: its start can't be known. Dependencies
    /// on done, cancelled or unknown tasks are satisfied. Fails on a dependency cycle among the
    /// placed tasks.
    pub fn new(
        project: &Project,
        tasks: &[(DocUrl, Task)],
        options: &Options,
    ) -> Result<Self, PlanError> {
        let planning = project.planning();
        let calendar = Calendar::new(options.today, &planning.workdays, options.time_zone.clone());
        let by_url: BTreeMap<DocUrl, &Task> = tasks.iter().map(|(u, t)| (*u, t)).collect();
        let open: BTreeSet<DocUrl> = by_url
            .iter()
            .filter(|(_, t)| is_open(project, t))
            .map(|(u, _)| *u)
            .collect();
        let open_deps = |url: &DocUrl| -> Vec<DocUrl> {
            by_url[url]
                .depends_on
                .keys()
                .filter(|d| open.contains(d))
                .copied()
                .collect()
        };

        // Which open tasks can be placed: an estimate, and everything they wait for placed too.
        let mut unplanned: BTreeMap<DocUrl, UnplannedReason> = BTreeMap::new();
        let mut placed: BTreeSet<DocUrl> = BTreeSet::new();
        for url in &open {
            if by_url[url].estimate.is_some() {
                placed.insert(*url);
            } else {
                unplanned.insert(*url, UnplannedReason::NoEstimate);
            }
        }
        loop {
            let blocked: Vec<(DocUrl, Vec<DocUrl>)> = placed
                .iter()
                .filter_map(|url| {
                    let waiting: Vec<DocUrl> = open_deps(url)
                        .into_iter()
                        .filter(|d| !placed.contains(d))
                        .collect();
                    (!waiting.is_empty()).then_some((*url, waiting))
                })
                .collect();
            if blocked.is_empty() {
                break;
            }
            for (url, waiting) in blocked {
                placed.remove(&url);
                unplanned.insert(url, UnplannedReason::WaitsFor(waiting));
            }
        }

        let urls: Vec<DocUrl> = placed.iter().copied().collect();
        let index: BTreeMap<DocUrl, usize> =
            urls.iter().enumerate().map(|(i, u)| (*u, i)).collect();
        let deps: Vec<Vec<usize>> = urls
            .iter()
            .map(|u| open_deps(u).iter().map(|d| index[d]).collect())
            .collect();
        if let Some(cycle) = find_cycle(&deps) {
            return Err(PlanError::Cycle(cycle.iter().map(|&i| urls[i]).collect()));
        }

        // Weights: rank of the task's priority among the distinct priorities, unset lowest.
        let priorities: BTreeSet<i64> = urls.iter().filter_map(|u| by_url[u].priority).collect();
        let weight_of = |p: Option<i64>| -> i64 {
            p.and_then(|p| priorities.iter().position(|&q| q == p))
                .map_or(1, |i| i64::try_from(i).unwrap_or(i64::MAX - 2) + 2)
        };
        // Ranks: oldest first gets the highest rank.
        let mut by_age: Vec<usize> = (0..urls.len()).collect();
        by_age.sort_by_key(|&i| (by_url[&urls[i]].created_at, urls[i]));
        let mut rank = vec![0; urls.len()];
        for (position, &i) in by_age.iter().enumerate() {
            rank[i] = i64::try_from(urls.len() - position).unwrap_or(i64::MAX);
        }

        let mut warnings = Vec::new();
        let mut horizon =
            calendar.slots_in_days(options.horizon_days.unwrap_or(planning.horizon_days));
        let mut items = Vec::with_capacity(urls.len());
        for (i, url) in urls.iter().enumerate() {
            let task = by_url[url];
            let duration = i64::from(task.estimate.unwrap_or(1).max(1));
            let pinned = task.pinned_start.map(|ts| {
                let at = calendar.local_half_day(ts);
                let slot = calendar.slot_of(at);
                if slot < 0 {
                    warnings.push(Warning::PinInPast {
                        task: *url,
                        pinned: at.date,
                    });
                    0
                } else {
                    slot
                }
            });
            if let Some(slot) = pinned {
                // A pin past the horizon stretches it, so the pin can be honored.
                horizon = horizon.max(slot + duration);
            }
            let deadline = task.deadline.map(|ts| calendar.local_date(ts));
            items.push(Item {
                url: *url,
                duration,
                weight: weight_of(task.priority),
                rank: rank[i],
                deadline,
                deadline_slot: deadline.map(|d| calendar.end_of(d)),
                pinned,
                previous: options
                    .previous
                    .get(url)
                    .map(|at: &HalfDay| calendar.slot_of(*at)),
                deps: deps[i].clone(),
            });
        }

        let unplanned = unplanned
            .into_iter()
            .map(|(url, reason)| Unplanned {
                task: url,
                reason,
                deadline: by_url[&url].deadline.map(|ts| calendar.local_date(ts)),
            })
            .collect();
        Ok(Self {
            calendar,
            horizon,
            capacity: planning.capacity,
            tasks: items,
            unplanned,
            warnings,
        })
    }

    /// The problem as ASP facts for `schedule.lp`, one per line, in a fixed order.
    pub fn facts(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "horizon({}).", self.horizon);
        let _ = writeln!(out, "capacity({}).", self.capacity);
        for (t, item) in self.tasks.iter().enumerate() {
            let _ = writeln!(out, "task({t}). dur({t},{}).", item.duration);
            let _ = writeln!(out, "weight({t},{}). rank({t},{}).", item.weight, item.rank);
            if let Some(l) = item.deadline_slot {
                let _ = writeln!(out, "deadline({t},{l}).");
            }
            if let Some(p) = item.pinned {
                let _ = writeln!(out, "pinned({t},{p}).");
            }
            if let Some(p) = item.previous {
                let _ = writeln!(out, "prev({t},{p}).");
            }
            for d in &item.deps {
                let _ = writeln!(out, "dep({t},{d}).");
            }
        }
        out
    }
}

/// A dependency cycle among `deps` (item → items it depends on), as a path that starts and ends
/// at the same item.
fn find_cycle(deps: &[Vec<usize>]) -> Option<Vec<usize>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        New,
        Open,
        Done,
    }
    fn visit(i: usize, deps: &[Vec<usize>], mark: &mut [Mark], path: &mut Vec<usize>) -> bool {
        mark[i] = Mark::Open;
        path.push(i);
        for &d in &deps[i] {
            match mark[d] {
                Mark::Open => {
                    let from = path.iter().position(|&p| p == d).unwrap_or(0);
                    path.drain(..from);
                    path.push(d);
                    return true;
                }
                Mark::New => {
                    if visit(d, deps, mark, path) {
                        return true;
                    }
                }
                Mark::Done => {}
            }
        }
        path.pop();
        mark[i] = Mark::Done;
        false
    }
    let mut mark = vec![Mark::New; deps.len()];
    for i in 0..deps.len() {
        let mut path = Vec::new();
        if mark[i] == Mark::New && visit(i, deps, &mut mark, &mut path) {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::find_cycle;

    #[test]
    fn finds_cycles() {
        assert_eq!(find_cycle(&[vec![1], vec![2], vec![]]), None);
        assert_eq!(
            find_cycle(&[vec![1], vec![2], vec![0]]),
            Some(vec![0, 1, 2, 0])
        );
        assert_eq!(find_cycle(&[vec![], vec![1]]), Some(vec![1, 1]));
    }
}
