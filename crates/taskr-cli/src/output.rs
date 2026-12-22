//! What commands print: a [`Report`] holds both renderings, and `main` prints one of them.
//! Also the JSON views of tasks (stable, snake_case field names), colors and tables.

use std::fmt::Write as _;
use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use serde_json::Value;
use taskr_model::{DocUrl, LinkKind, Status, StatusCategory, Task};

use crate::context::ProjectCtx;
use crate::dates;

/// A command's result: the JSON value for `--json` and the text for people.
#[derive(Debug)]
pub struct Report {
    pub json: Value,
    pub human: String,
}

impl Report {
    pub fn new(json: impl Serialize, human: impl Into<String>) -> Self {
        Self {
            json: serde_json::to_value(json).unwrap_or(Value::Null),
            human: human.into(),
        }
    }
}

// --- Colors ------------------------------------------------------------------------------

static COLOR: AtomicBool = AtomicBool::new(false);

/// Colors only on a terminal, and never with `NO_COLOR` set.
pub fn init_color() {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    COLOR.store(
        !no_color && std::io::stdout().is_terminal(),
        Ordering::Relaxed,
    );
}

/// Whether output is colored (what [`init_color`] decided, or [`set_color`]).
pub fn color_enabled() -> bool {
    COLOR.load(Ordering::Relaxed)
}

/// Colors on or off: `taskr serve` renders a relayed command as the client's terminal wants.
pub fn set_color(on: bool) {
    COLOR.store(on, Ordering::Relaxed);
}

#[derive(Debug, Clone, Copy)]
pub enum Style {
    Plain,
    Bold,
    Dim,
    Id,
    Header,
    Category(Option<StatusCategory>),
}

impl Style {
    fn code(self) -> Option<&'static str> {
        Some(match self {
            Style::Plain => return None,
            Style::Bold => "1",
            Style::Dim => "2",
            Style::Id => "33",
            Style::Header => "1;4",
            Style::Category(None) => "31",
            Style::Category(Some(StatusCategory::Todo)) => "34",
            Style::Category(Some(StatusCategory::Active)) => "32",
            Style::Category(Some(StatusCategory::Done)) => "36",
            Style::Category(Some(StatusCategory::Cancelled)) => "2",
        })
    }
}

pub fn paint(text: &str, style: Style) -> String {
    match style.code() {
        Some(code) if COLOR.load(Ordering::Relaxed) && !text.is_empty() => {
            format!("\x1b[{code}m{text}\x1b[0m")
        }
        _ => text.to_owned(),
    }
}

/// Columns aligned on the plain text widths, each cell painted. The last column isn't padded.
pub fn table(headers: &[&str], rows: &[Vec<(String, Style)>]) -> String {
    let columns = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, (text, _)) in row.iter().enumerate().take(columns) {
            widths[i] = widths[i].max(text.chars().count());
        }
    }
    let line = |cells: Vec<(String, Style)>| {
        let mut out = String::new();
        for (i, (text, style)) in cells.into_iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            let pad = widths[i].saturating_sub(text.chars().count());
            out.push_str(&paint(&text, style));
            if i + 1 < columns {
                out.extend(std::iter::repeat_n(' ', pad));
            }
        }
        out.trim_end().to_owned()
    };
    let mut out = line(
        headers
            .iter()
            .map(|h| ((*h).to_owned(), Style::Header))
            .collect(),
    );
    for row in rows {
        out.push('\n');
        out.push_str(&line(row.clone()));
    }
    out
}

// --- Names -------------------------------------------------------------------------------

pub fn category_str(c: StatusCategory) -> &'static str {
    match c {
        StatusCategory::Todo => "todo",
        StatusCategory::Active => "active",
        StatusCategory::Done => "done",
        StatusCategory::Cancelled => "cancelled",
    }
}

pub fn link_kind_str(k: LinkKind) -> &'static str {
    match k {
        LinkKind::Commit => "commit",
        LinkKind::Pr => "pr",
        LinkKind::Url => "url",
        LinkKind::File => "file",
    }
}

// --- Views -------------------------------------------------------------------------------

/// A status of the workflow.
#[derive(Debug, Serialize)]
pub struct StatusView {
    pub id: String,
    pub name: String,
    pub category: &'static str,
}

