//! `taskr board new | list | show` (the TUI itself is in `crate::tui`).

use std::fmt::Write as _;

use serde_json::{Value, json};
use taskr_model::{Board, Component, DocUrl, Project, Source};

use crate::cli::BoardCommand;
use crate::context::{Ctx, ProjectCtx};
use crate::error::{CliError, Result};
use crate::output::{Report, Style, paint, table};

pub fn run(ctx: &Ctx, command: BoardCommand) -> Result<Report> {
    let pc = ctx.project()?;
    match command {
        BoardCommand::New { name } => new(ctx, &pc, &name),
        BoardCommand::List => Ok(list(&pc)),
        BoardCommand::Show { board } => show(ctx, &pc, &board),
    }
}

fn new(ctx: &Ctx, pc: &ProjectCtx, name: &str) -> Result<Report> {
    let name = name.trim();
    if name.is_empty() {
        return Err(taskr_model::Error::Empty("board name").into());
    }
    if pc
        .project
        .boards
        .values()
        .any(|b| b.name.eq_ignore_ascii_case(name))
    {
        return Err(CliError::user(
            "duplicate_board",
            format!("the project already has a board named `{name}`"),
        ));
    }
    let url = ctx.repo.create_value(&Board::new(pc.url, name))?;
    ctx.repo
        .edit::<Project, _>(pc.url, |p| p.add_board(url, name))?;
    Ok(Report::new(
        json!({"url": url.to_string(), "name": name}),
        format!("Created board {name}: {url}"),
    ))
}

fn list(pc: &ProjectCtx) -> Report {
    let boards: Vec<_> = pc
        .project
        .boards
        .iter()
        .map(|(url, b)| json!({"url": url.to_string(), "name": b.name}))
        .collect();
    let human = if boards.is_empty() {
        "No boards yet: create one with `taskr board new <name>`.".to_owned()
    } else {
        let rows: Vec<_> = pc
            .project
            .boards
            .iter()
            .map(|(url, b)| vec![(b.name.clone(), Style::Bold), (url.to_string(), Style::Dim)])
            .collect();
        table(&["NAME", "URL"], &rows)
    };
    Report::new(json!({ "boards": boards }), human)
}

/// The board named `input` (case-insensitively) or with that URL.
pub(crate) fn find(pc: &ProjectCtx, input: &str) -> Result<DocUrl> {
    let input = input.trim();
    if let Ok(url) = input.parse::<DocUrl>()
        && pc.project.boards.contains_key(&url)
    {
        return Ok(url);
    }
    pc.project
        .boards
        .iter()
        .find(|(_, b)| b.name.eq_ignore_ascii_case(input))
        .map(|(url, _)| *url)
        .ok_or_else(|| {
            let names: Vec<&str> = pc
                .project
                .boards
                .values()
                .map(|b| b.name.as_str())
                .collect();
            CliError::user(
                "not_found",
                format!("no board `{input}`; boards: {}", names.join(", ")),
            )
            .with("boards", names)
        })
}

fn source_json(source: &Source) -> Value {
    match source {
        Source::Filter(f) => json!({"filter": f}),
        Source::Relation(r) => json!({"relation": r}),
    }
}

fn source_str(source: &Source) -> String {
    match source {
        Source::Filter(f) => format!("filter {f}"),
        Source::Relation(r) => format!("relation {r}"),
    }
}

fn show(ctx: &Ctx, pc: &ProjectCtx, input: &str) -> Result<Report> {
    let url = find(pc, input)?;
    let board: Board = ctx.repo.get(url)?.ok_or_else(|| {
        CliError::user(
            "not_found",
            format!("board {url} is not in the local store"),
        )
    })?;
    let components: Vec<Value> = board
        .components
        .iter()
        .map(|c| match c {
            Component::Kanban { lanes, card_fields } => json!({
                "type": "kanban",
                "lanes": lanes.iter().map(|l| json!({
                    "title": l.title, "source": source_json(&l.source), "on_drop": l.on_drop,
                })).collect::<Vec<_>>(),
                "card_fields": card_fields,
            }),
            Component::Table {
                source,
                columns,
                sort,
                limit,
            } => json!({
                "type": "table", "source": source_json(source), "columns": columns,
                "sort": sort, "limit": limit,
            }),
        })
        .collect();

    let mut human = format!("{}\n  url  {url}\n", paint(&board.name, Style::Bold));
    if !board.rules.trim().is_empty() {
        let _ = writeln!(
            human,
            "  rules\n    {}",
            board.rules.trim().replace('\n', "\n    ")
        );
    }
    if board.components.is_empty() {
        human.push_str("  (no components yet)");
    }
    for c in &board.components {
        match c {
            Component::Kanban { lanes, .. } => {
                let _ = writeln!(human, "  kanban");
                for l in lanes {
                    let _ = writeln!(human, "    {}: {}", l.title, source_str(&l.source));
                }
            }
            Component::Table {
                source, columns, ..
            } => {
                let _ = writeln!(
                    human,
                    "  table: {} [{}]",
                    source_str(source),
                    columns.join(", ")
                );
            }
        }
    }
    Ok(Report::new(
        json!({
            "url": url.to_string(),
            "name": board.name,
            "project": board.project.to_string(),
            "rules": board.rules,
            "components": components,
        }),
        human.trim_end().to_owned(),
    ))
}
