//! Jira issues: their JSON, how they map to task fields, the endpoints taskr calls, and the
//! explicit writes (push, publish, comment).
//!
//! REST API v2 on both Jira Cloud and Jira Server / Data Center (v2 takes and returns
//! descriptions and comments as plain wiki-markup strings, where Cloud's v3 wants Atlassian
//! Document Format). Searches differ: Cloud pages `GET /rest/api/2/search/jql` with
//! `nextPageToken` (its `/search` was removed in 2025), Server pages `GET /rest/api/2/search` with
//! `startAt`.
//!
//! Field mapping: `summary` → title; `description` → description; the status → status (a
//! `--status-map` entry for the Jira status name wins; otherwise by status category: `new` → the
//! workflow's first `todo` status, `indeterminate` → first `active`, `done` → first `done`, or
//! first `cancelled` when the resolution is one of [`crate::config::CANCELLED_RESOLUTIONS`]);
//! labels → tags (lowercased); the assignee → assignee (the Server username, else the display
//! name); `duedate` → deadline (noon UTC of that day; pushed as the deadline's local date).
//!
//! Reads: the search, `GET /rest/api/2/issue/{id}`, `GET /rest/api/2/myself` (the user's time
//! zone, which JQL dates are in), `GET …/transitions` and the assignable-user search (planning a
//! push). Writes, only from explicit commands: `PUT /rest/api/2/issue/{key}`, `POST
//! …/transitions`, `POST /rest/api/2/issue`, `POST …/comment`.
//!
//! **The marker.** Jira's wiki markup has no hidden comments, so `publish` marks the issue with
//! an *issue property* instead (`taskr` = `{"task": "automerge:…"}`), set in the same request
//! that creates the issue. Properties are invisible in Jira's UI and come back from searches that
//! ask for them, which is how a retried publish finds the issue a crashed one created.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use taskr_model::{DocUrl, Project, StatusCategory, Task, Timestamp};

use crate::config::JiraConfig;
use crate::github::{first_status, label_to_tag};
use crate::http::{Client, encode_query};
use crate::item::{Item, Raw};
use crate::mirror::{Field, Values};
use crate::write::PlannedChange;
use crate::{Error, Result, Service};

/// The issue property `publish` sets.
pub const PROPERTY: &str = "taskr";

/// The fields taskr asks for.
pub const FIELDS: &str =
    "summary,description,status,resolution,labels,assignee,duedate,created,updated";

/// Issues per page.
const PAGE: usize = 100;

