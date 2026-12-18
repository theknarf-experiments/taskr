//! One module per command group; each command returns a [`Report`].

pub(crate) mod board;
pub(crate) mod claim;
pub(crate) mod external;
pub mod net;
mod plan;
mod project;
mod task;
mod workflow;

use serde_json::json;

use crate::cli::Command;
use crate::context::Ctx;
use crate::error::Result;
use crate::output::{self, Report, TaskRow};
use crate::select;

pub fn run(ctx: &Ctx, command: Command) -> Result<Report> {
    match command {
        Command::Project(cmd) => project::run(ctx, cmd),
        Command::Add(args) => task::add(ctx, args),
        Command::List { filter, explain } => list(ctx, &filter, explain),
        Command::Show { id } => task::show(ctx, &id),
        Command::Edit(args) => task::edit(ctx, args),
        Command::Status { id, status } => task::status(ctx, &id, &status),
        Command::Start { id } => task::start(ctx, &id),
        Command::Done(args) => task::done(ctx, args),
        Command::Cancel { id } => task::cancel(ctx, &id),
        Command::Dep(cmd) => task::dep(ctx, cmd),
        Command::Link(args) => task::link(ctx, args),
        Command::Claim(args) => claim::claim(ctx, args),
        Command::Next(args) => claim::next(ctx, &args.filter, &args.duration),
        Command::Release { id } => claim::release(ctx, &id),
        Command::Workflow(cmd) => workflow::run(ctx, cmd),
        Command::Board(args) => match args.command {
            Some(cmd) => board::run(ctx, cmd),
            // `main` runs the TUI itself; only a relayed `taskr board` gets here.
            None => Err(crate::error::CliError::usage(
                "the board TUI runs in your terminal, not inside `taskr serve`",
            )),
        },
        Command::Plan(args) => plan::plan(ctx, args),
        Command::Whoami => net::whoami(ctx),
        Command::Peer(cmd) => net::peer(cmd),
        Command::Sync(args) => net::sync(ctx, args),
        Command::Clone(args) => net::clone(ctx, args),
        Command::External(cmd) => external::run(ctx, cmd),
        Command::Serve(_) => Err(crate::serve::already_serving()),
    }
}

fn list(ctx: &Ctx, words: &[String], explain: bool) -> Result<Report> {
    let src = if words.is_empty() {
        select::DEFAULT_LIST_FILTER.to_owned()
    } else {
        select::join(words)
    };
    if explain {
        let datalog = select::explain(&src)?;
        return Ok(Report::new(
            json!({ "filter": src, "datalog": datalog }),
            datalog.trim_end(),
        ));
    }
    let filter = select::parse(&src)?;
    let project = ctx.project()?;
    let rows: Vec<TaskRow> = select::select(ctx, &project, &filter)?
        .iter()
        .map(|(url, task)| TaskRow::new(&project, *url, task))
        .collect();
    let human = match (rows.is_empty(), words.is_empty()) {
        (false, _) => output::task_table(&rows),
        (true, true) => "No open tasks.".to_owned(),
        (true, false) => "No tasks match.".to_owned(),
    };
    Ok(Report::new(json!({ "tasks": rows }), human))
}
