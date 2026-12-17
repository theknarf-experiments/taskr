//! `taskr plan` and `taskr project planning` (design §15).
//!
//! Plans are computed on demand and never stored; only the inputs are data (estimates, pins,
//! deadlines, the project's planning settings).

use serde_json::{Value, json};
use taskr_model::{Planning, Project, Weekday};

use crate::cli::{PlanArgs, PlanningArgs};
use crate::context::Ctx;
use crate::error::{CliError, Result};
use crate::output::Report;

// --- taskr project planning ---------------------------------------------------------------

fn planning_json(project: &Project) -> Value {
    let p = project.planning();
    json!({
        "capacity": p.capacity,
        "workdays": p.workdays.iter().map(|d| d.as_str()).collect::<Vec<_>>(),
        "horizon_days": p.horizon_days,
        "default": project.planning.is_none(),
    })
}

fn planning_human(project: &Project) -> String {
    let p = project.planning();
    let days: Vec<&str> = p.workdays.iter().map(|d| d.as_str()).collect();
    format!(
        "Planning for {}{}\n  capacity  {} task{} at a time\n  workdays  {}\n  horizon   {} days",
        project.name,
        if project.planning.is_none() {
            " (defaults)"
        } else {
            ""
        },
        p.capacity,
        if p.capacity == 1 { "" } else { "s" },
        days.join(", "),
        p.horizon_days,
    )
}

