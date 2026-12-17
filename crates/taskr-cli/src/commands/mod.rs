//! One module per command group; each command returns a [`Report`].

pub(crate) mod board;
pub mod net;
mod plan;
mod project;
mod task;
mod workflow;

use crate::cli::Command;
use crate::context::Ctx;
use crate::error::Result;
use crate::output::{self, Report};
use crate::select;

pub fn run(ctx: &Ctx, command: Command) -> Result<Report> {
    match command {
        Command::Project(cmd) => project::run(ctx, cmd),
        Command::Add(args) => task::add(ctx, args),
        Command::List { filter } => list(ctx, &filter),
        Command::Show { id } => task::show(ctx, &id),
        Command::Edit(args) => task::edit(ctx, args),
        Command::Status { id, status } => task::status(ctx, &id, &status),
        Command::Start { id } => task::start(ctx, &id),
        Command::Done(args) => task::done(ctx, args),
        Command::Cancel { id } => task::cancel(ctx, &id),
        Command::Dep(cmd) => task::dep(ctx, cmd),
        Command::Link(args) => task::link(ctx, args),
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
        Command::Serve(_) => Err(crate::serve::already_serving()),
    }
}

fn list(ctx: &Ctx, filter: &[String]) -> Result<Report> {
    let project = ctx.project()?;
    let filter = (!filter.is_empty()).then(|| filter.join(" "));
    let rows = select::select(ctx, &project, filter.as_deref())?;
    let human = if rows.is_empty() {
        "No open tasks.".to_owned()
    } else {
        output::task_table(&rows)
    };
    Ok(Report::new(serde_json::json!({ "tasks": rows }), human))
}
