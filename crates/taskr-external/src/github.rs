//! GitHub issues: their JSON, how they map to task fields, and the endpoints taskr calls.
//!
//! Field mapping (design §10.2): `title` → title; `body` → description (our hidden marker
//! stripped); `state`/`state_reason` → status (open → the status of a matching status label, else
//! the workflow's first `todo` status; closed as completed → first `done`; closed as not planned
//! or duplicate → first `cancelled`); the other labels → tags (lowercased, spaces as `-`); the
//! first assignee's login → assignee; the milestone's `due_on` → deadline.
//!
//! Endpoints: `GET /repos/{o}/{r}/issues` (or `GET /search/issues` when the external has a
//! `query`), `GET /repos/{o}/{r}/issues/{n}`, and only for explicit commands `POST
//! /repos/{o}/{r}/issues`, `PATCH /repos/{o}/{r}/issues/{n}` and `POST …/{n}/comments`.

use serde::{Deserialize, Serialize};
use serde_json::json;
use taskr_model::{DocUrl, Project, StatusCategory, Timestamp};

use crate::config::GithubConfig;
use crate::http::{Client, Fetched, Pages, encode_query};
use crate::item::{Item, Raw};
use crate::mirror::Values;
use crate::{Error, Result, Service};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub node_id: String,
    pub html_url: String,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    /// `open` or `closed`.
    pub state: String,
    /// `completed`, `not_planned`, `duplicate`, `reopened` or null.
    #[serde(default)]
    pub state_reason: Option<String>,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub assignees: Vec<User>,
    #[serde(default)]
    pub assignee: Option<User>,
    #[serde(default)]
    pub milestone: Option<Milestone>,
    /// Present on pull requests (the issues API lists them too).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<serde_json::Value>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Label {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub login: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Milestone {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub due_on: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: u64,
    pub html_url: String,
}

impl Issue {
    pub fn is_pull_request(&self) -> bool {
        self.pull_request.is_some()
    }

    pub fn is_open(&self) -> bool {
        self.state == "open"
    }

    /// `owner/name#123`.
    pub fn key(&self, cfg: &GithubConfig) -> String {
        format!("{}#{}", cfg.full_name(), self.number)
    }

    pub fn created(&self) -> Timestamp {
        parse_time(&self.created_at).unwrap_or(Timestamp(0))
    }

    pub fn updated(&self) -> Timestamp {
        parse_time(&self.updated_at).unwrap_or(Timestamp(0))
    }

    /// The first assignee's login.
    pub fn assignee_login(&self) -> Option<&str> {
        self.assignees
            .first()
            .or(self.assignee.as_ref())
            .map(|u| u.login.as_str())
    }

    /// The task this issue was published from, if its body carries our marker.
    pub fn marker(&self) -> Option<DocUrl> {
        find_marker(self.body.as_deref().unwrap_or(""))
    }
}

/// An RFC 3339 time as a [`Timestamp`].
pub fn parse_time(s: &str) -> Option<Timestamp> {
    s.parse::<jiff::Timestamp>()
        .ok()
        .map(|t| Timestamp(t.as_millisecond()))
}

/// A label as a tag: trimmed, lowercased, whitespace and commas as `-`. `None` if nothing is left.
pub fn label_to_tag(label: &str) -> Option<String> {
    let tag: String = label
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_whitespace() || c == ',' {
                '-'
            } else {
                c
            }
        })
        .collect();
    (!tag.is_empty()).then_some(tag)
}

/// The workflow's first status in `category`, falling back as the mapping needs: no `cancelled`
/// status → `done`; no `todo` → the first status.
pub fn first_status(project: &Project, category: StatusCategory) -> String {
    let pick = |c| project.statuses_in(c).next().map(|s| s.id.clone());
    pick(category)
        .or_else(|| match category {
            StatusCategory::Cancelled => pick(StatusCategory::Done),
            _ => None,
        })
        .or_else(|| project.workflow.first().map(|s| s.id.clone()))
        .unwrap_or_default()
}

