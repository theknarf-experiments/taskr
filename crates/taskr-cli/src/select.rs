//! Choosing which tasks `taskr list` shows.
//!
//! Everything goes through [`select`], so the Datalog query engine (`taskr-query`) can replace
//! the body without touching the commands: until then only the default selection exists.

use std::cmp::Reverse;

use taskr_model::StatusCategory;

use crate::context::{Ctx, ProjectCtx};
use crate::error::{CliError, Result};
use crate::output::TaskRow;

/// The project's tasks matching `filter`, in display order. Without a filter: open tasks
/// (status category neither done nor cancelled; a status no longer in the workflow counts as
/// open), by priority (highest first, unset last), then oldest first.
pub fn select(ctx: &Ctx, project: &ProjectCtx, filter: Option<&str>) -> Result<Vec<TaskRow>> {
    if let Some(filter) = filter {
        return Err(CliError::user(
            "filter_unsupported",
            format!(
                "filters arrive with the query engine; `{filter}` can't be used yet (run \
                 `taskr list` without a filter for the open tasks)"
            ),
        ));
    }
    let mut tasks: Vec<_> = ctx
        .tasks(project)?
        .into_iter()
        .filter(|(_, task)| {
            !matches!(
                project.category(&task.status),
                Some(StatusCategory::Done | StatusCategory::Cancelled)
            )
        })
        .collect();
    tasks.sort_by_key(|(url, task)| {
        (
            task.priority.is_none(),
            Reverse(task.priority),
            task.created_at,
            *url,
        )
    });
    Ok(tasks
        .iter()
        .map(|(url, task)| TaskRow::new(project, *url, task))
        .collect())
}
