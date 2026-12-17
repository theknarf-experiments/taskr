//! Running `schedule.lp` in clingo.

use std::time::{Duration, Instant};

use clingo::{Control, Part, ShowType, SolveMode, SolveResult, SolverLiteral, Symbol};

use crate::{PROGRAM, PlanError, Problem};

use crate::Limit;

/// The solver's arguments. Single-threaded with a fixed seed, so the search, and with it the plan
/// found within the conflict limit, is the same on every machine. The domain heuristic tries
/// early starts first (`#heuristic` in schedule.lp); hierarchical branch-and-bound settles the
/// important levels (planned tasks, lateness) before the tie-breaks. On random backlogs of 10 to
/// 50 tasks this found lateness-free plans within a second or so, where clasp's defaults took
/// several seconds or even left tasks out.
const ARGS: &[&str] = &[
    "--parallel-mode=1",
    "--seed=1",
    "--opt-mode=opt",
    "--heuristic=Domain",
    "--opt-strategy=bb,hier",
];

pub(crate) struct Solved {
    pub starts: Vec<Option<i64>>,
    /// Why the search stopped before proving the plan optimal, if it did.
    pub stopped_by: Option<Limit>,
}

fn err(e: impl std::fmt::Display) -> PlanError {
    PlanError::Solver(e.to_string())
}

/// What one solve call produced.
struct Run {
    result: SolveResult,
    /// The last (best) model's `start/2` atoms.
    best: Option<Vec<Symbol>>,
    /// On unsatisfiability: the assumptions responsible.
    core: Vec<SolverLiteral>,
    timed_out: bool,
}

pub(crate) fn solve(
    problem: &Problem,
    conflict_limit: u64,
    time_limit: Duration,
) -> Result<Solved, PlanError> {
    let deadline = Instant::now() + time_limit;
    let mut args: Vec<String> = ARGS.iter().map(|s| (*s).to_owned()).collect();
    args.push(format!("--solve-limit={conflict_limit}"));
    let mut ctl = clingo::control(args).map_err(err)?;
    ctl.add("base", &[], PROGRAM).map_err(err)?;
    ctl.add("base", &[], &problem.facts()).map_err(err)?;
    ctl.ground(&[Part::new("base", vec![]).map_err(err)?])
        .map_err(err)?;

    // use_pin(T) for every pinned task, assumed true.
    let mut pins: Vec<(usize, SolverLiteral)> = Vec::new();
    {
        let atoms = ctl.symbolic_atoms().map_err(err)?;
        for (t, item) in problem.tasks.iter().enumerate() {
            if item.pinned.is_none() {
                continue;
            }
            let symbol = Symbol::create_function("use_pin", &[number(t)?], true).map_err(err)?;
            if let Some(atom) = atoms.lookup(symbol).map_err(err)? {
                pins.push((t, atom.literal().map_err(err)?));
            }
        }
    }

    let assumptions: Vec<SolverLiteral> = pins.iter().map(|(_, l)| *l).collect();
    let (ctl, run) = run(ctl, &assumptions, deadline)?;
    if run.result.contains(SolveResult::UNSATISFIABLE) {
        let conflict = smallest_conflict(ctl, &pins, &run.core)?;
        return Err(PlanError::Infeasible {
            pins: conflict.iter().map(|&t| problem.tasks[t].url).collect(),
        });
    }
    let Some(symbols) = run.best else {
        return Err(if run.timed_out {
            PlanError::Timeout
        } else {
            PlanError::Solver("no model and not unsatisfiable".to_owned())
        });
    };
    let mut starts = vec![None; problem.tasks.len()];
    for symbol in symbols {
        if symbol.name().map_err(err)? != "start" {
            continue;
        }
        let args = symbol.arguments().map_err(err)?;
        let [t, s] = args.as_slice() else {
            continue;
        };
        let t = usize::try_from(t.number().map_err(err)?).map_err(err)?;
        if let Some(slot) = starts.get_mut(t) {
            *slot = Some(i64::from(s.number().map_err(err)?));
        }
    }
    let stopped_by = if run.timed_out {
        Some(Limit::Time)
    } else if run.result.contains(SolveResult::EXHAUSTED) {
        None
    } else {
        Some(Limit::Conflicts)
    };
    Ok(Solved { starts, stopped_by })
}

fn number(n: usize) -> Result<Symbol, PlanError> {
    Ok(Symbol::create_number(i32::try_from(n).map_err(err)?))
}

/// Solve under `assumptions` until the search ends or `deadline` passes, keeping the last
/// model (with optimization on, each model is better than the one before).
fn run(
    ctl: Control,
    assumptions: &[SolverLiteral],
    deadline: Instant,
) -> Result<(Control, Run), PlanError> {
    let mut handle = ctl
        .solve(SolveMode::ASYNC | SolveMode::YIELD, assumptions)
        .map_err(err)?;
    let mut best = None;
    let mut timed_out = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !handle.wait(remaining) {
            handle.cancel().map_err(err)?;
            timed_out = true;
            break;
        }
        let Some(model) = handle.model().map_err(err)? else {
            break;
        };
        best = Some(model.symbols(ShowType::SHOWN).map_err(err)?);
        handle.resume().map_err(err)?;
    }
    let result = handle.get().map_err(err)?;
    let core = if result.contains(SolveResult::UNSATISFIABLE) {
        handle.core().map_err(err)?
    } else {
        Vec::new()
    };
    let ctl = handle.close().map_err(err)?;
    Ok((
        ctl,
        Run {
            result,
            best,
            core,
            timed_out,
        },
    ))
}

/// Shrink the core to a smallest set of pins that still conflict: drop each pin in turn and
/// keep it out if the rest still can't be met. Satisfiability only, no optimization.
fn smallest_conflict(
    mut ctl: Control,
    pins: &[(usize, SolverLiteral)],
    core: &[SolverLiteral],
) -> Result<Vec<usize>, PlanError> {
    let mut conflict: Vec<usize> = pins
        .iter()
        .filter(|(_, l)| core.iter().any(|c| c.get_integer() == l.get_integer()))
        .map(|(t, _)| *t)
        .collect();
    configure(&mut ctl, &["solve", "opt_mode"], "ignore")?;
    let mut i = 0;
    while i < conflict.len() {
        let candidate: Vec<usize> = conflict
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, t)| *t)
            .collect();
        // The pins left out are assumed off, so they can't help or hurt.
        let assumptions: Vec<SolverLiteral> = pins
            .iter()
            .map(|(t, l)| {
                if candidate.contains(t) {
                    *l
                } else {
                    l.negate()
                }
            })
            .collect();
        let (next, run) = run(ctl, &assumptions, Instant::now() + Duration::from_secs(5))?;
        ctl = next;
        if run.result.contains(SolveResult::UNSATISFIABLE) {
            conflict = candidate;
        } else {
            i += 1;
        }
    }
    Ok(conflict)
}

fn configure(ctl: &mut Control, path: &[&str], value: &str) -> Result<(), PlanError> {
    let conf = ctl.configuration_mut().map_err(err)?;
    let mut key = conf.root().map_err(err)?;
    for name in path {
        key = conf.map_at(key, name).map_err(err)?;
    }
    conf.value_set(key, value).map_err(err)
}