/// Whether a closed issue's `state_reason` means it was dropped rather than done.
fn closed_as_cancelled(reason: Option<&str>) -> bool {
    matches!(reason, Some("not_planned" | "duplicate"))
}

/// The issue's values in local terms.
pub fn map_issue(issue: &Issue, cfg: &GithubConfig, project: &Project) -> Values {
    let status = if issue.is_open() {
        issue
            .labels
            .iter()
            .find_map(|l| cfg.status_for_label(&l.name))
            .filter(|s| project.status(s).is_some())
            .map(str::to_owned)
            .unwrap_or_else(|| first_status(project, StatusCategory::Todo))
    } else if closed_as_cancelled(issue.state_reason.as_deref()) {
        first_status(project, StatusCategory::Cancelled)
    } else {
        first_status(project, StatusCategory::Done)
    };
    let title = issue.title.trim();
    Values {
        title: if title.is_empty() {
            "(untitled)".to_owned()
        } else {
            title.to_owned()
        },
        description: strip_marker(issue.body.as_deref().unwrap_or("")),
        status,
        tags: issue
            .labels
            .iter()
            .filter(|l| !cfg.is_status_label(&l.name))
            .filter_map(|l| label_to_tag(&l.name))
            .collect(),
        assignee: issue.assignee_login().map(str::to_owned),
        deadline: issue
            .milestone
            .as_ref()
            .and_then(|m| m.due_on.as_deref())
            .and_then(parse_time),
    }
}

/// The issue as an [`Item`].
pub fn item(issue: &Issue, cfg: &GithubConfig, project: &Project) -> Item {
    Item {
        key: issue.key(cfg),
        id: issue.node_id.clone(),
        url: issue.html_url.clone(),
        created: issue.created(),
        updated: issue.updated(),
        updated_at: issue.updated_at.clone(),
        open: issue.is_open(),
        excluded: issue.is_pull_request() && !cfg.include_prs,
        marker: issue.marker(),
        values: map_issue(issue, cfg, project),
        raw: Raw::Github(Box::new(issue.clone())),
    }
}

// --- The hidden marker ---------------------------------------------------------------------------

const MARKER_PREFIX: &str = "<!-- taskr:";
const MARKER_SUFFIX: &str = " -->";

/// The marker `publish` puts in an issue's body: `<!-- taskr:automerge:… -->`.
pub fn marker(task: DocUrl) -> String {
    format!("{MARKER_PREFIX}{task}{MARKER_SUFFIX}")
}

fn marker_line(line: &str) -> Option<DocUrl> {
    line.trim()
        .strip_prefix(MARKER_PREFIX)?
        .strip_suffix(MARKER_SUFFIX)?
        .trim()
        .parse()
        .ok()
}

/// The task URL in a body's marker, if any.
pub fn find_marker(body: &str) -> Option<DocUrl> {
    body.lines().find_map(marker_line)
}

/// The body as a description: line endings normalized, the marker line removed, trailing
/// whitespace trimmed.
pub fn strip_marker(body: &str) -> String {
    let body = body.replace("\r\n", "\n");
    let kept: Vec<&str> = body
        .lines()
        .filter(|line| marker_line(line).is_none())
        .collect();
    kept.join("\n").trim_end().to_owned()
}

/// The issue body for a description, with `task`'s marker at the end.
pub fn body_with_marker(description: &str, task: DocUrl) -> String {
    let description = description.trim_end();
    if description.is_empty() {
        marker(task)
    } else {
        format!("{description}\n\n{}", marker(task))
    }
}

// --- Endpoints ---------------------------------------------------------------------------------

/// How to list the issues in scope.
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    /// Only issues updated at or after this time (RFC 3339).
    pub since: Option<String>,
    /// Closed issues too, even when the external doesn't import them (an incremental pull
    /// still wants to see linked issues being closed).
    pub all_states: bool,
}