/// The most pages one search follows.
const MAX_PAGES: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraIssue {
    pub id: String,
    pub key: String,
    #[serde(default)]
    pub fields: Fields,
    /// Issue properties asked for with `properties=taskr`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fields {
    #[serde(default)]
    pub summary: Option<String>,
    /// A string in API v2 (an ADF document if something hands us v3's).
    #[serde(default)]
    pub description: Option<Value>,
    #[serde(default)]
    pub status: Option<JiraStatus>,
    #[serde(default)]
    pub resolution: Option<Named>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub assignee: Option<JiraUser>,
    /// `YYYY-MM-DD`.
    #[serde(default)]
    pub duedate: Option<String>,
    #[serde(default)]
    pub created: Option<String>,
    #[serde(default)]
    pub updated: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraStatus {
    pub name: String,
    #[serde(default, rename = "statusCategory")]
    pub category: Option<CategoryRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRef {
    /// `new`, `indeterminate` or `done` (`undefined` on odd setups).
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraUser {
    /// Cloud.
    #[serde(default, rename = "accountId")]
    pub account_id: Option<String>,
    /// Server / Data Center username.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, rename = "displayName")]
    pub display_name: Option<String>,
    #[serde(default, rename = "emailAddress")]
    pub email: Option<String>,
}

impl JiraUser {
    /// The assignee as a task field: the username (Server), else the display name (Cloud hides
    /// usernames), else the email, else the account id.
    pub fn as_assignee(&self) -> Option<String> {
        [
            &self.name,
            &self.display_name,
            &self.email,
            &self.account_id,
        ]
        .into_iter()
        .flatten()
        .find(|s| !s.trim().is_empty())
        .cloned()
    }

    /// Whether `who` names this user (any of its names, case-insensitively).
    pub fn is(&self, who: &str) -> bool {
        let who = who.trim();
        [
            &self.name,
            &self.display_name,
            &self.email,
            &self.account_id,
        ]
        .into_iter()
        .flatten()
        .any(|s| s.eq_ignore_ascii_case(who))
    }
}

impl JiraIssue {
    /// The status category key: `new`, `indeterminate` or `done`.
    pub fn category(&self) -> &str {
        self.fields
            .status
            .as_ref()
            .and_then(|s| s.category.as_ref())
            .map_or("new", |c| c.key.as_str())
    }

    pub fn status_name(&self) -> &str {
        self.fields.status.as_ref().map_or("", |s| s.name.as_str())
    }

    pub fn is_open(&self) -> bool {
        self.category() != "done"
    }

    pub fn description(&self) -> String {
        match &self.fields.description {
            Some(Value::String(s)) => s.replace("\r\n", "\n").trim_end().to_owned(),
            Some(other @ Value::Object(_)) => adf_text(other).trim_end().to_owned(),
            _ => String::new(),
        }
    }

    pub fn created(&self) -> Timestamp {
        self.fields
            .created
            .as_deref()
            .and_then(parse_time)
            .unwrap_or(Timestamp(0))
    }

    pub fn updated(&self) -> Timestamp {
        self.fields
            .updated
            .as_deref()
            .and_then(parse_time)
            .unwrap_or(Timestamp(0))
    }

    /// The task this issue was published from, if it carries our property.
    pub fn marker(&self) -> Option<DocUrl> {
        self.properties
            .get(PROPERTY)?
            .get("task")?
            .as_str()?
            .parse()
            .ok()
    }
}

/// The text of an Atlassian Document Format node: paragraphs as lines.
fn adf_text(node: &Value) -> String {
    let mut out = String::new();
    fn walk(node: &Value, out: &mut String) {
        if let Some(text) = node.get("text").and_then(Value::as_str) {
            out.push_str(text);
        }
        if node.get("type").and_then(Value::as_str) == Some("hardBreak") {
            out.push('\n');
        }
        if let Some(content) = node.get("content").and_then(Value::as_array) {
            for child in content {
                walk(child, out);
            }
        }
        if matches!(
            node.get("type").and_then(Value::as_str),
            Some("paragraph" | "heading" | "listItem" | "codeBlock")
        ) {
            out.push('\n');
        }
    }
    walk(node, &mut out);
    out
}

/// A Jira time (`2026-12-18T11:45:51.123+0100`, or RFC 3339) as a [`Timestamp`].
pub fn parse_time(s: &str) -> Option<Timestamp> {
    let t = s.parse::<jiff::Timestamp>().ok().or_else(|| {
        jiff::fmt::strtime::parse("%Y-%m-%dT%H:%M:%S%.f%z", s)
            .ok()?
            .to_timestamp()
            .ok()
    })?;
    Some(Timestamp(t.as_millisecond()))
}

/// A due date `YYYY-MM-DD` as noon UTC of that day: the same calendar day in every time zone
/// from UTC−12 to UTC+11, and the same value on every machine (an imported task's first change
/// must not depend on where it was imported).
pub fn parse_due(s: &str) -> Option<Timestamp> {
    let date: jiff::civil::Date = s.trim().parse().ok()?;
    let t = date
        .at(12, 0, 0, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .ok()?
        .timestamp();
    Some(Timestamp(t.as_millisecond()))
}

/// A deadline as a due date: its day here (taskr reads a date-only deadline as local midnight).
pub fn format_due(t: Timestamp) -> Option<String> {
    let t = jiff::Timestamp::from_millisecond(t.as_millis()).ok()?;
    Some(
        t.to_zoned_datetime(jiff::tz::TimeZone::system())
            .date()
            .to_string(),
    )
}

/// The issue's web page.
pub fn browse_url(cfg: &JiraConfig, key: &str) -> String {
    format!("{}/browse/{key}", cfg.url)
}

/// The issue's values in local terms.
pub fn map_issue(issue: &JiraIssue, cfg: &JiraConfig, project: &Project) -> Values {
    let status = cfg
        .status_for(issue.status_name())
        .filter(|s| project.status(s).is_some())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let category = match issue.category() {
                "indeterminate" => StatusCategory::Active,
                "done" => match &issue.fields.resolution {
                    Some(r) if cfg.is_cancelled_resolution(&r.name) => StatusCategory::Cancelled,
                    _ => StatusCategory::Done,
                },
                _ => StatusCategory::Todo,
            };
            first_status(project, category)
        });
    let title = issue.fields.summary.as_deref().unwrap_or("").trim();
    Values {
        title: if title.is_empty() {
            "(untitled)".to_owned()
        } else {
            title.to_owned()
        },
        description: issue.description(),
        status,
        tags: issue
            .fields
            .labels
            .iter()
            .filter_map(|l| label_to_tag(l))
            .collect(),
        assignee: issue
            .fields
            .assignee
            .as_ref()
            .and_then(JiraUser::as_assignee),
        deadline: issue.fields.duedate.as_deref().and_then(parse_due),
    }
}

/// The issue as an [`Item`].
pub fn item(issue: &JiraIssue, cfg: &JiraConfig, project: &Project) -> Item {
    let updated = issue.updated();
    Item {
        key: issue.key.clone(),
        id: issue.id.clone(),
        url: browse_url(cfg, &issue.key),
        created: issue.created(),
        updated,
        updated_at: jiff::Timestamp::from_millisecond(updated.as_millis())
            .map(|t| t.to_string())
            .unwrap_or_default(),
        open: issue.is_open(),
        excluded: false,
        marker: issue.marker(),
        values: map_issue(issue, cfg, project),
        raw: Raw::Jira(Box::new(issue.clone())),
    }
}

// --- JQL -----------------------------------------------------------------------------------------

/// A JQL string literal.
pub fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The JQL selecting the external's scope: its project and extra JQL; not done unless
/// `include_closed` or `all_states`; updated at or after `since` (a JQL date, in the user's time
/// zone) when given. Ordered by `updated`, oldest first.
pub fn scope_jql(cfg: &JiraConfig, all_states: bool, since: Option<&str>) -> String {
    let mut jql = format!("project = {}", quote(&cfg.project));
    if let Some(extra) = cfg.jql.as_deref().filter(|q| !q.trim().is_empty()) {
        jql.push_str(&format!(" AND ({})", extra.trim()));
    }
    if !all_states && !cfg.include_closed {
        jql.push_str(" AND statusCategory != Done");
    }
    if let Some(since) = since {
        jql.push_str(&format!(" AND updated >= {}", quote(since)));
    }
    jql.push_str(" ORDER BY updated ASC");
    jql
}

/// `since` (RFC 3339) as a JQL date in `tz`, the time zone Jira reads JQL dates in (the user's).
/// JQL dates have minutes, so this rounds down.
pub fn jql_time(since: &str, tz: &jiff::tz::TimeZone) -> Option<String> {
    let t: jiff::Timestamp = since.parse().ok()?;
    Some(
        t.to_zoned_datetime(tz.clone())
            .strftime("%Y/%m/%d %H:%M")
            .to_string(),
    )
}

/// The user's time zone (`GET /rest/api/2/myself`), which JQL dates are read in.
pub fn time_zone(client: &Client) -> Result<Option<jiff::tz::TimeZone>> {
    #[derive(Deserialize)]
    struct Myself {
        #[serde(default, rename = "timeZone")]
        time_zone: Option<String>,
    }
    let me: Myself = client.get_json("/rest/api/2/myself")?;
    Ok(me
        .time_zone
        .and_then(|name| jiff::tz::TimeZone::get(&name).ok()))
}

/// Rejects extra JQL taskr can't AND with its own.
pub fn check_jql(jql: &str) -> Result<()> {
    if jql.to_ascii_lowercase().contains("order by") {
        return Err(Error::Config(
            "--jql can't have an ORDER BY: taskr orders the search itself".into(),
        ));
    }
    Ok(())
}

// --- Reads ---------------------------------------------------------------------------------------

/// The issues `jql` selects, every page (at most `limit` issues), with our property if
/// `properties`.
pub fn search(
    client: &Client,
    cfg: &JiraConfig,
    jql: &str,
    properties: bool,
    limit: Option<usize>,
) -> Result<Vec<JiraIssue>> {
    let page_size = limit.map_or(PAGE, |l| l.min(PAGE));
    let mut base = format!(
        "jql={}&fields={}&maxResults={page_size}",
        encode_query(jql),
        encode_query(FIELDS)
    );
    if properties {
        base.push_str(&format!("&properties={PROPERTY}"));
    }
    let mut all: Vec<JiraIssue> = Vec::new();
    let full = |all: &Vec<JiraIssue>| limit.is_some_and(|l| all.len() >= l);
    if cfg.is_cloud() {
        #[derive(Deserialize)]
        struct Page {
            #[serde(default)]
            issues: Vec<JiraIssue>,
            #[serde(default, rename = "nextPageToken")]
            next: Option<String>,
            #[serde(default, rename = "isLast")]
            is_last: Option<bool>,
        }
        let mut token: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut path = format!("/rest/api/2/search/jql?{base}");
            if let Some(t) = &token {
                path.push_str(&format!("&nextPageToken={}", encode_query(t)));
            }
            let page: Page = client.get_json(&path)?;
            all.extend(page.issues);
            match page.next {
                // A repeated token would loop forever (a known Cloud bug): stop.
                Some(next) if page.is_last != Some(true) && token.as_ref() != Some(&next) => {
                    token = Some(next);
                }
                _ => return Ok(all),
            }
            if full(&all) {
                return Ok(all);
            }
        }
    } else {
        #[derive(Deserialize)]
        struct Page {
            #[serde(default)]
            issues: Vec<JiraIssue>,
            #[serde(default)]
            total: Option<usize>,
        }
        let mut start = 0;
        for _ in 0..MAX_PAGES {
            let page: Page =
                client.get_json(&format!("/rest/api/2/search?{base}&startAt={start}"))?;
            let n = page.issues.len();
            all.extend(page.issues);
            start += n;
            if n == 0 || page.total.is_none_or(|total| start >= total) || full(&all) {
                return Ok(all);
            }
        }
    }
    Err(Error::Decode {
        service: Service::Jira,
        what: "search".into(),
        message: format!("more than {MAX_PAGES} pages"),
    })
}

pub fn issue_path(id_or_key: &str) -> String {
    format!("/rest/api/2/issue/{}", encode_query(id_or_key))
}

/// The issue, by id or key, with our property.
pub fn fetch_issue(client: &Client, id_or_key: &str) -> Result<JiraIssue> {
    client.get_json(&format!(
        "{}?fields={}&properties={PROPERTY}",
        issue_path(id_or_key),
        encode_query(FIELDS)
    ))
}

/// How many of the most recently created issues `find_published` scans.
const RECENT: usize = 50;

/// The issue already published from `task`, found by its property among the project's issues
/// created in the last week, newest first. Reads only.
pub fn find_published(
    client: &Client,
    cfg: &JiraConfig,
    task: DocUrl,
) -> Result<Option<JiraIssue>> {
    let jql = format!(
        "project = {} AND created >= -7d ORDER BY created DESC",
        quote(&cfg.project)
    );
    Ok(search(client, cfg, &jql, true, Some(RECENT))?
        .into_iter()
        .find(|i| i.marker() == Some(task)))
}

// --- Transitions ---------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionDef {
    pub id: String,
    pub name: String,
    pub to: JiraStatus,
    /// The transition screen's fields (`expand=transitions.fields`).
    #[serde(default)]
    pub fields: BTreeMap<String, TransitionField>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionField {
    #[serde(default)]
    pub required: bool,
    #[serde(default, rename = "allowedValues")]
    pub allowed: Vec<Value>,
}

/// The transitions available from the issue's status now.
pub fn transitions(client: &Client, key: &str) -> Result<Vec<TransitionDef>> {
    #[derive(Deserialize)]
    struct List {
        #[serde(default)]
        transitions: Vec<TransitionDef>,
    }
    let list: List = client.get_json(&format!(
        "{}/transitions?expand=transitions.fields",
        issue_path(key)
    ))?;
    Ok(list.transitions)
}

/// The transition taskr will make, and the resolution it sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Transition {
    pub id: String,
    pub name: String,
    /// The Jira status it leads to.
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
}

