//! Task commands: `add`, `show`, `edit`, `status`/`start`/`done`/`cancel`, `dep`, `link`.

use std::collections::BTreeMap;

use taskr_model::{
    DocUrl, Document, Link, LinkKind, Project, StatusCategory, Task, Timestamp, check_dependency,
};

use crate::cli::{AddArgs, DepCommand, DoneArgs, EditArgs, LinkArgs};
use crate::context::{Ctx, ProjectCtx};
use crate::dates::{parse_due, parse_estimate};
use crate::error::{CliError, Result};
use crate::output::{Report, Style, TaskDetail, paint};

/// The task as a report: its full detail in JSON, and `headline` (or, if empty, the full
/// detail) for people.
pub(super) fn report(
    ctx: &Ctx,
    project: &ProjectCtx,
    url: DocUrl,
    headline: String,
) -> Result<Report> {
    let task = ctx.task(url)?;
    let detail = TaskDetail::new(project, url, &task, |d| {
        ctx.repo.get::<Task>(d).ok().flatten()
    });
    let human = if headline.is_empty() {
        detail.human(project, &task)
    } else {
        headline
    };
    Ok(Report::new(&detail, human))
}

fn headline(project: &ProjectCtx, url: DocUrl, what: &str) -> String {
    format!("{what} {}", paint(&project.short_id(url), Style::Id))
}

pub fn add(ctx: &Ctx, args: AddArgs) -> Result<Report> {
    let pc = ctx.project()?;
    // Check everything before writing anything.
    let status = match &args.status {
        Some(id) => pc
            .project
            .status(id)
            .ok_or_else(|| pc.status_error(taskr_model::Error::UnknownStatus(id.clone()).into()))?,
        None => pc
            .project
            .statuses_in(StatusCategory::Todo)
            .next()
            .or_else(|| pc.project.workflow.first())
            .ok_or(taskr_model::Error::EmptyWorkflow)?,
    };
    let deps = args
        .deps
        .iter()
        .map(|d| ctx.resolve(&pc, d))
        .collect::<Result<Vec<_>>>()?;
    let deadline = args.due.as_deref().map(parse_due).transpose()?;
    let estimate = args.estimate.as_deref().map(parse_estimate).transpose()?;
    let title = args.title.trim();
    if title.is_empty() {
        return Err(taskr_model::Error::Empty("title").into());
    }

    let now = Timestamp::now();
    let url = DocUrl::random();
    let mut task = Task::new(pc.url, title, status.id.clone(), now);
    if let Some(description) = &args.description {
        task.set_description(description);
    }
    for tag in &args.tags {
        task.add_tag(tag)?;
    }
    for dep in deps {
        // A new task has no dependents, so it can't close a cycle.
        task.add_dependency(url, dep)?;
    }
    task.priority = args.priority;
    task.deadline = deadline;
    if let Some(e) = estimate {
        if e > taskr_model::MAX_ESTIMATE {
            return Err(taskr_model::Error::InvalidEstimate(e).into());
        }
        task.estimate = Some(e);
    }

    ctx.repo.create_with(url, task.new_doc()?)?;
    ctx.repo.edit::<Project, _>(pc.url, |p| {
        p.add_task(url, now);
        Ok(())
    })?;

    // Adding a task can lengthen other short ids, so recompute them.
    let pc = ctx.project()?;
    let line = format!("{}  {}", headline(&pc, url, "Added"), task.title);
    report(ctx, &pc, url, line)
}

pub fn show(ctx: &Ctx, id: &str) -> Result<Report> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, id)?;
    report(ctx, &pc, url, String::new())
}

/// `+tag`/`tag` adds, `-tag` removes.
fn parse_tag(tag: &str) -> (bool, &str) {
    match tag.strip_prefix('-') {
        Some(rest) => (false, rest),
        None => (true, tag.strip_prefix('+').unwrap_or(tag)),
    }
}