/// The listing URL for the external's scope.
pub fn list_path(cfg: &GithubConfig, opts: &ListOptions) -> String {
    let states_all = opts.all_states || cfg.include_closed;
    match &cfg.query {
        None => {
            let mut path = format!(
                "/repos/{}/{}/issues?state={}&sort=updated&direction=asc&per_page=100",
                cfg.owner,
                cfg.repo,
                if states_all { "all" } else { "open" }
            );
            if let Some(since) = &opts.since {
                path.push_str(&format!("&since={}", encode_query(since)));
            }
            path
        }
        Some(query) => {
            let mut q = format!("repo:{}", cfg.full_name());
            if !cfg.include_prs {
                q.push_str(" is:issue");
            }
            if !states_all {
                q.push_str(" is:open");
            }
            q.push(' ');
            q.push_str(query.trim());
            if let Some(since) = &opts.since {
                q.push_str(&format!(" updated:>={since}"));
            }
            format!(
                "/search/issues?q={}&sort=updated&order=asc&per_page=100",
                encode_query(&q)
            )
        }
    }
}

/// Every issue (and pull request) in scope, every page; 304 when `etag` still matches the first.
pub fn list_issues(
    client: &Client,
    path: &str,
    etag: Option<&str>,
) -> Result<Fetched<Pages<Issue>>> {
    let search = path.starts_with("/search/");
    client.get_pages(path, etag, |page| {
        if search {
            page.get("items").cloned()
        } else {
            Some(page)
        }
    })
}

pub fn issue_path(cfg: &GithubConfig, number: u64) -> String {
    format!("/repos/{}/{}/issues/{number}", cfg.owner, cfg.repo)
}

pub fn get_issue(
    client: &Client,
    cfg: &GithubConfig,
    number: u64,
    etag: Option<&str>,
) -> Result<Fetched<Issue>> {
    client.get(&issue_path(cfg, number), etag)
}

/// The issue, unconditionally.
pub fn fetch_issue(client: &Client, cfg: &GithubConfig, number: u64) -> Result<Issue> {
    match get_issue(client, cfg, number, None)? {
        Fetched::Fresh { value, .. } => Ok(value),
        Fetched::NotModified => Err(Error::Decode {
            service: Service::Github,
            what: issue_path(cfg, number),
            message: "304 without a conditional request".into(),
        }),
    }
}

/// **Writes to GitHub.** Creates an issue.
pub fn create_issue(
    client: &Client,
    cfg: &GithubConfig,
    body: &serde_json::Value,
) -> Result<Issue> {
    client.write(
        "POST",
        &format!("/repos/{}/{}/issues", cfg.owner, cfg.repo),
        body,
    )
}

/// **Writes to GitHub.** Changes an issue.
pub fn update_issue(
    client: &Client,
    cfg: &GithubConfig,
    number: u64,
    body: &serde_json::Value,
) -> Result<Issue> {
    client.write("PATCH", &issue_path(cfg, number), body)
}

/// **Writes to GitHub.** Comments on an issue.
pub fn add_comment(
    client: &Client,
    cfg: &GithubConfig,
    number: u64,
    text: &str,
) -> Result<Comment> {
    client.write(
        "POST",
        &format!("{}/comments", issue_path(cfg, number)),
        &json!({ "body": text }),
    )
}

/// How many of the most recently created issues `find_published` scans.
const RECENT: usize = 50;