fn category_key(c: StatusCategory) -> &'static str {
    match c {
        StatusCategory::Todo => "new",
        StatusCategory::Active => "indeterminate",
        StatusCategory::Done | StatusCategory::Cancelled => "done",
    }
}

/// Words that mark a transition or status as dropping the work.
fn sounds_cancelled(s: &str) -> bool {
    let s = s.to_lowercase();
    [
        "cancel",
        "won't",
        "wont",
        "reject",
        "decline",
        "abandon",
        "obsolete",
        "duplicate",
    ]
    .iter()
    .any(|w| s.contains(w))
}

/// The transition that takes an issue to local `status`: one whose target is a Jira status
/// `--status-map` maps to it; else (no mapping names it) one whose target is in the matching
/// status category and isn't mapped to another status, preferring for `cancelled` a
/// transition that sounds like it (and avoiding those for `done`).
pub fn pick_transition(
    cfg: &JiraConfig,
    project: &Project,
    status: &str,
    available: &[TransitionDef],
) -> Option<Transition> {
    let category = project.status(status).map(|s| s.category)?;
    let wanted: Vec<&str> = cfg.jira_statuses_for(status).collect();
    let chosen = if wanted.is_empty() {
        let mut candidates: Vec<&TransitionDef> = available
            .iter()
            .filter(|t| {
                t.to.category.as_ref().map(|c| c.key.as_str()) == Some(category_key(category))
                    && cfg.status_for(&t.to.name).is_none_or(|s| s == status)
            })
            .collect();
        let cancelled = category == StatusCategory::Cancelled;
        candidates.sort_by_key(|t| {
            let sounds = sounds_cancelled(&t.name) || sounds_cancelled(&t.to.name);
            sounds != cancelled
        });
        candidates.first().copied()
    } else {
        available
            .iter()
            .find(|t| wanted.iter().any(|w| w.eq_ignore_ascii_case(&t.to.name)))
    }?;
    let resolution = chosen.fields.get("resolution").and_then(|field| {
        let names: Vec<&str> = field
            .allowed
            .iter()
            .filter_map(|v| v.get("name").and_then(Value::as_str))
            .collect();
        match category {
            StatusCategory::Cancelled => names
                .iter()
                .find(|n| cfg.is_cancelled_resolution(n))
                .copied(),
            StatusCategory::Done => names
                .iter()
                .find(|n| {
                    ["done", "fixed", "resolved", "complete"]
                        .iter()
                        .any(|d| n.eq_ignore_ascii_case(d))
                })
                .or_else(|| names.iter().find(|n| !cfg.is_cancelled_resolution(n)))
                .copied(),
            _ => None,
        }
        .map(str::to_owned)
    });
    Some(Transition {
        id: chosen.id.clone(),
        name: chosen.name.clone(),
        to: chosen.to.name.clone(),
        resolution,
    })
}

