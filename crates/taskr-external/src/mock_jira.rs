//! TESTS ONLY (feature `mock`): a local fake of the Jira REST API v2 endpoints taskr uses, so no
//! test needs a Jira.
//!
//! It plays Jira Cloud (search at `/rest/api/2/search/jql` paged by `nextPageToken`; the old
//! `/search` answers 410 as on Cloud since 2025) or Jira Server / Data Center (`/search` paged by
//! `startAt`). It keeps issues, a simple workflow (To Do, In Progress, Done; every status reaches
//! every other, the move to Done asks for a resolution), users, comments and issue properties,
//! and evaluates the JQL taskr sends (`project =`, `statusCategory != Done`, `updated >=` in the
//! user's time zone, `created >= -Nd`, `labels =`, `key =`, `ORDER BY`). Anything else in a JQL is
//! a 400, so a test notices. Its clock ticks a minute at a time, as JQL dates have minutes.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use serde_json::{Value, json};

use crate::mock::{Answer, Logs, Recorded, query_params, spawn, stop};

/// Issue times are this plus the mock's clock, in minutes.
const EPOCH: i64 = 1_767_225_600; // 2026-01-01T00:00:00Z

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockJiraIssue {
    pub id: u64,
    pub key: String,
    pub project: String,
    pub summary: String,
    pub description: Option<String>,
    pub status: String,
    /// `new`, `indeterminate` or `done`.
    pub category: String,
    pub resolution: Option<String>,
    pub labels: Vec<String>,
    /// A user's account id (Cloud) or name (Server).
    pub assignee: Option<String>,
    pub duedate: Option<String>,
    pub created: i64,
    pub updated: i64,
    pub properties: BTreeMap<String, Value>,
    /// Answers 404 and leaves searches.
    pub deleted: bool,
}

impl MockJiraIssue {
    /// Moves it to one of the workflow's statuses (`To Do`, `In Progress`, `Done`, `Closed`).
    pub fn set_status(&mut self, status: &str, resolution: Option<&str>) {
        let (name, category) = workflow_status(status).expect("no such mock status");
        self.status = name.to_owned();
        self.category = category.to_owned();
        self.resolution = if category == "done" {
            Some(resolution.unwrap_or("Done").to_owned())
        } else {
            None
        };
    }
}

/// A user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockUser {
    pub account_id: String,
    pub name: String,
    pub display_name: String,
}

#[derive(Debug, Clone)]
struct Injected {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

#[derive(Debug)]
struct State {
    cloud: bool,
    issues: Vec<MockJiraIssue>,
    users: Vec<MockUser>,
    comments: Vec<(String, String)>,
    log: Vec<Recorded>,
    clock: i64,
    next_id: u64,
    page_size: Option<usize>,
    auth: Option<String>,
    time_zone: String,
    properties_on_create: bool,
    inject: VecDeque<Injected>,
}

impl Logs for State {
    fn record(&mut self, request: Recorded) {
        self.log.push(request);
    }
}

/// The running fake. Stops when dropped.
#[derive(Debug)]
pub struct MockJira {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// The workflow: (status, category).
const WORKFLOW: [(&str, &str); 4] = [
    ("To Do", "new"),
    ("In Progress", "indeterminate"),
    ("Done", "done"),
    ("Closed", "done"),
];

fn workflow_status(name: &str) -> Option<(&'static str, &'static str)> {
    WORKFLOW
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .copied()
}

/// The resolutions the move to a done status offers.
const RESOLUTIONS: [&str; 3] = ["Done", "Won't Do", "Duplicate"];

impl MockJira {
    /// A Jira Cloud.
    pub fn cloud() -> Self {
        Self::start(true)
    }

    /// A Jira Server / Data Center.
    pub fn server() -> Self {
        Self::start(false)
    }

    fn start(cloud: bool) -> Self {
        let state = Arc::new(Mutex::new(State {
            cloud,
            issues: Vec::new(),
            users: Vec::new(),
            comments: Vec::new(),
            log: Vec::new(),
            clock: 1,
            next_id: 10_000,
            page_size: None,
            auth: None,
            time_zone: "UTC".into(),
            properties_on_create: true,
            inject: VecDeque::new(),
        }));
        let (addr, stop, thread) = spawn(state.clone(), route);
        Self {
            addr,
            state,
            stop,
            thread: Some(thread),
        }
    }