/// The issue already published from `task`, found by its marker: among the most recently created
/// issues first (the search index lags a minute or so behind, exactly when a crashed publish is
/// retried), then through search. Reads only.
pub fn find_published(client: &Client, cfg: &GithubConfig, task: DocUrl) -> Result<Option<Issue>> {
    let recent = format!(
        "/repos/{}/{}/issues?state=all&sort=created&direction=desc&per_page={RECENT}",
        cfg.owner, cfg.repo
    );
    if let Fetched::Fresh { value, .. } = client.get::<Vec<Issue>>(&recent, None)?
        && let Some(issue) = value.into_iter().find(|i| i.marker() == Some(task))
    {
        return Ok(Some(issue));
    }
    let q = format!("repo:{} \"taskr:{task}\" in:body", cfg.full_name());
    let path = format!("/search/issues?q={}&per_page=100", encode_query(&q));
    match list_issues(client, &path, None)? {
        Fetched::Fresh { value, .. } => {
            Ok(value.items.into_iter().find(|i| i.marker() == Some(task)))
        }
        Fetched::NotModified => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(state: &str, reason: Option<&str>, labels: &[&str]) -> Issue {
        Issue {
            number: 1,
            node_id: "I_1".into(),
            html_url: "https://github.com/o/r/issues/1".into(),
            title: " Fix it ".into(),
            body: Some("Line one\r\nline two\r\n\r\n<!-- taskr:automerge:2j9knpCseyhnK8izDmLpGP5WMdZQ -->\r\n".into()),
            state: state.into(),
            state_reason: reason.map(Into::into),
            labels: labels.iter().map(|l| Label { name: l.to_string() }).collect(),
            assignees: vec![User { login: "octo".into() }],
            assignee: None,
            milestone: Some(Milestone {
                title: None,
                due_on: Some("2027-01-15T08:00:00Z".into()),
            }),
            pull_request: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-02T00:00:00Z".into(),
        }
    }

    fn project() -> Project {
        let mut p = Project::new("P", "P");
        p.add_status(
            taskr_model::Status::new("review", "Review", StatusCategory::Active),
            taskr_model::Position::Last,
        )
        .unwrap();
        // A custom cancelled status in place of the default one.
        p.remove_status("cancelled").unwrap();
        p.add_status(
            taskr_model::Status::new("wontfix", "Won't fix", StatusCategory::Cancelled),
            taskr_model::Position::Last,
        )
        .unwrap();
        p
    }

    #[test]
    fn maps_fields() {
        let mut cfg = GithubConfig::new("o/r").unwrap();
        cfg.add_status_label("In Review=review").unwrap();
        let p = project();
        let v = map_issue(
            &issue("open", None, &["Bug", "good first issue", "in review"]),
            &cfg,
            &p,
        );
        assert_eq!(v.title, "Fix it");
        assert_eq!(v.description, "Line one\nline two");
        assert_eq!(v.status, "review");
        assert_eq!(
            v.tags.iter().cloned().collect::<Vec<_>>(),
            ["bug", "good-first-issue"]
        );
        assert_eq!(v.assignee.as_deref(), Some("octo"));
        assert_eq!(v.deadline, parse_time("2027-01-15T08:00:00Z"));

        assert_eq!(
            map_issue(&issue("open", None, &[]), &cfg, &p).status,
            "todo"
        );
        assert_eq!(
            map_issue(&issue("closed", Some("completed"), &[]), &cfg, &p).status,
            "done"
        );
        assert_eq!(
            map_issue(&issue("closed", Some("not_planned"), &[]), &cfg, &p).status,
            "wontfix"
        );
        // No cancelled status in the workflow: done.
        assert_eq!(
            map_issue(&issue("closed", Some("not_planned"), &[]), &cfg, &{
                let mut q = Project::new("Q", "Q");
                q.remove_status("cancelled").unwrap();
                q
            })
            .status,
            "done"
        );
    }

    #[test]
    fn markers_round_trip() {
        let url = DocUrl::random();
        let body = body_with_marker("Hello\n", url);
        assert_eq!(find_marker(&body), Some(url));
        assert_eq!(strip_marker(&body), "Hello");
        assert_eq!(strip_marker(&body_with_marker("", url)), "");
    }
}
