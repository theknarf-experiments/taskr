//! `taskr project new | list | show`.

use std::collections::BTreeMap;

use serde_json::json;
use taskr_model::Project;

use crate::cli::ProjectCommand;
use crate::context::Ctx;
use crate::error::{CliError, Result};
use crate::output::{Report, StatusView, Style, category_str, paint, table};

pub fn run(ctx: &Ctx, command: ProjectCommand) -> Result<Report> {
    match command {
        ProjectCommand::New { name, key } => new(ctx, &name, key.as_deref()),
        ProjectCommand::List => list(ctx),
        ProjectCommand::Show => show(ctx),
        ProjectCommand::Planning(args) => super::plan::planning(ctx, args),
    }
}

/// Up to the first three letters or digits of the name, uppercased; `TSK` if it has none.
fn default_key(name: &str) -> String {
    let key: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(3)
        .collect::<String>()
        .to_ascii_uppercase();
    if key.is_empty() {
        "TSK".to_owned()
    } else {
        key
    }
}

/// Keys prefix short ids (`TSK-4fq2`): 1 to 10 ASCII letters and digits.
fn validate_key(key: &str) -> Result<String> {
    let key = key.trim();
    if key.is_empty() || key.len() > 10 || !key.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(CliError::user(
            "invalid_key",
            format!("invalid project key `{key}`: use 1 to 10 ASCII letters and digits"),
        ));
    }
    Ok(key.to_ascii_uppercase())
}

fn new(ctx: &Ctx, name: &str, key: Option<&str>) -> Result<Report> {
    let name = name.trim();
    if name.is_empty() {
        return Err(taskr_model::Error::Empty("project name").into());
    }
    let key = validate_key(&key.map_or_else(|| default_key(name), str::to_owned))?;
    let project = Project::new(name, key.clone());
    let url = ctx.repo.create_value(&project)?;
    let human = format!(
        "Created project {name} ({key}): {url}\n\nSelect it for a repository in its mise.toml:\n\n  \
         [env]\n  TASKR_PROJECT = \"{url}\"\n\nor pass --project {url}"
    );
    let workflow: Vec<StatusView> = project.workflow.iter().map(StatusView::from).collect();
    Ok(Report::new(
        json!({"url": url.to_string(), "name": name, "key": key, "workflow": workflow}),
        human,
    ))
}

fn list(ctx: &Ctx) -> Result<Report> {
    let projects = ctx.local_projects()?;
    let json: Vec<_> = projects
        .iter()
        .map(|(url, p)| {
            json!({"url": url.to_string(), "name": p.name, "key": p.key, "tasks": p.tasks.len()})
        })
        .collect();
    let human = if projects.is_empty() {
        "No projects yet: create one with `taskr project new <name>`.".to_owned()
    } else {
        let rows: Vec<_> = projects
            .iter()
            .map(|(url, p)| {
                vec![
                    (p.key.clone(), Style::Id),
                    (p.name.clone(), Style::Bold),
                    (p.tasks.len().to_string(), Style::Plain),
                    (url.to_string(), Style::Dim),
                ]
            })
            .collect();
        table(&["KEY", "NAME", "TASKS", "URL"], &rows)
    };
    Ok(Report::new(json!({ "projects": json }), human))
}

fn show(ctx: &Ctx) -> Result<Report> {
    let pc = ctx.project()?;
    let p = &pc.project;
    let tasks = ctx.tasks(&pc)?;
    let mut by_status: BTreeMap<String, usize> = BTreeMap::new();
    for (_, task) in &tasks {
        *by_status.entry(task.status.clone()).or_default() += 1;
    }
    let workflow: Vec<StatusView> = p.workflow.iter().map(StatusView::from).collect();
    let boards: Vec<_> = p
        .boards
        .iter()
        .map(|(url, b)| json!({"url": url.to_string(), "name": b.name}))
        .collect();
    let json = json!({
        "url": pc.url.to_string(),
        "name": p.name,
        "key": p.key,
        "workflow": workflow,
        "tasks": {"total": p.tasks.len(), "by_status": by_status},
        "boards": boards,
    });

    let counts: Vec<String> = p
        .workflow
        .iter()
        .map(|s| {
            let n = by_status.get(&s.id).copied().unwrap_or(0);
            format!("{} {n}", paint(&s.id, Style::Category(Some(s.category))))
        })
        .collect();
    let flow: Vec<String> = p
        .workflow
        .iter()
        .map(|s| format!("{} ({})", s.id, category_str(s.category)))
        .collect();
    let mut human = format!(
        "{} {}\n  url       {}\n  tasks     {} ({})\n  workflow  {}",
        paint(&p.name, Style::Bold),
        paint(&format!("({})", p.key), Style::Id),
        pc.url,
        p.tasks.len(),
        counts.join(", "),
        flow.join(" -> "),
    );
    if !p.boards.is_empty() {
        let names: Vec<&str> = p.boards.values().map(|b| b.name.as_str()).collect();
        human.push_str(&format!("\n  boards    {}", names.join(", ")));
    }
    Ok(Report::new(json, human))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(default_key("taskr"), "TAS");
        assert_eq!(default_key("a b"), "AB");
        assert_eq!(default_key("—"), "TSK");
        assert_eq!(validate_key("tsk").unwrap(), "TSK");
        assert!(validate_key("T-K").is_err());
    }
}