    /// The site's base URL: `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Answer 401 unless requests carry exactly this `Authorization` header.
    pub fn require_auth(&self, header: &str) {
        self.lock().auth = Some(header.to_owned());
    }

    /// The user's time zone, which JQL dates are read in (default `UTC`).
    pub fn set_time_zone(&self, tz: &str) {
        self.lock().time_zone = tz.to_owned();
    }

    /// Search pages hold at most `n` issues.
    pub fn set_page_size(&self, n: usize) {
        self.lock().page_size = Some(n);
    }

    /// Creating an issue with `properties` is a 400 (an older Jira).
    pub fn reject_properties_on_create(&self) {
        self.lock().properties_on_create = false;
    }

    /// The next request is answered with this, whatever it asks.
    pub fn inject(&self, status: u16, headers: &[(&str, &str)], body: &str) {
        self.lock().inject.push_back(Injected {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.to_owned(),
        });
    }

    pub fn add_user(&self, account_id: &str, name: &str, display_name: &str) {
        self.lock().users.push(MockUser {
            account_id: account_id.into(),
            name: name.into(),
            display_name: display_name.into(),
        });
    }

    /// Moves the clock on by `minutes`.
    pub fn tick(&self, minutes: i64) {
        self.lock().clock += minutes;
    }

    /// The mock's now, as RFC 3339.
    pub fn now(&self) -> String {
        time_rfc3339(self.lock().clock)
    }

    /// Adds an issue in To Do to `project`; `f` may change it first. Returns its key.
    pub fn add_issue(
        &self,
        project: &str,
        summary: &str,
        f: impl FnOnce(&mut MockJiraIssue),
    ) -> String {
        let mut s = self.lock();
        let mut issue = new_issue(&mut s, project, summary);
        f(&mut issue);
        let key = issue.key.clone();
        s.issues.push(issue);
        key
    }

    /// Changes an issue (its `updated` moves on a minute).
    pub fn update_issue(&self, key: &str, f: impl FnOnce(&mut MockJiraIssue)) {
        let mut s = self.lock();
        s.clock += 1;
        let now = s.clock;
        let issue = s
            .issues
            .iter_mut()
            .find(|i| i.key == key)
            .expect("no such mock issue");
        f(issue);
        issue.updated = now;
    }

    /// Deletes an issue: it answers 404 from now on and leaves searches.
    pub fn delete_issue(&self, key: &str) {
        self.update_issue(key, |i| i.deleted = true);
    }

    pub fn issue(&self, key: &str) -> MockJiraIssue {
        self.lock()
            .issues
            .iter()
            .find(|i| i.key == key)
            .cloned()
            .expect("no such mock issue")
    }

    pub fn issues(&self) -> Vec<MockJiraIssue> {
        self.lock().issues.clone()
    }

    /// Comments posted: (key, body).
    pub fn comments(&self) -> Vec<(String, String)> {
        self.lock().comments.clone()
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.lock().log.clone()
    }

    /// The requests that weren't `GET`s.
    pub fn writes(&self) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.method != "GET")
            .collect()
    }

    pub fn clear_log(&self) {
        self.lock().log.clear();
    }
}

impl Drop for MockJira {
    fn drop(&mut self) {
        stop(self.addr, &self.stop, self.thread.take());
    }
}

fn new_issue(s: &mut State, project: &str, summary: &str) -> MockJiraIssue {
    s.clock += 1;
    s.next_id += 1;
    let number = s.issues.iter().filter(|i| i.project == project).count() + 1;
    MockJiraIssue {
        id: s.next_id,
        key: format!("{project}-{number}"),
        project: project.to_owned(),
        summary: summary.to_owned(),
        description: None,
        status: "To Do".into(),
        category: "new".into(),
        resolution: None,
        labels: Vec::new(),
        assignee: None,
        duedate: None,
        created: s.clock,
        updated: s.clock,
        properties: BTreeMap::new(),
        deleted: false,
    }
}