/// The transitions on offer, for a message: `Start → In Progress, Close → Done`.
fn describe(available: &[TransitionDef]) -> String {
    if available.is_empty() {
        return "none".into();
    }
    available
        .iter()
        .map(|t| format!("{} → {}", t.name, t.to.name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// **Writes to Jira.** Makes `transition`.
pub fn transition(client: &Client, key: &str, t: &Transition) -> Result<()> {
    let mut body = json!({"transition": {"id": t.id}});
    if let Some(resolution) = &t.resolution {
        body["fields"] = json!({"resolution": {"name": resolution}});
    }
    client.write_empty("POST", &format!("{}/transitions", issue_path(key)), &body)
}

// --- Users ---------------------------------------------------------------------------------------

/// The user `who` names among those assignable to issue `key`; `Err` with a reason when none or
/// several match.
pub fn find_assignee(
    client: &Client,
    cfg: &JiraConfig,
    key: &str,
    who: &str,
) -> Result<std::result::Result<JiraUser, String>> {
    let param = if cfg.is_cloud() { "query" } else { "username" };
    let users: Vec<JiraUser> = client.get_json(&format!(
        "/rest/api/2/user/assignable/search?issueKey={}&{param}={}&maxResults=50",
        encode_query(key),
        encode_query(who)
    ))?;
    let matching: Vec<JiraUser> = users.into_iter().filter(|u| u.is(who)).collect();
    Ok(match matching.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(format!("no user assignable to {key} is called `{who}`")),
        _ => Err(format!(
            "several users assignable to {key} are called `{who}`"
        )),
    })
}

/// The `assignee` field value for `user`.
fn assignee_field(cfg: &JiraConfig, user: Option<&JiraUser>) -> Value {
    match user {
        None => Value::Null,
        Some(u) if cfg.is_cloud() => json!({"accountId": u.account_id}),
        Some(u) => json!({"name": u.name}),
    }
}

// --- Push ----------------------------------------------------------------------------------------

/// What `push` would send to a Jira issue.
#[derive(Debug, Clone, Serialize)]
pub struct PushPlan {
    pub key: String,
    /// The `PUT` body's `fields`; empty when no field is edited.
    pub fields: Map<String, Value>,
    /// The status change.
    pub transition: Option<Transition>,
    pub changes: Vec<PlannedChange>,
    pub skipped: Vec<PlannedChange>,
}

impl PushPlan {
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.transition.is_none()
    }

    /// The requests, for showing.
    pub fn request(&self) -> Value {
        let mut v = json!({});
        if !self.fields.is_empty() {
            v["fields"] = Value::Object(self.fields.clone());
        }
        if let Some(t) = &self.transition {
            v["transition"] = serde_json::to_value(t).unwrap_or(Value::Null);
        }
        v
    }
}

/// Plans pushing `fields` (only those whose local value differs from the issue's) of `task` to
/// `issue`. Reads the issue's transitions and assignable users when the status or the assignee
/// is to change.
pub fn plan_push(
    client: &Client,
    cfg: &JiraConfig,
    project: &Project,
    task: &Task,
    issue: &JiraIssue,
    fields: &[Field],
) -> Result<PushPlan> {
    let local = Values::of_task(task);
    let upstream = map_issue(issue, cfg, project);
    let mut plan = PushPlan {
        key: issue.key.clone(),
        fields: Map::new(),
        transition: None,
        changes: Vec::new(),
        skipped: Vec::new(),
    };
    for &field in fields {
        let (from, to) = (upstream.encode(field), local.encode(field));
        if from == to {
            continue;
        }
        let change = |note: Option<String>| PlannedChange {
            field: field.name(),
            from: from.clone(),
            to: to.clone(),
            note,
        };
        match field {
            Field::Title => {
                plan.fields.insert("summary".into(), json!(local.title));
            }
            Field::Description => {
                plan.fields
                    .insert("description".into(), json!(local.description));
            }
            Field::Status => {
                let available = transitions(client, &issue.key)?;
                match pick_transition(cfg, project, &local.status, &available) {
                    Some(t) => {
                        let note = Some(match &t.resolution {
                            Some(r) => {
                                format!("transition `{}` to {}, resolution {r}", t.name, t.to)
                            }
                            None => format!("transition `{}` to {}", t.name, t.to),
                        });
                        plan.transition = Some(t);
                        plan.changes.push(change(note));
                    }
                    None => {
                        let wanted: Vec<&str> = cfg.jira_statuses_for(&local.status).collect();
                        let target = if wanted.is_empty() {
                            format!("a status for `{}`; map one with --status-map", local.status)
                        } else {
                            format!("{} (mapped to `{}`)", wanted.join(" or "), local.status)
                        };
                        plan.skipped.push(change(Some(format!(
                            "no transition from `{}` leads to {target} (available: {})",
                            issue.status_name(),
                            describe(&available)
                        ))));
                    }
                }
                continue;
            }
            Field::Tags => {
                // Keep an existing label's spelling.
                let labels: Vec<String> = local
                    .tags
                    .iter()
                    .map(|tag| {
                        issue
                            .fields
                            .labels
                            .iter()
                            .find(|l| label_to_tag(l).as_deref() == Some(tag))
                            .cloned()
                            .unwrap_or_else(|| tag.clone())
                    })
                    .collect();
                plan.fields.insert("labels".into(), json!(labels));
            }
            Field::Assignee => match local.assignee.as_deref() {
                None => {
                    plan.fields.insert("assignee".into(), Value::Null);
                }
                Some(who) => match find_assignee(client, cfg, &issue.key, who)? {
                    Ok(user) => {
                        plan.fields
                            .insert("assignee".into(), assignee_field(cfg, Some(&user)));
                    }
                    Err(reason) => {
                        plan.skipped.push(change(Some(reason)));
                        continue;
                    }
                },
            },
            Field::Deadline => {
                let due = local.deadline.and_then(format_due);
                if due == issue.fields.duedate {
                    continue; // The same day: Jira can't hold the time of day.
                }
                plan.fields.insert("duedate".into(), json!(due));
            }
        }
        plan.changes.push(change(None));
    }
    Ok(plan)
}

/// **Writes to Jira.** Edits the fields, then makes the transition; returns the issue as Jira now
/// has it.
pub fn push(client: &Client, plan: &PushPlan) -> Result<JiraIssue> {
    if !plan.fields.is_empty() {
        client.write_empty(
            "PUT",
            &issue_path(&plan.key),
            &json!({"fields": plan.fields}),
        )?;
    }
    if let Some(t) = &plan.transition {
        transition(client, &plan.key, t)?;
    }
    fetch_issue(client, &plan.key)
}

// --- Publish -------------------------------------------------------------------------------------

/// What `publish` would do.
#[derive(Debug, Clone, Serialize)]
pub struct PublishPlan {
    /// An issue already published from this task (found by its property): it is linked instead.
    pub existing: Option<JiraIssue>,
    /// The `POST /rest/api/2/issue` body otherwise.
    pub create: Value,
    /// The local status to move the new issue to afterwards (a task that isn't to do).
    pub then_status: Option<String>,
}

pub fn plan_publish(
    client: &Client,
    cfg: &JiraConfig,
    project: &Project,
    url: DocUrl,
    task: &Task,
    labels: bool,
) -> Result<PublishPlan> {
    let existing = find_published(client, cfg, url)?;
    let mut fields = json!({
        "project": {"key": cfg.project},
        "issuetype": {"name": cfg.issue_type()},
        "summary": task.title,
    });
    let description = task.description.as_str().trim_end();
    if !description.is_empty() {
        fields["description"] = json!(description);
    }
    if labels {
        fields["labels"] = json!(task.tags.keys().collect::<Vec<_>>());
    }
    if let Some(due) = task.deadline.and_then(format_due) {
        fields["duedate"] = json!(due);
    }
    let create = json!({
        "fields": fields,
        "properties": [{"key": PROPERTY, "value": {"task": url.to_string()}}],
    });
    // A new issue starts in the workflow's first status, which reads as the first todo status.
    let starts_as = first_status(project, StatusCategory::Todo);
    let then_status = (task.status != starts_as && project.status(&task.status).is_some())
        .then(|| task.status.clone());
    Ok(PublishPlan {
        existing,
        create,
        then_status,
    })
}

/// **Writes to Jira.** Creates the issue (with our property) and moves it to the task's status
/// when a transition leads there. Returns the issue and, if the status couldn't be set, why.
/// With `plan.existing`, writes nothing and returns that issue.
pub fn publish(
    client: &Client,
    cfg: &JiraConfig,
    project: &Project,
    plan: &PublishPlan,
) -> Result<(JiraIssue, Option<String>)> {
    if let Some(issue) = &plan.existing {
        return Ok((issue.clone(), None));
    }
    #[derive(Deserialize)]
    struct Created {
        key: String,
    }
    let created: Created = match client.write("POST", "/rest/api/2/issue", &plan.create) {
        Ok(created) => created,
        // A Jira that doesn't take properties on create: create, then set the property.
        Err(Error::Http {
            status: 400,
            ref message,
            ..
        }) if message.to_lowercase().contains("propert") => {
            let mut body = plan.create.clone();
            let property = body
                .as_object_mut()
                .and_then(|o| o.remove("properties"))
                .and_then(|p| p.get(0).and_then(|p| p.get("value")).cloned())
                .unwrap_or(Value::Null);
            let created: Created = client.write("POST", "/rest/api/2/issue", &body)?;
            client.write_empty(
                "PUT",
                &format!("{}/properties/{PROPERTY}", issue_path(&created.key)),
                &property,
            )?;
            created
        }
        Err(e) => return Err(e),
    };
    let mut note = None;
    if let Some(status) = &plan.then_status {
        let available = transitions(client, &created.key)?;
        match pick_transition(cfg, project, status, &available) {
            Some(t) => transition(client, &created.key, &t)?,
            None => {
                note = Some(format!(
                    "no transition leads to a status for `{status}` (available: {}); it stays in \
                     its first status",
                    describe(&available)
                ))
            }
        }
    }
    Ok((fetch_issue(client, &created.key)?, note))
}

// --- Comment -------------------------------------------------------------------------------------

/// **Writes to Jira.** Comments on the issue; returns the comment's URL.
pub fn comment(client: &Client, cfg: &JiraConfig, key: &str, text: &str) -> Result<String> {
    if text.trim().is_empty() {
        return Err(Error::Invalid("the comment is empty".into()));
    }
    #[derive(Deserialize)]
    struct Comment {
        id: String,
    }
    let c: Comment = client.write(
        "POST",
        &format!("{}/comment", issue_path(key)),
        &json!({"body": text}),
    )?;
    Ok(format!(
        "{}?focusedCommentId={}",
        browse_url(cfg, key),
        c.id
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> JiraConfig {
        JiraConfig::new("https://acme.atlassian.net", "ABC").unwrap()
    }

    fn project() -> Project {
        let mut p = Project::new("P", "P");
        p.add_status(
            taskr_model::Status::new("review", "Review", StatusCategory::Active),
            taskr_model::Position::Last,
        )
        .unwrap();
        p
    }

    fn issue(status: &str, category: &str, resolution: Option<&str>) -> JiraIssue {
        serde_json::from_value(json!({
            "id": "10001",
            "key": "ABC-1",
            "fields": {
                "summary": " Fix it ",
                "description": "Line one\r\nline two\n",
                "status": {"name": status, "statusCategory": {"key": category}},
                "resolution": resolution.map(|r| json!({"name": r})),
                "labels": ["Backend", "ui"],
                "assignee": {"accountId": "557058:1", "displayName": "Ada Lovelace"},
                "duedate": "2027-01-15",
                "created": "2026-01-01T10:00:00.000+0100",
                "updated": "2026-01-02T10:00:00.000+0000",
            },
            "properties": {"taskr": {"task": "automerge:2j9knpCseyhnK8izDmLpGP5WMdZQ"}},
        }))
        .unwrap()
    }

    #[test]
    fn maps_fields() {
        let (c, p) = (cfg(), project());
        let v = map_issue(&issue("To Do", "new", None), &c, &p);
        assert_eq!(v.title, "Fix it");
        assert_eq!(v.description, "Line one\nline two");
        assert_eq!(v.status, "todo");
        assert_eq!(
            v.tags.iter().cloned().collect::<Vec<_>>(),
            ["backend", "ui"]
        );
        assert_eq!(v.assignee.as_deref(), Some("Ada Lovelace"));
        assert_eq!(v.deadline, parse_due("2027-01-15"));
        assert_eq!(
            map_issue(&issue("In Progress", "indeterminate", None), &c, &p).status,
            "doing"
        );
        assert_eq!(
            map_issue(&issue("Done", "done", Some("Done")), &c, &p).status,
            "done"
        );
        assert_eq!(
            map_issue(&issue("Done", "done", Some("Won't Do")), &c, &p).status,
            "cancelled"
        );
        let mut mapped = cfg();
        mapped.add_status("In Review=review").unwrap();
        assert_eq!(
            map_issue(&issue("In review", "indeterminate", None), &mapped, &p).status,
            "review"
        );

        let i = item(&issue("Done", "done", None), &c, &p);
        assert!(!i.open);
        assert_eq!(i.url, "https://acme.atlassian.net/browse/ABC-1");
        assert_eq!(i.updated_at, "2026-01-02T10:00:00Z");
        assert_eq!(i.created, parse_time("2026-01-01T09:00:00Z").unwrap());
        assert!(i.marker.is_some());
    }

    #[test]
    fn builds_jql() {
        let mut c = cfg();
        assert_eq!(
            scope_jql(&c, false, None),
            "project = \"ABC\" AND statusCategory != Done ORDER BY updated ASC"
        );
        c.jql = Some("labels = backend".into());
        assert_eq!(
            scope_jql(&c, true, Some("2026/12/18 12:35")),
            "project = \"ABC\" AND (labels = backend) AND updated >= \"2026/12/18 12:35\" \
             ORDER BY updated ASC"
        );
        let oslo = jiff::tz::TimeZone::get("Europe/Oslo").unwrap();
        assert_eq!(
            jql_time("2026-12-18T11:35:51Z", &oslo).as_deref(),
            Some("2026/12/18 12:35")
        );
        assert!(check_jql("a = b order by x").is_err());
        assert_eq!(quote(r#"a"b"#), r#""a\"b""#);
    }

    #[test]
    fn due_dates_round_trip() {
        let t = parse_due("2027-01-15").unwrap();
        assert_eq!(format_due(t).as_deref(), Some("2027-01-15"));
    }

    fn t(id: &str, name: &str, to: &str, category: &str, resolutions: &[&str]) -> TransitionDef {
        let mut fields = BTreeMap::new();
        if !resolutions.is_empty() {
            fields.insert(
                "resolution".to_owned(),
                TransitionField {
                    required: true,
                    allowed: resolutions.iter().map(|r| json!({"name": r})).collect(),
                },
            );
        }
        TransitionDef {
            id: id.into(),
            name: name.into(),
            to: JiraStatus {
                name: to.into(),
                category: Some(CategoryRef {
                    key: category.into(),
                }),
            },
            fields,
        }
    }

    #[test]
    fn picks_transitions() {
        let (c, p) = (cfg(), project());
        let available = [
            t("11", "Start", "In Progress", "indeterminate", &[]),
            t("21", "Won't do", "Closed", "done", &["Done", "Won't Do"]),
            t("31", "Finish", "Done", "done", &["Fixed", "Won't Do"]),
        ];
        let doing = pick_transition(&c, &p, "doing", &available).unwrap();
        assert_eq!(doing.id, "11");
        let done = pick_transition(&c, &p, "done", &available).unwrap();
        assert_eq!(
            (done.id.as_str(), done.resolution.as_deref()),
            ("31", Some("Fixed"))
        );
        let cancelled = pick_transition(&c, &p, "cancelled", &available).unwrap();
        assert_eq!(
            (cancelled.id.as_str(), cancelled.resolution.as_deref()),
            ("21", Some("Won't Do"))
        );
        assert!(pick_transition(&c, &p, "todo", &available).is_none());

        let mut mapped = cfg();
        mapped.add_status("Closed=done").unwrap();
        assert_eq!(
            pick_transition(&mapped, &p, "done", &available).unwrap().id,
            "21"
        );
    }
}
