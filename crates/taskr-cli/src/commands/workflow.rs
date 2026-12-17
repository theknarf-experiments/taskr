//! `taskr workflow list | add | rm | rename | move`.

use serde_json::json;
use taskr_model::{Position, Project, Status};

use crate::cli::WorkflowCommand;
use crate::context::{Ctx, ProjectCtx};
use crate::error::{CliError, Result};
use crate::output::{Report, StatusView, workflow_table};

pub fn run(ctx: &Ctx, command: WorkflowCommand) -> Result<Report> {
    let pc = ctx.project()?;
    let edit = |f: &dyn Fn(&mut Project) -> Result<(), taskr_model::Error>| -> Result<()> {
        ctx.repo
            .edit::<Project, _>(pc.url, f)
            .map_err(|e| pc.status_error(e.into()))
    };
    let message = match command {
        WorkflowCommand::List => None,
        WorkflowCommand::Add {
            id,
            name,
            category,
            after,
            first,
        } => {
            let at = match (&after, first) {
                (Some(after), _) => Position::After(after),
                (None, true) => Position::First,
                (None, false) => Position::Last,
            };
            edit(&|p| p.add_status(Status::new(&id, &name, category.into()), at))?;
            Some(format!("Added status {id}"))
        }
        WorkflowCommand::Rm { id } => {
            refuse_if_in_use(ctx, &pc, &id)?;
            edit(&|p| p.remove_status(&id).map(drop))?;
            Some(format!("Removed status {id}"))
        }
        WorkflowCommand::Rename { id, name } => {
            edit(&|p| p.rename_status(&id, &name))?;
            Some(format!("Renamed status {id} to {name}"))
        }
        WorkflowCommand::Move {
            id,
            after,
            first,
            last: _,
        } => {
            let to = match (&after, first) {
                (Some(after), _) => Position::After(after),
                (None, true) => Position::First,
                (None, false) => Position::Last,
            };
            edit(&|p| p.move_status(&id, to))?;
            Some(format!("Moved status {id}"))
        }
    };
    let project = ctx.project()?.project;
    let workflow: Vec<StatusView> = project.workflow.iter().map(StatusView::from).collect();
    let table = workflow_table(&project.workflow);
    let human = match message {
        Some(m) => format!("{m}\n\n{table}"),
        None => table,
    };
    Ok(Report::new(json!({ "workflow": workflow }), human))
}

/// Tasks keep the id of a removed status, so refuse while any task is in it.
fn refuse_if_in_use(ctx: &Ctx, pc: &ProjectCtx, id: &str) -> Result<()> {
    let ids: Vec<String> = ctx
        .tasks(pc)?
        .into_iter()
        .filter(|(_, t)| t.status == id)
        .map(|(url, _)| pc.short_id(url))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    Err(CliError::user(
        "status_in_use",
        format!(
            "cannot remove `{id}`: {} task(s) are in it ({}); move them to another status first",
            ids.len(),
            ids.join(", ")
        ),
    )
    .with("tasks", ids))
}