fn timestamp(t: i64) -> jiff::Timestamp {
    jiff::Timestamp::from_second(EPOCH + t * 60).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

fn time_rfc3339(t: i64) -> String {
    timestamp(t).to_string()
}

/// Jira's own format: `2026-01-01T00:01:00.000+0000`.
fn time_jira(t: i64) -> String {
    timestamp(t)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%.3f%z")
        .to_string()
}

fn user_json(s: &State, who: &str) -> Value {
    let user = s
        .users
        .iter()
        .find(|u| u.account_id == who || u.name == who);
    match (user, s.cloud) {
        (Some(u), true) => json!({"accountId": u.account_id, "displayName": u.display_name}),
        (Some(u), false) => json!({"name": u.name, "key": u.name, "displayName": u.display_name}),
        (None, true) => json!({"accountId": who, "displayName": who}),
        (None, false) => json!({"name": who, "displayName": who}),
    }
}

fn issue_json(s: &State, i: &MockJiraIssue, properties: bool, addr: SocketAddr) -> Value {
    let mut v = json!({
        "id": i.id.to_string(),
        "key": i.key,
        "self": format!("http://{addr}/rest/api/2/issue/{}", i.id),
        "fields": {
            "summary": i.summary,
            "description": i.description,
            "status": {"name": i.status, "statusCategory": {"key": i.category}},
            "resolution": i.resolution.as_ref().map(|r| json!({"name": r})),
            "labels": i.labels,
            "assignee": i.assignee.as_ref().map(|a| user_json(s, a)),
            "duedate": i.duedate,
            "created": time_jira(i.created),
            "updated": time_jira(i.updated),
        },
    });
    if properties {
        v["properties"] = json!(i.properties);
    }
    v
}

fn error(status: u16, message: &str) -> Answer {
    Answer::json(status, json!({"errorMessages": [message], "errors": {}}))
}

// --- JQL -----------------------------------------------------------------------------------------

/// Splits `s` at ` AND ` outside quotes and parentheses.
fn split_and(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let (mut depth, mut quoted, mut cur) = (0i32, false, String::new());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' {
            quoted = !quoted;
        } else if !quoted && c == '(' {
            depth += 1;
        } else if !quoted && c == ')' {
            depth -= 1;
        }
        let rest: String = chars[i..].iter().take(5).collect();
        if !quoted && depth == 0 && rest.eq_ignore_ascii_case(" and ") {
            parts.push(cur.trim().to_owned());
            cur.clear();
            i += 5;
            continue;
        }
        cur.push(c);
        i += 1;
    }
    parts.push(cur.trim().to_owned());
    parts
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s)
        .replace("\\\"", "\"")
}

