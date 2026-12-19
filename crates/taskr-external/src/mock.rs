//! TESTS ONLY (feature `mock`): a local fake of the GitHub REST endpoints taskr uses, so no test
//! talks to the real GitHub.
//!
//! Plain HTTP/1.1 on `127.0.0.1`, one request per connection. It keeps issues per repo, records
//! every request (method, path, headers, body), and implements what taskr relies on: paging with
//! `Link: rel="next"`, ETags and 304s, `state`/`since` filters, a small search (`repo:`, `is:`,
//! `label:`, `updated:>=`, quoted phrases in bodies), creating, patching and commenting. Tests can
//! inject the next answer (a rate limit, say), delete issues (404 or 410), require a token, and
//! make search lag behind like GitHub's index does.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Issue times are this plus the mock's clock, in seconds.
const EPOCH: i64 = 1_767_225_600; // 2026-01-01T00:00:00Z

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockIssue {
    pub repo: String,
    pub number: u64,
    pub node_id: String,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    pub state_reason: Option<String>,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub milestone_due: Option<String>,
    pub is_pr: bool,
    pub created: i64,
    pub updated: i64,
    /// Answered with this status (404, 410) instead.
    pub deleted: Option<u16>,
}

/// A request the mock received.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    /// Path and query, as sent.
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone)]
struct Injected {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

#[derive(Debug, Default)]
struct State {
    issues: Vec<MockIssue>,
    comments: Vec<(String, u64, String)>,
    log: Vec<Recorded>,
    clock: i64,
    next_node: u64,
    page_size: Option<usize>,
    token: Option<String>,
    inject: VecDeque<Injected>,
    /// Issues created through the API stay out of search results (GitHub's index lags).
    search_lags: bool,
}

/// The running fake. Stops when dropped.
#[derive(Debug)]
pub struct MockGithub {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// A mock's state: it keeps a log of the requests it got.
pub(crate) trait Logs: Send + 'static {
    fn record(&mut self, request: Recorded);
}

impl Logs for State {
    fn record(&mut self, request: Recorded) {
        self.log.push(request);
    }
}

/// Serves `route` over `state` on a local port, one request per connection, until `stop`.
pub(crate) fn spawn<S: Logs>(
    state: Arc<Mutex<S>>,
    route: fn(&mut S, &Recorded, SocketAddr) -> Answer,
) -> (SocketAddr, Arc<AtomicBool>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the mock");
    let addr = listener.local_addr().expect("mock address");
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(conn) = conn {
                    let _ = handle(conn, &state, addr, route);
                }
            }
        })
    };
    (addr, stop, thread)
}

/// Stops a mock started with [`spawn`].
pub(crate) fn stop(addr: SocketAddr, stop: &AtomicBool, thread: Option<JoinHandle<()>>) {
    stop.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(addr);
    if let Some(t) = thread {
        let _ = t.join();
    }
}