impl From<&Status> for StatusView {
    fn from(s: &Status) -> Self {
        Self {
            id: s.id.clone(),
            name: s.name.clone(),
            category: category_str(s.category),
        }
    }
}

pub fn workflow_table(workflow: &[Status]) -> String {
    let rows: Vec<_> = workflow
        .iter()
        .map(|s| {
            vec![
                (s.id.clone(), Style::Bold),
                (s.name.clone(), Style::Plain),
                (
                    category_str(s.category).to_owned(),
                    Style::Category(Some(s.category)),
                ),
            ]
        })
        .collect();
    table(&["ID", "NAME", "CATEGORY"], &rows)
}

/// One line of `taskr list`.
#[derive(Debug, Serialize)]
pub struct TaskRow {
    /// Short id, e.g. `TSK-4fq2`.
    pub id: String,
    pub url: String,
    pub title: String,
    pub status: String,
    /// The status's category; null if the workflow no longer has the status.
    pub category: Option<&'static str>,
    pub priority: Option<i64>,
    pub tags: Vec<String>,
    pub assignee: Option<String>,
    /// RFC 3339, UTC.
    pub due: Option<String>,
    pub created_at: String,
    /// Short ids of the tasks this one depends on.
    pub depends_on: Vec<String>,
    #[serde(skip)]
    pub status_category: Option<StatusCategory>,
    #[serde(skip)]
    pub deadline: Option<taskr_model::Timestamp>,
}

impl TaskRow {
    pub fn new(project: &ProjectCtx, url: DocUrl, task: &Task) -> Self {
        Self {
            id: project.short_id(url),
            url: url.to_string(),
            title: task.title.clone(),
            status: task.status.clone(),
            category: project.category(&task.status).map(category_str),
            priority: task.priority,
            tags: task.tags.keys().cloned().collect(),
            assignee: task.assignee.clone(),
            due: task.deadline.map(dates::rfc3339),
            created_at: dates::rfc3339(task.created_at),
            depends_on: task
                .depends_on
                .keys()
                .map(|d| project.short_id(*d))
                .collect(),
            status_category: project.category(&task.status),
            deadline: task.deadline,
        }
    }
}

pub fn task_table(rows: &[TaskRow]) -> String {
    let rows: Vec<_> = rows
        .iter()
        .map(|r| {
            vec![
                (r.id.clone(), Style::Id),
                (
                    r.priority.map(|p| p.to_string()).unwrap_or_default(),
                    Style::Plain,
                ),
                (r.status.clone(), Style::Category(r.status_category)),
                (
                    r.deadline.map(dates::human).unwrap_or_default(),
                    Style::Plain,
                ),
                (r.title.clone(), Style::Plain),
                (r.tags.join(","), Style::Dim),
            ]
        })
        .collect();
    table(&["ID", "PRI", "STATUS", "DUE", "TITLE", "TAGS"], &rows)
}