pub fn edit(ctx: &Ctx, args: EditArgs) -> Result<Report> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, &args.id)?;
    let deadline = match (&args.due, args.no_due) {
        (Some(due), _) => Some(Some(parse_due(due)?)),
        (None, true) => Some(None),
        (None, false) => None,
    };
    let priority = match (args.priority, args.no_priority) {
        (Some(p), _) => Some(Some(p)),
        (None, true) => Some(None),
        (None, false) => None,
    };
    let estimate = match (&args.estimate, args.no_estimate) {
        (Some(e), _) => Some(Some(parse_estimate(e)?)),
        (None, true) => Some(None),
        (None, false) => None,
    };
    let pin = match (&args.pin, args.unpin) {
        (Some(p), _) => Some(Some(parse_due(p)?)),
        (None, true) => Some(None),
        (None, false) => None,
    };
    let assignee = match (&args.assignee, args.unassign) {
        (Some(a), _) => Some(Some(a.as_str())),
        (None, true) => Some(None),
        (None, false) => None,
    };
    let meta = args
        .meta
        .iter()
        .map(|kv| {
            kv.split_once('=').ok_or_else(|| {
                CliError::user(
                    "invalid_input",
                    format!("invalid --meta `{kv}`: use key=value"),
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let (by, now) = (ctx.actor.as_str(), Timestamp::now());
    let changed = ctx.repo.edit::<Task, _>(url, |t| {
        let mut changed = false;
        if let Some(title) = &args.title {
            changed |= t.set_title(title, by, now)?;
        }
        if let Some(description) = &args.description
            && t.description.as_str() != description
        {
            t.set_description(description);
            changed = true;
        }
        for tag in &args.tags {
            changed |= match parse_tag(tag) {
                (true, tag) => t.add_tag(tag)?,
                (false, tag) => t.remove_tag(tag)?,
            };
        }
        if let Some(assignee) = assignee {
            changed |= t.set_assignee(assignee, by, now)?;
        }
        if let Some(priority) = priority {
            changed |= t.set_priority(priority, by, now);
        }
        if let Some(deadline) = deadline {
            changed |= t.set_deadline(deadline, by, now);
        }
        if let Some(estimate) = estimate {
            changed |= t.set_estimate(estimate, by, now)?;
        }
        if let Some(pin) = pin {
            changed |= t.set_pinned_start(pin, by, now);
        }
        for (key, value) in &meta {
            if t.meta.get(key.trim()).map(String::as_str) != Some(*value) {
                t.set_meta(key, *value)?;
                changed = true;
            }
        }
        for key in &args.unset_meta {
            changed |= t.remove_meta(key);
        }
        Ok(changed)
    })?;
    let what = if changed { "Updated" } else { "No changes to" };
    report(ctx, &pc, url, headline(&pc, url, what))
}

/// Moves the task to `status`, adding `links` in the same change.
/// Moves task `url` to `status`; with `assign`, also assigns it to the actor (`taskr start`).
fn move_to(
    ctx: &Ctx,
    pc: &ProjectCtx,
    url: DocUrl,
    status: &str,
    links: Vec<Link>,
    assign: bool,
) -> Result<Report> {
    let (by, now) = (ctx.actor.as_str(), Timestamp::now());
    let (from, assigned) = ctx
        .repo
        .edit::<Task, _>(url, |t| {
            let from = t.status.clone();
            t.set_status(&pc.project, status, by, now)?;
            let assigned = assign && t.set_assignee(Some(by), by, now)?;
            // Finished work holds no claim (design §8): whoever finishes it, the lease ends.
            if matches!(
                pc.category(status),
                Some(StatusCategory::Done | StatusCategory::Cancelled)
            ) {
                t.claim = None;
            }
            for link in links {
                t.add_link(link)?;
            }
            Ok((from, assigned))
        })
        .map_err(|e| pc.status_error(e.into()))?;
    let mut line = format!(
        "{}: {from} -> {}",
        paint(&pc.short_id(url), Style::Id),
        paint(status, Style::Category(pc.category(status)))
    );
    if assigned {
        line.push_str(&format!(", assigned to {by}"));
    }
    report(ctx, pc, url, line)
}

pub fn status(ctx: &Ctx, id: &str, status: &str) -> Result<Report> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, id)?;
    move_to(ctx, &pc, url, status, Vec::new(), false)
}

fn move_to_category(
    ctx: &Ctx,
    id: &str,
    category: StatusCategory,
    links: Vec<Link>,
    assign: bool,
) -> Result<Report> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, id)?;
    let status = pc.first_in(category)?.id.clone();
    move_to(ctx, &pc, url, &status, links, assign)
}