impl MockGithub {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State {
            clock: 1,
            ..State::default()
        }));
        let (addr, stop, thread) = spawn(state.clone(), route);
        Self {
            addr,
            state,
            stop,
            thread: Some(thread),
        }
    }

    /// The API base URL: `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Answer 401 unless requests carry `Authorization: Bearer <token>`.
    pub fn require_token(&self, token: &str) {
        self.lock().token = Some(token.to_owned());
    }

    /// Pages hold at most `n` items, whatever `per_page` asks.
    pub fn set_page_size(&self, n: usize) {
        self.lock().page_size = Some(n);
    }

    /// Issues created through the API don't show up in search.
    pub fn set_search_lags(&self, lags: bool) {
        self.lock().search_lags = lags;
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

    /// Adds an open issue to `repo` (`owner/name`); `f` may change it first. Returns its number.
    pub fn add_issue(&self, repo: &str, title: &str, f: impl FnOnce(&mut MockIssue)) -> u64 {
        let mut s = self.lock();
        let issue = new_issue(&mut s, repo, title);
        let mut issue = issue;
        f(&mut issue);
        let number = issue.number;
        s.issues.push(issue);
        number
    }

    /// Changes an issue (its `updated_at` moves).
    pub fn update_issue(&self, repo: &str, number: u64, f: impl FnOnce(&mut MockIssue)) {
        let mut s = self.lock();
        s.clock += 1;
        let now = s.clock;
        let issue = s
            .issues
            .iter_mut()
            .find(|i| i.repo == repo && i.number == number)
            .expect("no such mock issue");
        f(issue);
        issue.updated = now;
    }

    /// Deletes an issue: it answers `status` (404 or 410) from now on and leaves listings.
    pub fn delete_issue(&self, repo: &str, number: u64, status: u16) {
        self.update_issue(repo, number, |i| i.deleted = Some(status));
    }

    pub fn issue(&self, repo: &str, number: u64) -> MockIssue {
        self.lock()
            .issues
            .iter()
            .find(|i| i.repo == repo && i.number == number)
            .cloned()
            .expect("no such mock issue")
    }

    pub fn issues(&self, repo: &str) -> Vec<MockIssue> {
        self.lock()
            .issues
            .iter()
            .filter(|i| i.repo == repo)
            .cloned()
            .collect()
    }

    /// Comments posted: (repo, number, body).
    pub fn comments(&self) -> Vec<(String, u64, String)> {
        self.lock().comments.clone()
    }

    /// Every request so far.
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

impl Drop for MockGithub {
    fn drop(&mut self) {
        stop(self.addr, &self.stop, self.thread.take());
    }
}

fn new_issue(s: &mut State, repo: &str, title: &str) -> MockIssue {
    s.clock += 1;
    s.next_node += 1;
    let number = s.issues.iter().filter(|i| i.repo == repo).count() as u64 + 1;
    MockIssue {
        repo: repo.to_owned(),
        number,
        node_id: format!("I_mock{}", s.next_node),
        title: title.to_owned(),
        body: None,
        state: "open".into(),
        state_reason: None,
        labels: Vec::new(),
        assignees: Vec::new(),
        milestone_due: None,
        is_pr: false,
        created: s.clock,
        updated: s.clock,
        deleted: None,
    }
}

fn time(t: i64) -> String {
    jiff::Timestamp::from_second(EPOCH + t)
        .map(|t| t.to_string())
        .unwrap_or_default()
}

fn parse_time(s: &str) -> Option<i64> {
    s.parse::<jiff::Timestamp>()
        .ok()
        .map(|t| t.as_second() - EPOCH)
}

fn issue_json(i: &MockIssue) -> Value {
    let mut v = json!({
        "number": i.number,
        "node_id": i.node_id,
        "html_url": format!("https://github.com/{}/{}/{}", i.repo, if i.is_pr { "pull" } else { "issues" }, i.number),
        "repository_url": format!("https://api.github.com/repos/{}", i.repo),
        "title": i.title,
        "body": i.body,
        "state": i.state,
        "state_reason": i.state_reason,
        "labels": i.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
        "assignees": i.assignees.iter().map(|l| json!({"login": l})).collect::<Vec<_>>(),
        "assignee": i.assignees.first().map(|l| json!({"login": l})),
        "milestone": i.milestone_due.as_ref().map(|d| json!({"title": "M", "due_on": d})),
        "created_at": time(i.created),
        "updated_at": time(i.updated),
    });
    if i.is_pr {
        v["pull_request"] = json!({"url": "x"});
    }
    v
}

pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: String,
}

impl Answer {
    pub(crate) fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    pub(crate) fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: String::new(),
        }
    }

    fn message(status: u16, message: &str) -> Self {
        Self::json(status, json!({"message": message}))
    }
}

fn handle<S: Logs>(
    conn: TcpStream,
    state: &Mutex<S>,
    addr: SocketAddr,
    route: fn(&mut S, &Recorded, SocketAddr) -> Answer,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return Ok(());
    };
    let (method, path) = (method.to_owned(), path.to_owned());
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let request = Recorded {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    let answer = {
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        s.record(request.clone());
        route(&mut s, &request, addr)
    };
    let mut answer = answer;
    // Conditional GETs.
    if request.method == "GET" && answer.status == 200 {
        let digest = Sha256::digest(answer.body.as_bytes());
        let etag = format!(
            "\"{}\"",
            digest
                .iter()
                .take(8)
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        if request.header("if-none-match") == Some(etag.as_str()) {
            answer = Answer {
                status: 304,
                headers: Vec::new(),
                body: String::new(),
            };
        } else {
            answer.headers.push(("ETag".into(), etag));
        }
    }
    let reason = match answer.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        304 => "Not Modified",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        410 => "Gone",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        _ => "Status",
    };
    let mut out = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        answer.status,
        answer.body.len()
    );
    for (k, v) in &answer.headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(&answer.body);
    let mut conn = conn;
    conn.write_all(out.as_bytes())?;
    conn.flush()
}