#[derive(Debug, Serialize)]
pub struct DepView {
    pub id: String,
    pub url: String,
    /// Null if the task isn't stored locally.
    pub title: Option<String>,
    pub status: Option<String>,
    pub category: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct LinkView {
    pub kind: &'static str,
    pub reference: String,
    pub note: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ClaimView {
    pub by: String,
    pub until: String,
}

#[derive(Debug, Serialize)]
pub struct HistoryView {
    pub at: String,
    pub by: String,
    pub field: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// Everything about a task, for `show` and the commands that change one.
#[derive(Debug, Serialize)]
pub struct TaskDetail {
    pub id: String,
    pub url: String,
    pub project: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub category: Option<&'static str>,
    pub priority: Option<i64>,
    pub tags: Vec<String>,
    pub assignee: Option<String>,
    pub due: Option<String>,
    pub created_at: String,
    pub depends_on: Vec<DepView>,
    pub links: Vec<LinkView>,
    pub meta: std::collections::BTreeMap<String, String>,
    pub claim: Option<ClaimView>,
    pub history: Vec<HistoryView>,
    /// In half working days.
    pub estimate: Option<u32>,
    /// RFC 3339, UTC.
    pub pinned_start: Option<String>,
    /// Links to external trackers (GitHub issues), by external name.
    pub external: Vec<ExternalView>,
}

#[derive(Debug, Serialize)]
pub struct ExternalView {
    pub name: String,
    pub key: Option<String>,
    pub url: Option<String>,
    /// `linked`, `detached` (or `pending_create`, from older versions).
    pub state: &'static str,
    /// Linked on purpose (`publish`/`link`) rather than imported.
    pub explicit: bool,
    /// When it was last pulled, RFC 3339.
    pub synced_at: Option<String>,
    /// Fields edited locally since the last pull.
    pub differs_locally: Vec<&'static str>,
}

impl TaskDetail {
    /// `dep(url)` looks up a dependency's task, if stored locally.
    pub fn new(
        project: &ProjectCtx,
        url: DocUrl,
        task: &Task,
        mut dep: impl FnMut(DocUrl) -> Option<Task>,
    ) -> Self {
        Self {
            id: project.short_id(url),
            url: url.to_string(),
            project: task.project.to_string(),
            title: task.title.clone(),
            description: task.description.as_str().to_owned(),
            status: task.status.clone(),
            category: project.category(&task.status).map(category_str),
            priority: task.priority,
            tags: task.tags.keys().cloned().collect(),
            assignee: task.assignee.clone(),
            due: task.deadline.map(dates::rfc3339),
            created_at: dates::rfc3339(task.created_at),
            depends_on: task
                .depends_on
                .keys()
                .map(|&d| {
                    let t = dep(d);
                    DepView {
                        id: project.short_id(d),
                        url: d.to_string(),
                        category: t
                            .as_ref()
                            .and_then(|t| project.category(&t.status))
                            .map(category_str),
                        status: t.as_ref().map(|t| t.status.clone()),
                        title: t.map(|t| t.title),
                    }
                })
                .collect(),
            links: task
                .links
                .iter()
                .map(|l| LinkView {
                    kind: link_kind_str(l.kind),
                    reference: l.reference.clone(),
                    note: l.note.clone(),
                })
                .collect(),
            meta: task.meta.clone(),
            claim: task.claim.as_ref().map(|c| ClaimView {
                by: c.by.clone(),
                until: dates::rfc3339(c.until),
            }),
            history: task
                .history
                .iter()
                .map(|h| HistoryView {
                    at: dates::rfc3339(h.at),
                    by: h.by.clone(),
                    field: h.field.clone(),
                    from: h.from.clone(),
                    to: h.to.clone(),
                })
                .collect(),
            estimate: task.estimate,
            pinned_start: task.pinned_start.map(dates::rfc3339),
            external: task
                .external
                .iter()
                .map(|(name, link)| ExternalView {
                    name: name.clone(),
                    key: link.key.clone(),
                    url: link.url.clone(),
                    state: crate::commands::external::state_str(link.state),
                    explicit: link.explicit,
                    synced_at: link.synced_at.map(dates::rfc3339),
                    differs_locally: if link.state == taskr_model::ExternalState::Linked {
                        taskr_external::mirror::differs_locally(task, &link.base)
                            .into_iter()
                            .map(|f| f.name())
                            .collect()
                    } else {
                        Vec::new()
                    },
                })
                .collect(),
        }
    }

    /// The task for people: header, fields, dependencies, links, meta, description, history.
    pub fn human(&self, project: &ProjectCtx, task: &Task) -> String {
        let mut out = format!(
            "{}  {}\n",
            paint(&self.id, Style::Id),
            paint(&self.title, Style::Bold)
        );
        let field = |out: &mut String, name: &str, value: String| {
            if !value.is_empty() {
                let _ = writeln!(
                    out,
                    "  {}  {value}",
                    paint(&format!("{name:<9}"), Style::Dim)
                );
            }
        };
        let category = project.category(&task.status);
        let status = match category {
            Some(c) => format!("{} ({})", task.status, category_str(c)),
            None => format!("{} (not in the workflow)", task.status),
        };
        field(
            &mut out,
            "status",
            paint(&status, Style::Category(category)),
        );
        field(
            &mut out,
            "priority",
            task.priority.map(|p| p.to_string()).unwrap_or_default(),
        );
        field(
            &mut out,
            "due",
            task.deadline.map(dates::human).unwrap_or_default(),
        );
        field(
            &mut out,
            "estimate",
            task.estimate
                .map(|e| dates::half_days(i64::from(e)))
                .unwrap_or_default(),
        );
        field(
            &mut out,
            "pinned",
            task.pinned_start.map(dates::human).unwrap_or_default(),
        );
        field(&mut out, "tags", self.tags.join(", "));
        field(
            &mut out,
            "assignee",
            self.assignee.clone().unwrap_or_default(),
        );
        if let Some(claim) = &task.claim {
            field(
                &mut out,
                "claim",
                format!("{} until {}", claim.by, dates::human(claim.until)),
            );
        }
        field(&mut out, "created", dates::human(task.created_at));
        field(&mut out, "url", self.url.clone());
        if !self.depends_on.is_empty() {
            let _ = writeln!(out, "  {}", paint("depends on", Style::Dim));
            for d in &self.depends_on {
                let _ = writeln!(
                    out,
                    "    {}  {}  {}",
                    paint(&d.id, Style::Id),
                    d.status.as_deref().unwrap_or("?"),
                    d.title.as_deref().unwrap_or("(not stored locally)")
                );
            }
        }
        if !self.links.is_empty() {
            let _ = writeln!(out, "  {}", paint("links", Style::Dim));
            for l in &self.links {
                let note = l
                    .note
                    .as_deref()
                    .map(|n| format!("  ({n})"))
                    .unwrap_or_default();
                let _ = writeln!(out, "    {:<6}  {}{note}", l.kind, l.reference);
            }
        }
        if !self.external.is_empty() {
            let _ = writeln!(out, "  {}", paint("external", Style::Dim));
            for (e, link) in self.external.iter().zip(task.external.values()) {
                let synced = link
                    .synced_at
                    .map(|t| format!("  synced {}", dates::human(t)))
                    .unwrap_or_default();
                let differs = if e.differs_locally.is_empty() {
                    String::new()
                } else {
                    format!("  differs locally: {}", e.differs_locally.join(", "))
                };
                let _ = writeln!(
                    out,
                    "    {}  {}  {}{synced}{differs}",
                    e.name,
                    e.key.as_deref().unwrap_or("-"),
                    e.state,
                );
                if let Some(url) = &e.url {
                    let _ = writeln!(out, "      {url}");
                }
            }
        }
        if !self.meta.is_empty() {
            let _ = writeln!(out, "  {}", paint("meta", Style::Dim));
            for (k, v) in &self.meta {
                let _ = writeln!(out, "    {k} = {}", clip(v));
            }
        }
        if !self.description.trim().is_empty() {
            out.push('\n');
            for line in self.description.trim_end().lines() {
                let _ = writeln!(out, "  {line}");
            }
        }
        if !task.history.is_empty() {
            let _ = writeln!(out, "\n{}", paint("history", Style::Dim));
            for h in &task.history {
                let _ = writeln!(
                    out,
                    "  {}  {}  {}: {} -> {}",
                    dates::human(h.at),
                    h.by,
                    h.field,
                    h.from.as_deref().map_or("-".into(), clip),
                    h.to.as_deref().map_or("-".into(), clip),
                );
            }
        }
        out.trim_end().to_owned()
    }
}

/// The longest value shown whole in human output.
const CLIP_CHARS: usize = 100;

/// A value for one line of human output: as is if it is one short line; else its first line cut
/// at [`CLIP_CHARS`], with how much was left out (`--json` has it whole).
pub fn clip(value: &str) -> String {
    let lines = value.lines().count();
    let chars = value.chars().count();
    if lines <= 1 && chars <= CLIP_CHARS {
        return value.to_owned();
    }
    let first = value.lines().next().unwrap_or("");
    let shown: String = first.chars().take(CLIP_CHARS).collect();
    let more = if lines > 1 {
        format!("{lines} lines, {chars} chars")
    } else {
        format!("{chars} chars")
    };
    format!("{}… ({more}; --json shows it all)", shown.trim_end())
}

#[cfg(test)]
mod clip_tests {
    use super::clip;

    #[test]
    fn clips_long_and_multi_line_values() {
        assert_eq!(clip("short"), "short");
        assert_eq!(clip(""), "");
        let long = "x".repeat(150);
        assert_eq!(
            clip(&long),
            format!("{}… (150 chars; --json shows it all)", "x".repeat(100))
        );
        assert_eq!(
            clip("Design notes\nmore\nand more"),
            "Design notes… (3 lines, 26 chars; --json shows it all)"
        );
        // Characters, not bytes.
        assert_eq!(clip(&"é".repeat(100)), "é".repeat(100));
    }
}