pub fn planning(ctx: &Ctx, args: PlanningArgs) -> Result<Report> {
    let pc = ctx.project()?;
    let changes =
        args.reset || args.capacity.is_some() || args.horizon.is_some() || args.workdays.is_some();
    if !changes {
        return Ok(Report::new(
            planning_json(&pc.project),
            planning_human(&pc.project),
        ));
    }
    let workdays = args
        .workdays
        .as_ref()
        .map(|days| {
            days.iter()
                .filter(|d| !d.trim().is_empty())
                .map(|d| d.parse::<Weekday>())
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    ctx.repo.edit::<Project, _>(pc.url, |p| {
        if args.reset {
            p.planning = None;
            return Ok(());
        }
        let mut planning: Planning = p.planning();
        if let Some(capacity) = args.capacity {
            planning.capacity = capacity;
        }
        if let Some(horizon) = args.horizon {
            planning.horizon_days = horizon;
        }
        if let Some(workdays) = workdays {
            planning.workdays = workdays;
        }
        p.set_planning(planning).map(|_| ())
    })?;
    let project = ctx.project()?.project;
    Ok(Report::new(
        planning_json(&project),
        planning_human(&project),
    ))
}

// --- taskr plan -----------------------------------------------------------------------------

#[cfg(not(feature = "plan"))]
pub fn plan(_ctx: &Ctx, _args: PlanArgs) -> Result<Report> {
    Err(CliError::user(
        "plan_unavailable",
        "this taskr was built without planning (cargo feature `plan`, which needs CMake and \
         Ninja: run the build through mise)",
    ))
}

#[cfg(feature = "plan")]
pub use solver::plan;

#[cfg(feature = "plan")]
mod solver {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use jiff::civil::Date;
    use jiff::tz::TimeZone;
    use serde_json::{Value, json};
    use taskr_model::{DocUrl, Task};
    use taskr_plan::{Half, HalfDay, Options, Plan, PlanError, UnplannedReason, Warning};

    use super::{CliError, Ctx, PlanArgs, Report, Result};
    use crate::context::ProjectCtx;
    use crate::dates::half_days;
    use crate::output::{Style, paint, table};

    fn parse_date(input: &str, what: &str) -> Result<Date> {
        input.trim().parse().map_err(|_| {
            CliError::user(
                "invalid_date",
                format!("invalid {what} `{}`: use YYYY-MM-DD", input.trim()),
            )
        })
    }

    /// The `start`/`start_half` of each entry in a previous `taskr plan --json`.
    fn read_previous(path: &std::path::Path) -> Result<BTreeMap<DocUrl, HalfDay>> {
        let invalid = |why: String| {
            CliError::user(
                "invalid_previous",
                format!(
                    "can't use {} as a previous plan: {why} (expected `taskr plan --json` output)",
                    path.display()
                ),
            )
        };
        let text = std::fs::read_to_string(path).map_err(|e| invalid(e.to_string()))?;
        let value: Value = serde_json::from_str(&text).map_err(|e| invalid(e.to_string()))?;
        let entries = value["entries"]
            .as_array()
            .ok_or_else(|| invalid("no `entries`".to_owned()))?;
        let mut starts = BTreeMap::new();
        for entry in entries {
            let (Some(url), Some(date), Some(half)) = (
                entry["url"].as_str(),
                entry["start"].as_str(),
                entry["start_half"].as_str(),
            ) else {
                return Err(invalid(
                    "an entry lacks url, start or start_half".to_owned(),
                ));
            };
            let url: DocUrl = url.parse().map_err(|_| invalid(format!("bad url {url}")))?;
            let date: Date = date
                .parse()
                .map_err(|_| invalid(format!("bad date {date}")))?;
            let half = if half == "pm" { Half::Pm } else { Half::Am };
            starts.insert(url, HalfDay { date, half });
        }
        Ok(starts)
    }

    fn plan_error(pc: &ProjectCtx, e: PlanError) -> CliError {
        let ids =
            |urls: &[DocUrl]| -> Vec<String> { urls.iter().map(|u| pc.short_id(*u)).collect() };
        match e {
            PlanError::Cycle(path) => {
                let path = ids(&path);
                CliError::user(
                    "dependency_cycle",
                    format!("can't plan: dependency cycle {}", path.join(" -> ")),
                )
                .with("path", path)
            }
            PlanError::Infeasible { pins } => {
                let pins = ids(&pins);
                let message = if pins.is_empty() {
                    "can't plan: the dependencies and capacity can't be met".to_owned()
                } else {
                    format!(
                        "can't plan: these pinned starts can't all be met with their \
                         dependencies and the capacity: {}; move or unpin one (`taskr edit <id> \
                         --unpin`)",
                        pins.join(", ")
                    )
                };
                CliError::user("plan_infeasible", message).with("pins", pins)
            }
            PlanError::Timeout => CliError::user(
                "plan_timeout",
                "no plan found within the time limit; try a larger --time-limit",
            ),
            PlanError::Solver(message) => CliError::user("solver", format!("solver: {message}")),
        }
    }

    pub fn plan(ctx: &Ctx, args: PlanArgs) -> Result<Report> {
        let pc = ctx.project()?;
        let tz = TimeZone::system();
        let today = match &args.today {
            Some(d) => parse_date(d, "date")?,
            None => jiff::Timestamp::now().to_zoned_datetime(tz.clone()).date(),
        };
        if !(args.time_limit.is_finite() && args.time_limit > 0.0) {
            return Err(CliError::usage(
                "--time-limit must be a positive number of seconds",
            ));
        }
        let mut options = Options::new(today, tz);
        options.horizon_days = args.days;
        options.time_limit = Duration::from_secs_f64(args.time_limit.min(3600.0));
        if let Some(path) = &args.previous {
            options.previous = read_previous(path)?;
        }
        let tasks = ctx.tasks(&pc)?;
        let plan =
            taskr_plan::plan(&pc.project, &tasks, &options).map_err(|e| plan_error(&pc, e))?;
        let horizon_days = args.days.unwrap_or(pc.project.planning().horizon_days);
        let by_url: BTreeMap<DocUrl, &Task> = tasks.iter().map(|(u, t)| (*u, t)).collect();
        let json = to_json(&pc, &plan, &by_url, horizon_days);
        let human = to_human(&pc, &plan, &by_url, horizon_days);
        Ok(Report::new(json, human))
    }

    fn title(by_url: &BTreeMap<DocUrl, &Task>, url: DocUrl) -> String {
        by_url
            .get(&url)
            .map(|t| t.title.clone())
            .unwrap_or_default()
    }

    fn to_json(
        pc: &ProjectCtx,
        plan: &Plan,
        by_url: &BTreeMap<DocUrl, &Task>,
        horizon_days: u32,
    ) -> Value {
        let task = |url: DocUrl| json!({"id": pc.short_id(url), "url": url.to_string(), "title": title(by_url, url)});
        let with = |mut base: Value, extra: Value| {
            if let (Some(base), Value::Object(extra)) = (base.as_object_mut(), extra) {
                base.extend(extra);
            }
            base
        };
        let entries: Vec<Value> = plan
            .entries
            .iter()
            .map(|e| {
                with(
                    task(e.task),
                    json!({
                        "priority": by_url.get(&e.task).and_then(|t| t.priority),
                        "start": e.start.date.to_string(),
                        "start_half": e.start.half.as_str(),
                        "finish": e.finish.date.to_string(),
                        "finish_half": e.finish.half.as_str(),
                        "start_slot": e.start_slot,
                        "end_slot": e.end_slot,
                        "estimate": e.estimate,
                        "pinned": e.pinned,
                        "deadline": e.deadline.map(|d| d.to_string()),
                        "late_by_slots": e.late_by_slots,
                    }),
                )
            })
            .collect();
        let at_risk: Vec<Value> = plan
            .at_risk
            .iter()
            .map(|r| {
                with(
                    task(r.task),
                    json!({"deadline": r.deadline.to_string(), "late_by_slots": r.late_by_slots}),
                )
            })
            .collect();
        let unplanned: Vec<Value> = plan
            .unplanned
            .iter()
            .map(|u| {
                let waits_for: Vec<String> = match &u.reason {
                    UnplannedReason::WaitsFor(deps) => {
                        deps.iter().map(|d| pc.short_id(*d)).collect()
                    }
                    _ => Vec::new(),
                };
                with(
                    task(u.task),
                    json!({
                        "reason": u.reason.kind(),
                        "waits_for": waits_for,
                        "deadline": u.deadline.map(|d| d.to_string()),
                    }),
                )
            })
            .collect();
        let warnings: Vec<Value> = plan
            .warnings
            .iter()
            .map(|w| match w {
                Warning::PinInPast { task: t, pinned } => with(
                    task(*t),
                    json!({"kind": "pin_in_past", "pinned": pinned.to_string()}),
                ),
            })
            .collect();
        json!({
            "today": plan.today.to_string(),
            "horizon_days": horizon_days,
            "horizon_slots": plan.horizon_slots,
            "capacity": plan.capacity,
            "optimal": plan.optimal,
            "stopped_by": plan.stopped_by.map(|l| l.as_str()),
            "cost": {
                "unplanned": plan.cost.unplanned,
                "lateness": plan.cost.lateness,
                "movement": plan.cost.movement,
                "start": plan.cost.start,
                "age": plan.cost.age,
            },
            "entries": entries,
            "at_risk": at_risk,
            "unplanned": unplanned,
            "warnings": warnings,
        })
    }

    fn to_human(
        pc: &ProjectCtx,
        plan: &Plan,
        by_url: &BTreeMap<DocUrl, &Task>,
        horizon_days: u32,
    ) -> String {
        let mut out = format!(
            "Plan from {} for {horizon_days} days, {} task{} at a time",
            plan.today,
            plan.capacity,
            if plan.capacity == 1 { "" } else { "s" }
        );
        if plan.entries.is_empty() {
            out.push_str("\n\nNothing to plan: no open task has an estimate (`taskr edit <id> --estimate 2`).");
        } else {
            let rows: Vec<_> = plan
                .entries
                .iter()
                .map(|e| {
                    let late = if e.late_by_slots > 0 {
                        (half_days(e.late_by_slots), Style::Category(None))
                    } else {
                        (String::new(), Style::Plain)
                    };
                    vec![
                        (pc.short_id(e.task), Style::Id),
                        (
                            format!("{}{}", e.start, if e.pinned { " (pin)" } else { "" }),
                            Style::Plain,
                        ),
                        (e.finish.to_string(), Style::Plain),
                        (half_days(e.estimate), Style::Plain),
                        (
                            e.deadline.map(|d| d.to_string()).unwrap_or_default(),
                            Style::Plain,
                        ),
                        late,
                        (title(by_url, e.task), Style::Plain),
                    ]
                })
                .collect();
            out.push_str("\n\n");
            out.push_str(&table(
                &["ID", "START", "FINISH", "EST", "DUE", "LATE", "TITLE"],
                &rows,
            ));
        }
        if !plan.at_risk.is_empty() {
            out.push_str(&format!("\n\n{}", paint("At risk:", Style::Bold)));
            for r in &plan.at_risk {
                let how = match r.late_by_slots {
                    Some(late) => format!("{} late", half_days(late)),
                    None => "not planned in the horizon".to_owned(),
                };
                out.push_str(&format!(
                    "\n  {}  due {}, {}  {}",
                    paint(&pc.short_id(r.task), Style::Id),
                    r.deadline,
                    paint(&how, Style::Category(None)),
                    title(by_url, r.task)
                ));
            }
        }
        if !plan.unplanned.is_empty() {
            out.push_str(&format!("\n\n{}", paint("Not planned:", Style::Bold)));
            for u in &plan.unplanned {
                let why = match &u.reason {
                    UnplannedReason::NoEstimate => "no estimate".to_owned(),
                    UnplannedReason::WaitsFor(deps) => {
                        let ids: Vec<String> = deps.iter().map(|d| pc.short_id(*d)).collect();
                        format!("waits for {} (not planned)", ids.join(", "))
                    }
                    UnplannedReason::BeyondHorizon => "doesn't fit in the horizon".to_owned(),
                };
                out.push_str(&format!(
                    "\n  {}  {}  {}",
                    paint(&pc.short_id(u.task), Style::Id),
                    paint(&why, Style::Dim),
                    title(by_url, u.task)
                ));
            }
        }
        for w in &plan.warnings {
            match w {
                Warning::PinInPast { task, pinned } => out.push_str(&format!(
                    "\n\nnote: {} is pinned to {pinned}, before today; planned from today",
                    pc.short_id(*task)
                )),
            }
        }
        if let Some(limit) = plan.stopped_by {
            out.push_str(&format!(
                "\n\nnote: the best plan found before the {} limit; it may not be optimal",
                if limit == taskr_plan::Limit::Time {
                    "time"
                } else {
                    "search"
                }
            ));
        }
        out
    }
}