pub fn query_params(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (decode(k), decode(v))
        })
        .collect()
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => out.push(b),
                    Err(_) => out.extend_from_slice(&bytes[i..i + 3]),
                }
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encode(s: &str) -> String {
    crate::http::encode_query(s)
}

/// One page of `items`, with a `Link` header to the next.
fn paged(
    s: &State,
    items: Vec<Value>,
    params: &BTreeMap<String, String>,
    path: &str,
    addr: SocketAddr,
    wrap: impl Fn(Vec<Value>, usize) -> Value,
) -> Answer {
    let per_page: usize = params
        .get("per_page")
        .and_then(|p| p.parse().ok())
        .unwrap_or(30);
    let per_page = s.page_size.map_or(per_page, |cap| per_page.min(cap)).max(1);
    let page: usize = params
        .get("page")
        .and_then(|p| p.parse().ok())
        .unwrap_or(1)
        .max(1);
    let total = items.len();
    let start = (page - 1) * per_page;
    let chunk: Vec<Value> = items.into_iter().skip(start).take(per_page).collect();
    let mut answer = Answer::json(200, wrap(chunk, total));
    if start + per_page < total {
        let mut next = params.clone();
        next.insert("page".into(), (page + 1).to_string());
        let query: Vec<String> = next
            .iter()
            .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
            .collect();
        answer.headers.push((
            "Link".into(),
            format!("<http://{addr}{path}?{}>; rel=\"next\"", query.join("&")),
        ));
    }
    answer
}

