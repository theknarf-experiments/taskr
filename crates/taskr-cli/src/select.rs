//! Choosing tasks with a filter (design §6.2): `taskr list`, `taskr claim --next` and anything
//! else that takes one goes through here.
//!
//! One-shot commands evaluate the filter with taskr-query's direct evaluator (the same
//! semantics as the Datalog engine, cross-tested against it) rather than starting a dep2 engine:
//! a CLI call is over in milliseconds instead of hundreds of them. `me` is the acting name
//! (`--as`, `TASKR_AS`, the config's `name`), `now` the command's clock ([`Ctx::now`]).
//!
//! Display order, also the order `claim --next` tries candidates in ([`order`]): priority,
//! highest first (unset last); then deadline, soonest first (unset last); then oldest first;
//! then by URL, so the order is total.

use std::cmp::Reverse;
use std::collections::BTreeSet;

use serde_json::json;
use taskr_model::{DocUrl, Project, Task};
use taskr_query::Doc;
use taskr_query::eval::Evaluator;

use crate::context::{Ctx, ProjectCtx};
use crate::error::{CliError, EXIT_USAGE, Result};
use crate::output;

pub use taskr_query::{DEFAULT_LIST_FILTER, Filter};

/// The words of a filter on the command line as one filter (joined by spaces).
pub fn join(words: &[String]) -> String {
    let words: Vec<&str> = words
        .iter()
        .map(|w| w.strip_prefix(crate::cli::NEGATED_MARK).unwrap_or(w))
        .collect();
    words.join(" ")
}

/// Parses `src`; a syntax error becomes a `filter_syntax` error (exit 2) carrying an ariadne
/// report (colored when output is), the errors with their byte spans, and the plain report.
pub fn parse(src: &str) -> Result<Filter> {
    taskr_filter::parse(src).map_err(|errors| syntax_error(src, &errors))
}

fn syntax_error(src: &str, errors: &[taskr_filter::ParseError]) -> CliError {
    let plain = taskr_filter::render(src, errors);
    let human = if output::color_enabled() {
        taskr_filter::render_color(src, errors)
    } else {
        plain.clone()
    };
    let list: Vec<_> = errors
        .iter()
        .map(|e| {
            json!({
                "message": e.message,
                "label": e.label,
                "help": e.help,
                "start": e.span.start,
                "end": e.span.end,
            })
        })
        .collect();
    let first = errors
        .first()
        .map_or("invalid filter", |e| e.message.as_str());
    CliError {
        exit: EXIT_USAGE,
        human: Some(format!("invalid filter `{src}`\n{}", human.trim_end())),
        ..CliError::user("filter_syntax", format!("invalid filter: {first}"))
    }
    .with("filter", src)
    .with("errors", list)
    .with("report", plain)
}

/// The Datalog `src` compiles to (`taskr list --explain`).
pub fn explain(src: &str) -> Result<String> {
    // Parse here first, for the CLI's own error (spans, colors).
    parse(src)?;
    taskr_query::explain(src).map_err(|e| CliError::user("filter_syntax", e.to_string()))
}

/// The display order of tasks (see the module docs).
pub fn order(a: &(DocUrl, Task), b: &(DocUrl, Task)) -> std::cmp::Ordering {
    let key = |(url, t): &(DocUrl, Task)| {
        (
            t.priority.is_none(),
            Reverse(t.priority),
            t.deadline.is_none(),
            t.deadline,
            t.created_at,
            *url,
        )
    };
    key(a).cmp(&key(b))
}

/// The project's tasks matching `filter`, in display order ([`order`]).
pub fn select(ctx: &Ctx, project: &ProjectCtx, filter: &Filter) -> Result<Vec<(DocUrl, Task)>> {
    let tasks = ctx.tasks(project)?;
    let own: BTreeSet<DocUrl> = tasks.iter().map(|(url, _)| *url).collect();

    let mut docs: Vec<(DocUrl, Doc)> = vec![(project.url, Doc::Project(project.project.clone()))];
    // Dependencies in other projects decide `blocked` too: bring them (and their projects, for
    // their status categories) when stored locally. One missing counts as not done.
    let mut outside = BTreeSet::new();
    for (_, task) in &tasks {
        outside.extend(task.depends_on.keys().filter(|d| !own.contains(d)).copied());
    }
    let mut projects = BTreeSet::from([project.url]);
    for url in outside {
        if let Ok(Some(dep)) = ctx.repo.get::<Task>(url) {
            if projects.insert(dep.project)
                && let Ok(Some(p)) = ctx.repo.get::<Project>(dep.project)
            {
                docs.push((dep.project, Doc::Project(p)));
            }
            docs.push((url, Doc::Task(dep)));
        }
    }
    docs.extend(tasks.iter().map(|(url, t)| (*url, Doc::Task(t.clone()))));

    let matches = Evaluator::new(&docs, ctx.now, Some(ctx.actor.as_str())).matches(filter);
    let mut out: Vec<_> = tasks
        .into_iter()
        .filter(|(url, _)| matches.contains(url))
        .collect();
    out.sort_by(order);
    Ok(out)
}