/// Moves the task to the first active status and assigns it to the actor (`--as`, `TASKR_AS`,
/// the config's `name`): whoever starts it is doing it.
pub fn start(ctx: &Ctx, id: &str) -> Result<Report> {
    move_to_category(ctx, id, StatusCategory::Active, Vec::new(), true)
}

pub fn cancel(ctx: &Ctx, id: &str) -> Result<Report> {
    move_to_category(ctx, id, StatusCategory::Cancelled, Vec::new(), false)
}

pub fn done(ctx: &Ctx, args: DoneArgs) -> Result<Report> {
    let links = [(LinkKind::Commit, args.commit), (LinkKind::Pr, args.pr)]
        .into_iter()
        .filter_map(|(kind, reference)| {
            reference.map(|reference| Link {
                kind,
                reference,
                note: None,
            })
        })
        .collect();
    move_to_category(ctx, &args.id, StatusCategory::Done, links, false)
}

pub fn dep(ctx: &Ctx, command: DepCommand) -> Result<Report> {
    let pc = ctx.project()?;
    match command {
        DepCommand::Add { id, dep } => {
            let url = ctx.resolve(&pc, &id)?;
            let dep = ctx.resolve(&pc, &dep)?;
            let graph: BTreeMap<DocUrl, Vec<DocUrl>> = ctx
                .tasks(&pc)?
                .into_iter()
                .map(|(u, t)| (u, t.depends_on.into_keys().collect()))
                .collect();
            check_dependency(url, dep, |u| graph.get(&u).cloned().unwrap_or_default())
                .map_err(|e| cycle_error(&pc, e))?;
            let added = ctx
                .repo
                .edit::<Task, _>(url, |t| t.add_dependency(url, dep))?;
            let line = format!(
                "{} {} depends on {}",
                if added { "Now" } else { "Already:" },
                paint(&pc.short_id(url), Style::Id),
                paint(&pc.short_id(dep), Style::Id),
            );
            report(ctx, &pc, url, line)
        }
        DepCommand::Rm { id, dep } => {
            let url = ctx.resolve(&pc, &id)?;
            // The dependency may have left the project: accept a full URL for it too.
            let dep = ctx
                .resolve(&pc, &dep)
                .or_else(|e| dep.trim().parse::<DocUrl>().map_err(|_| e))?;
            let removed = ctx
                .repo
                .edit::<Task, _>(url, |t| Ok(t.remove_dependency(dep)))?;
            let line = format!(
                "{} {} {} depend on {}",
                if removed { "Removed:" } else { "Unchanged:" },
                paint(&pc.short_id(url), Style::Id),
                if removed { "no longer" } else { "did not" },
                paint(&pc.short_id(dep), Style::Id),
            );
            report(ctx, &pc, url, line)
        }
    }
}

/// A dependency cycle, with the path in short ids.
fn cycle_error(pc: &ProjectCtx, e: taskr_model::Error) -> CliError {
    match e {
        taskr_model::Error::Cycle { path } => {
            let ids: Vec<String> = path.iter().map(|u| pc.short_id(*u)).collect();
            CliError::user(
                "dependency_cycle",
                format!("that would create a dependency cycle: {}", ids.join(" -> ")),
            )
            .with("path", ids)
        }
        other => other.into(),
    }
}

pub fn link(ctx: &Ctx, args: LinkArgs) -> Result<Report> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, &args.id)?;
    let (kind, reference) = match (args.commit, args.pr, args.url, args.file) {
        (Some(r), ..) => (LinkKind::Commit, r),
        (_, Some(r), ..) => (LinkKind::Pr, r),
        (_, _, Some(r), _) => (LinkKind::Url, r),
        (.., Some(r)) => (LinkKind::File, r),
        _ => {
            return Err(CliError::usage(
                "give one of --commit, --pr, --url or --file",
            ));
        }
    };
    let link = Link {
        kind,
        reference: reference.trim().to_owned(),
        note: args.note.filter(|n| !n.trim().is_empty()),
    };
    let added = ctx.repo.edit::<Task, _>(url, |t| t.add_link(link))?;
    let what = if added { "Linked" } else { "Already linked:" };
    let line = format!("{} {reference}", headline(&pc, url, what));
    report(ctx, &pc, url, line)
}