fn route(s: &mut State, r: &Recorded, addr: SocketAddr) -> Answer {
    if let Some(inj) = s.inject.pop_front() {
        return Answer {
            status: inj.status,
            headers: inj.headers,
            body: inj.body,
        };
    }
    if let Some(token) = &s.token
        && r.header("authorization") != Some(format!("Bearer {token}").as_str())
    {
        return Answer::message(401, "Bad credentials");
    }
    let (path, query) = r.path.split_once('?').unwrap_or((&r.path, ""));
    let params = query_params(query);
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let body: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
    match (r.method.as_str(), segments.as_slice()) {
        ("GET", ["user"]) => Answer::json(200, json!({"login": "mock-user"})),
        ("GET", ["repos", o, n, "issues"]) => {
            let repo = format!("{o}/{n}");
            let state = params.get("state").map(String::as_str).unwrap_or("open");
            let since = params.get("since").and_then(|s| parse_time(s));
            let mut list: Vec<&MockIssue> = s
                .issues
                .iter()
                .filter(|i| i.repo == repo && i.deleted.is_none())
                .filter(|i| state == "all" || i.state == state)
                .filter(|i| since.is_none_or(|t| i.updated >= t))
                .collect();
            let desc = params.get("direction").map(String::as_str) == Some("desc");
            match params.get("sort").map(String::as_str) {
                Some("updated") => list.sort_by_key(|i| (i.updated, i.number)),
                _ => list.sort_by_key(|i| (i.created, i.number)),
            }
            if desc {
                list.reverse();
            }
            let items = list.into_iter().map(issue_json).collect();
            paged(s, items, &params, path, addr, |chunk, _| {
                Value::Array(chunk)
            })
        }
        ("GET", ["repos", o, n, "issues", num]) => {
            let repo = format!("{o}/{n}");
            match find(s, &repo, num) {
                Some(i) => match i.deleted {
                    Some(status) => Answer::message(status, "gone"),
                    None => Answer::json(200, issue_json(i)),
                },
                None => Answer::message(404, "Not Found"),
            }
        }
        ("POST", ["repos", o, n, "issues"]) => {
            let repo = format!("{o}/{n}");
            let Some(title) = body.get("title").and_then(Value::as_str) else {
                return Answer::message(422, "Validation Failed");
            };
            let mut issue = new_issue(s, &repo, title);
            issue.body = body.get("body").and_then(Value::as_str).map(str::to_owned);
            issue.labels = strings(&body["labels"]);
            issue.assignees = strings(&body["assignees"]);
            let v = issue_json(&issue);
            s.issues.push(issue);
            Answer::json(201, v)
        }
        ("PATCH", ["repos", o, n, "issues", num]) => {
            let repo = format!("{o}/{n}");
            s.clock += 1;
            let now = s.clock;
            let Some(i) = num.parse::<u64>().ok().and_then(|num| {
                s.issues
                    .iter_mut()
                    .find(|i| i.repo == repo && i.number == num && i.deleted.is_none())
            }) else {
                return Answer::message(404, "Not Found");
            };
            if let Some(t) = body.get("title").and_then(Value::as_str) {
                i.title = t.to_owned();
            }
            if let Some(b) = body.get("body") {
                i.body = b.as_str().map(str::to_owned);
            }
            if let Some(state) = body.get("state").and_then(Value::as_str) {
                if state == "closed" {
                    i.state_reason = Some(
                        body.get("state_reason")
                            .and_then(Value::as_str)
                            .unwrap_or("completed")
                            .to_owned(),
                    );
                } else if i.state == "closed" {
                    i.state_reason = Some("reopened".into());
                }
                i.state = state.to_owned();
            } else if let Some(reason) = body.get("state_reason").and_then(Value::as_str) {
                i.state_reason = Some(reason.to_owned());
            }
            if body.get("labels").is_some() {
                i.labels = strings(&body["labels"]);
            }
            if body.get("assignees").is_some() {
                i.assignees = strings(&body["assignees"]);
            }
            i.updated = now;
            Answer::json(200, issue_json(i))
        }
        ("POST", ["repos", o, n, "issues", num, "comments"]) => {
            let repo = format!("{o}/{n}");
            if find(s, &repo, num).is_none_or(|i| i.deleted.is_some()) {
                return Answer::message(404, "Not Found");
            }
            let text = body.get("body").and_then(Value::as_str).unwrap_or("");
            let number: u64 = num.parse().unwrap_or(0);
            s.comments.push((repo.clone(), number, text.to_owned()));
            let id = s.comments.len() as u64;
            Answer::json(
                201,
                json!({"id": id, "html_url": format!("https://github.com/{repo}/issues/{number}#issuecomment-{id}")}),
            )
        }
        ("GET", ["search", "issues"]) => {
            let q = params.get("q").cloned().unwrap_or_default();
            let mut list: Vec<&MockIssue> = s
                .issues
                .iter()
                .filter(|i| i.deleted.is_none() && matches_search(i, &q))
                .filter(|i| {
                    !(s.search_lags && i.body.as_deref().is_some_and(|b| b.contains("<!-- taskr:")))
                })
                .collect();
            list.sort_by_key(|i| (i.updated, i.number));
            let items = list.into_iter().map(issue_json).collect();
            paged(
                s,
                items,
                &params,
                path,
                addr,
                |chunk, total| json!({"total_count": total, "incomplete_results": false, "items": chunk}),
            )
        }
        _ => Answer::message(404, "Not Found"),
    }
}

fn find<'a>(s: &'a State, repo: &str, num: &str) -> Option<&'a MockIssue> {
    let num: u64 = num.parse().ok()?;
    s.issues.iter().find(|i| i.repo == repo && i.number == num)
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Search terms: whitespace-separated, `"quoted phrases"` kept whole.
fn terms(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in q.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn matches_search(i: &MockIssue, q: &str) -> bool {
    terms(q).iter().all(|term| {
        if let Some(phrase) = term.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            return i.body.as_deref().unwrap_or("").contains(phrase) || i.title.contains(phrase);
        }
        match term.split_once(':') {
            Some(("repo", repo)) => i.repo == repo,
            Some(("is", "issue")) => !i.is_pr,
            Some(("is", "pr")) => i.is_pr,
            Some(("is", "open")) => i.state == "open",
            Some(("is", "closed")) => i.state == "closed",
            Some(("label", label)) => i.labels.iter().any(|l| l.eq_ignore_ascii_case(label)),
            Some(("updated", since)) => {
                let since = since.trim_start_matches(">=");
                parse_time(since).is_none_or(|t| i.updated >= t)
            }
            Some(("in", _)) => true,
            _ => {
                i.title.contains(term.as_str())
                    || i.body.as_deref().unwrap_or("").contains(term.as_str())
            }
        }
    })
}