/// Whether `issue` matches one JQL condition; `Err` for JQL the mock doesn't know.
fn matches(s: &State, issue: &MockJiraIssue, cond: &str) -> Result<bool, String> {
    let cond = cond.trim();
    if let Some(inner) = cond.strip_prefix('(').and_then(|c| c.strip_suffix(')')) {
        for part in split_and(inner) {
            if !matches(s, issue, &part)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let words: Vec<&str> = cond.splitn(3, ' ').collect();
    let [field, op, value] = words.as_slice() else {
        return Err(format!("the mock can't read `{cond}`"));
    };
    let value = unquote(value);
    match (field.to_ascii_lowercase().as_str(), *op) {
        ("project", "=") => Ok(issue.project.eq_ignore_ascii_case(&value)),
        ("key" | "issuekey", "=") => Ok(issue.key.eq_ignore_ascii_case(&value)),
        ("statuscategory", "!=") if value.eq_ignore_ascii_case("done") => {
            Ok(issue.category != "done")
        }
        ("statuscategory", "=") if value.eq_ignore_ascii_case("done") => {
            Ok(issue.category == "done")
        }
        ("labels", "=") => Ok(issue.labels.iter().any(|l| l == &value)),
        ("created", ">=") if value.starts_with('-') && value.ends_with('d') => {
            let days: i64 = value[1..value.len() - 1]
                .parse()
                .map_err(|_| format!("bad relative date `{value}`"))?;
            Ok(issue.created >= s.clock - days * 24 * 60)
        }
        ("updated", ">=") => {
            let tz = jiff::tz::TimeZone::get(&s.time_zone).map_err(|e| e.to_string())?;
            let dt = jiff::civil::DateTime::strptime("%Y/%m/%d %H:%M", &value)
                .map_err(|e| format!("bad JQL date `{value}`: {e}"))?;
            let since = dt
                .to_zoned_datetime(tz)
                .map_err(|e| e.to_string())?
                .timestamp();
            Ok(timestamp(issue.updated) >= since)
        }
        _ => Err(format!("the mock can't read `{cond}`")),
    }
}

/// The issues `jql` selects, in its order.
fn select(s: &State, jql: &str) -> Result<Vec<MockJiraIssue>, String> {
    let lower = jql.to_ascii_lowercase();
    let (filter, order) = match lower.find(" order by ") {
        Some(at) => (&jql[..at], Some(jql[at + 10..].trim().to_ascii_lowercase())),
        None => (jql, None),
    };
    let conditions = split_and(filter);
    let mut out = Vec::new();
    for issue in s.issues.iter().filter(|i| !i.deleted) {
        let mut ok = true;
        for c in &conditions {
            if !matches(s, issue, c)? {
                ok = false;
                break;
            }
        }
        if ok {
            out.push(issue.clone());
        }
    }
    match order.as_deref() {
        None | Some("updated asc") => out.sort_by_key(|i| (i.updated, i.id)),
        Some("created desc") => out.sort_by_key(|i| std::cmp::Reverse((i.created, i.id))),
        Some(other) => return Err(format!("the mock can't order by `{other}`")),
    }
    Ok(out)
}

// --- Routes --------------------------------------------------------------------------------------

fn route(s: &mut State, r: &Recorded, addr: SocketAddr) -> Answer {
    if let Some(inj) = s.inject.pop_front() {
        return Answer {
            status: inj.status,
            headers: inj.headers,
            body: inj.body,
        };
    }
    if let Some(auth) = &s.auth
        && r.header("authorization") != Some(auth.as_str())
    {
        return error(401, "You are not authenticated.");
    }
    let (path, query) = r.path.split_once('?').unwrap_or((&r.path, ""));
    let params = query_params(query);
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let body: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
    let with_properties = params.contains_key("properties");
    match (r.method.as_str(), segments.as_slice()) {
        ("GET", ["rest", "api", "2", "myself"]) => Answer::json(
            200,
            json!({"accountId": "me", "displayName": "Me", "timeZone": s.time_zone}),
        ),
        ("GET", ["rest", "api", "2", "search", "jql"]) if s.cloud => {
            let jql = params.get("jql").cloned().unwrap_or_default();
            let found = match select(s, &jql) {
                Ok(found) => found,
                Err(e) => return error(400, &e),
            };
            let max: usize = params
                .get("maxResults")
                .and_then(|m| m.parse().ok())
                .unwrap_or(50);
            let max = s.page_size.map_or(max, |cap| max.min(cap)).max(1);
            let start: usize = params
                .get("nextPageToken")
                .and_then(|t| t.strip_prefix("page-"))
                .and_then(|t| t.parse().ok())
                .unwrap_or(0);
            let page: Vec<Value> = found
                .iter()
                .skip(start)
                .take(max)
                .map(|i| issue_json(s, i, with_properties, addr))
                .collect();
            let more = start + max < found.len();
            let mut v = json!({"issues": page, "isLast": !more});
            if more {
                v["nextPageToken"] = json!(format!("page-{}", start + max));
            }
            Answer::json(200, v)
        }
        ("GET", ["rest", "api", "2", "search"]) if s.cloud => error(
            410,
            "The requested API has been removed. Please migrate to the /rest/api/3/search/jql API.",
        ),
        ("GET", ["rest", "api", "2", "search"]) => {
            let jql = params.get("jql").cloned().unwrap_or_default();
            let found = match select(s, &jql) {
                Ok(found) => found,
                Err(e) => return error(400, &e),
            };
            let max: usize = params
                .get("maxResults")
                .and_then(|m| m.parse().ok())
                .unwrap_or(50);
            let max = s.page_size.map_or(max, |cap| max.min(cap)).max(1);
            let start: usize = params
                .get("startAt")
                .and_then(|t| t.parse().ok())
                .unwrap_or(0);
            let page: Vec<Value> = found
                .iter()
                .skip(start)
                .take(max)
                .map(|i| issue_json(s, i, with_properties, addr))
                .collect();
            Answer::json(
                200,
                json!({"issues": page, "startAt": start, "maxResults": max, "total": found.len()}),
            )
        }
        ("GET", ["rest", "api", "2", "issue", which]) => match find(s, which) {
            Some(i) => Answer::json(200, issue_json(s, &s.issues[i], with_properties, addr)),
            None => error(
                404,
                "Issue does not exist or you do not have permission to see it.",
            ),
        },
        ("PUT", ["rest", "api", "2", "issue", which]) => {
            let Some(i) = find(s, which) else {
                return error(404, "Issue does not exist");
            };
            let fields = body.get("fields").cloned().unwrap_or(json!({}));
            if let Err(e) = apply_fields(s, i, &fields) {
                return Answer::json(400, json!({"errorMessages": [], "errors": e}));
            }
            s.clock += 1;
            s.issues[i].updated = s.clock;
            Answer::empty(204)
        }
        ("POST", ["rest", "api", "2", "issue"]) => {
            let fields = body.get("fields").cloned().unwrap_or(json!({}));
            if body.get("properties").is_some() && !s.properties_on_create {
                return Answer::json(
                    400,
                    json!({"errorMessages": [], "errors": {"properties": "Unrecognized field \"properties\""}}),
                );
            }
            let Some(project) = fields["project"]["key"].as_str() else {
                return Answer::json(
                    400,
                    json!({"errorMessages": [], "errors": {"project": "project is required"}}),
                );
            };
            if fields["summary"]
                .as_str()
                .is_none_or(|t| t.trim().is_empty())
            {
                return Answer::json(
                    400,
                    json!({"errorMessages": [], "errors": {"summary": "You must specify a summary of the issue."}}),
                );
            }
            let mut issue = new_issue(s, project, fields["summary"].as_str().unwrap_or(""));
            if let Some(props) = body.get("properties").and_then(Value::as_array) {
                for p in props {
                    if let Some(k) = p["key"].as_str() {
                        issue.properties.insert(k.to_owned(), p["value"].clone());
                    }
                }
            }
            s.issues.push(issue);
            let i = s.issues.len() - 1;
            if let Err(e) = apply_fields(s, i, &fields) {
                s.issues.pop();
                return Answer::json(400, json!({"errorMessages": [], "errors": e}));
            }
            let issue = &s.issues[i];
            Answer::json(
                201,
                json!({"id": issue.id.to_string(), "key": issue.key, "self": format!("http://{addr}/rest/api/2/issue/{}", issue.id)}),
            )
        }
        ("PUT", ["rest", "api", "2", "issue", which, "properties", key]) => {
            let Some(i) = find(s, which) else {
                return error(404, "Issue does not exist");
            };
            s.issues[i].properties.insert((*key).to_owned(), body);
            Answer::empty(201)
        }
        ("GET", ["rest", "api", "2", "issue", which, "transitions"]) => {
            let Some(i) = find(s, which) else {
                return error(404, "Issue does not exist");
            };
            let current = s.issues[i].status.clone();
            let transitions: Vec<Value> = WORKFLOW
                .iter()
                .enumerate()
                .filter(|(_, (name, _))| *name != current)
                .map(|(n, (name, category))| {
                    let mut t = json!({
                        "id": ((n + 1) * 10 + 1).to_string(),
                        "name": if *name == "Closed" { "Won't do".to_owned() } else { name.to_string() },
                        "to": {"name": name, "statusCategory": {"key": category}},
                        "fields": {},
                    });
                    if *category == "done" {
                        t["fields"]["resolution"] = json!({
                            "required": true,
                            "allowedValues": RESOLUTIONS.iter().map(|r| json!({"name": r})).collect::<Vec<_>>(),
                        });
                    }
                    t
                })
                .collect();
            Answer::json(200, json!({"transitions": transitions}))
        }
        ("POST", ["rest", "api", "2", "issue", which, "transitions"]) => {
            let Some(i) = find(s, which) else {
                return error(404, "Issue does not exist");
            };
            let id: usize = body["transition"]["id"]
                .as_str()
                .and_then(|t| t.parse().ok())
                .unwrap_or(0);
            let Some((name, category)) = (id / 10)
                .checked_sub(1)
                .and_then(|n| WORKFLOW.get(n))
                .copied()
            else {
                return error(400, "Transition id is not valid for this issue.");
            };
            if id % 10 != 1 || name == s.issues[i].status {
                return error(400, "Transition id is not valid for this issue.");
            }
            let resolution = body["fields"]["resolution"]["name"].as_str();
            if category == "done" && resolution.is_none() {
                return Answer::json(
                    400,
                    json!({"errorMessages": [], "errors": {"resolution": "Resolution is required."}}),
                );
            }
            s.issues[i].set_status(name, resolution);
            s.clock += 1;
            s.issues[i].updated = s.clock;
            Answer::empty(204)
        }
        ("POST", ["rest", "api", "2", "issue", which, "comment"]) => {
            let Some(i) = find(s, which) else {
                return error(404, "Issue does not exist");
            };
            let text = body["body"].as_str().unwrap_or("").to_owned();
            let key = s.issues[i].key.clone();
            s.comments.push((key, text));
            Answer::json(201, json!({"id": (10_000 + s.comments.len()).to_string()}))
        }
        ("GET", ["rest", "api", "2", "user", "assignable", "search"]) => {
            let q = params
                .get(if s.cloud { "query" } else { "username" })
                .cloned()
                .unwrap_or_default()
                .to_lowercase();
            let users: Vec<Value> = s
                .users
                .iter()
                .filter(|u| {
                    u.name.to_lowercase().contains(&q) || u.display_name.to_lowercase().contains(&q)
                })
                .map(|u| user_json(s, &u.account_id))
                .collect();
            Answer::json(200, json!(users))
        }
        _ => error(404, "Not found"),
    }
}

/// The index of the live issue with id or key `which`.
fn find(s: &State, which: &str) -> Option<usize> {
    s.issues.iter().position(|i| {
        !i.deleted && (i.id.to_string() == which || i.key.eq_ignore_ascii_case(which))
    })
}

/// Sets the fields an edit or create sends; errors as Jira's `errors` map.
fn apply_fields(s: &mut State, i: usize, fields: &Value) -> Result<(), Value> {
    let Some(fields) = fields.as_object() else {
        return Ok(());
    };
    for (name, value) in fields {
        match name.as_str() {
            "project" | "issuetype" => {}
            "summary" => s.issues[i].summary = value.as_str().unwrap_or("").to_owned(),
            "description" => s.issues[i].description = value.as_str().map(str::to_owned),
            "labels" => {
                let labels: Vec<String> = value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|l| l.as_str().map(str::to_owned))
                    .collect();
                if labels.iter().any(|l| l.contains(' ')) {
                    return Err(json!({"labels": "The label can't contain spaces."}));
                }
                s.issues[i].labels = labels;
            }
            "duedate" => s.issues[i].duedate = value.as_str().map(str::to_owned),
            "assignee" => {
                let who = if s.cloud {
                    value.get("accountId").and_then(Value::as_str)
                } else {
                    value.get("name").and_then(Value::as_str)
                };
                if !value.is_null() && who.is_none() {
                    return Err(json!({"assignee": "Specify a valid user."}));
                }
                s.issues[i].assignee = who.map(str::to_owned);
            }
            other => {
                return Err(json!({other: format!("Field '{other}' cannot be set.")}));
            }
        }
    }
    Ok(())
}
