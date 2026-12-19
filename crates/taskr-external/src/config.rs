//! An external's settings, as stored in the project document: [`GithubConfig`], [`JiraConfig`],
//! and [`ExternalConfig`], either.
//!
//! `externals.<name>` is `{kind: "github", config: {…}}` with string values (design §10.1):
//!
//! | key                    | value                                                    |
//! |------------------------|----------------------------------------------------------|
//! | `repo`                 | `owner/name`                                             |
//! | `host`                 | GitHub Enterprise host; absent means `github.com`        |
//! | `api_url`              | the REST API's base URL, when it isn't the usual one     |
//! | `query`                | extra search qualifiers (`label:backend milestone:v2`)   |
//! | `include_closed`       | `true` to also import closed issues                      |
//! | `include_prs`          | `true` to also import pull requests                      |
//! | `status_label:<label>` | the status an open issue with `<label>` gets             |

use std::collections::BTreeMap;

use taskr_model::{External, Project};

use crate::{Error, GITHUB, JIRA, Result, Service};

/// The default host.
pub const GITHUB_COM: &str = "github.com";

const STATUS_LABEL: &str = "status_label:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubConfig {
    pub owner: String,
    pub repo: String,
    /// `github.com`, or a GitHub Enterprise host.
    pub host: String,
    /// Overrides the API base URL derived from `host` (`https://api.github.com`,
    /// `https://<host>/api/v3`): for unusual Enterprise setups, and tests.
    pub api_url: Option<String>,
    /// Extra search qualifiers; when set, issues are listed through the search API.
    pub query: Option<String>,
    pub include_closed: bool,
    pub include_prs: bool,
    /// Label → status id, for open issues. Labels match case-insensitively, as on GitHub.
    pub status_labels: BTreeMap<String, String>,
}

impl GithubConfig {
    /// A config for `owner/name` with everything else at its default.
    pub fn new(repo: &str) -> Result<Self> {
        let (owner, name) = parse_repo(repo)?;
        Ok(Self {
            owner,
            repo: name,
            host: GITHUB_COM.to_owned(),
            api_url: None,
            query: None,
            include_closed: false,
            include_prs: false,
            status_labels: BTreeMap::new(),
        })
    }

    /// `owner/name`.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    /// The REST API's base URL, without a trailing slash.
    pub fn api_base(&self) -> String {
        if let Some(url) = &self.api_url {
            return url.trim_end_matches('/').to_owned();
        }
        if self.host.eq_ignore_ascii_case(GITHUB_COM) {
            "https://api.github.com".to_owned()
        } else {
            format!("https://{}/api/v3", self.host)
        }
    }

    /// Reads the config of external `name` from the project. It must be a GitHub external.
    pub fn of(project: &Project, name: &str) -> Result<Self> {
        let external = project
            .externals
            .get(name)
            .ok_or_else(|| Error::UnknownExternal(name.to_owned()))?;
        if external.kind != GITHUB {
            return Err(Error::Config(format!(
                "external `{name}` is a `{}` external; this taskr only knows `github`",
                external.kind
            )));
        }
        Self::from_map(&external.config)
    }

    pub fn from_map(config: &BTreeMap<String, String>) -> Result<Self> {
        let repo = config
            .get("repo")
            .ok_or_else(|| Error::Config("a github external needs `repo`".into()))?;
        let mut cfg = Self::new(repo)?;
        if let Some(host) = config.get("host").filter(|h| !h.trim().is_empty()) {
            cfg.host = host.trim().to_owned();
        }
        cfg.api_url = config.get("api_url").filter(|u| !u.is_empty()).cloned();
        cfg.query = config
            .get("query")
            .filter(|q| !q.trim().is_empty())
            .cloned();
        cfg.include_closed = config.get("include_closed").is_some_and(|v| v == "true");
        cfg.include_prs = config.get("include_prs").is_some_and(|v| v == "true");
        for (key, status) in config {
            if let Some(label) = key.strip_prefix(STATUS_LABEL) {
                cfg.status_labels.insert(label.to_owned(), status.clone());
            }
        }
        Ok(cfg)
    }

    pub fn to_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::from([("repo".to_owned(), self.full_name())]);
        if !self.host.eq_ignore_ascii_case(GITHUB_COM) {
            map.insert("host".into(), self.host.clone());
        }
        if let Some(url) = &self.api_url {
            map.insert("api_url".into(), url.clone());
        }
        if let Some(q) = &self.query {
            map.insert("query".into(), q.clone());
        }
        if self.include_closed {
            map.insert("include_closed".into(), "true".into());
        }
        if self.include_prs {
            map.insert("include_prs".into(), "true".into());
        }
        for (label, status) in &self.status_labels {
            map.insert(format!("{STATUS_LABEL}{label}"), status.clone());
        }
        map
    }

    pub fn to_external(&self) -> External {
        External {
            kind: GITHUB.to_owned(),
            config: self.to_map(),
        }
    }

    /// Adds `label=status` (split at the last `=`).
    pub fn add_status_label(&mut self, spec: &str) -> Result<()> {
        let (label, status) = spec.rsplit_once('=').ok_or_else(|| {
            Error::Config(format!(
                "invalid --status-label `{spec}`: use `label=status`, e.g. 'in progress=doing'"
            ))
        })?;
        let (label, status) = (label.trim(), status.trim());
        if label.is_empty() || status.is_empty() {
            return Err(Error::Config(format!(
                "invalid --status-label `{spec}`: use `label=status`"
            )));
        }
        self.status_labels
            .insert(label.to_owned(), status.to_owned());
        Ok(())
    }

    /// Checks the config against the project: every status label names a workflow status.
    pub fn validate(&self, project: &Project) -> Result<()> {
        for (label, status) in &self.status_labels {
            if project.status(status).is_none() {
                return Err(Error::Config(format!(
                    "--status-label `{label}={status}`: the workflow has no status `{status}`"
                )));
            }
        }
        Ok(())
    }

    /// The status an open issue carrying `label` gets, if `label` is a status label.
    pub fn status_for_label(&self, label: &str) -> Option<&str> {
        self.status_labels
            .iter()
            .find(|(l, _)| l.eq_ignore_ascii_case(label))
            .map(|(_, s)| s.as_str())
    }

    /// The label that puts an open issue in `status`, if one is configured (the first, by label).
    pub fn label_for_status(&self, status: &str) -> Option<&str> {
        self.status_labels
            .iter()
            .find(|(_, s)| *s == status)
            .map(|(l, _)| l.as_str())
    }

    pub fn is_status_label(&self, label: &str) -> bool {
        self.status_for_label(label).is_some()
    }

    /// What identifies the scope, for the cache: when it changes, cached `since` and ETags no
    /// longer apply.
    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}",
            self.api_base(),
            self.full_name(),
            self.query.as_deref().unwrap_or(""),
            self.include_closed,
            self.include_prs,
            self.status_labels
                .iter()
                .map(|(l, s)| format!("{l}={s}"))
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

// --- Jira ----------------------------------------------------------------------------------------

/// Jira Cloud or Jira Server / Data Center: they page searches differently, and Cloud only takes
/// basic auth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deployment {
    Cloud,
    Server,
}

impl Deployment {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cloud => "cloud",
            Self::Server => "server",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cloud" => Ok(Self::Cloud),
            "server" | "datacenter" | "data-center" | "dc" => Ok(Self::Server),
            other => Err(Error::Config(format!(
                "invalid Jira deployment `{other}`: use cloud or server"
            ))),
        }
    }

    /// What a site's host suggests: `*.atlassian.net` is Cloud.
    pub fn guess(host: &str) -> Self {
        let host = host.to_ascii_lowercase();
        if host.ends_with(".atlassian.net") || host.ends_with(".jira.com") {
            Self::Cloud
        } else {
            Self::Server
        }
    }
}

/// Resolutions that, on an issue in a done-category status, mean it was dropped rather than
/// done: such issues map to the workflow's first `cancelled` status. Matched case-insensitively.
pub const CANCELLED_RESOLUTIONS: [&str; 9] = [
    "won't do",
    "won't fix",
    "wont do",
    "wont fix",
    "duplicate",
    "cannot reproduce",
    "declined",
    "incomplete",
    "obsolete",
];

/// The issue type `publish` creates when the external doesn't name one.
pub const DEFAULT_ISSUE_TYPE: &str = "Task";

const STATUS_MAP: &str = "status:";

/// A Jira external's settings. `externals.<name>` is `{kind: "jira", config: {…}}`:
///
/// | key                     | value                                                         |
/// |-------------------------|---------------------------------------------------------------|
/// | `url`                   | the site, `https://acme.atlassian.net`                        |
/// | `project`               | the Jira project key, `ABC`                                   |
/// | `deployment`            | `cloud` or `server`; absent: guessed from the host            |
/// | `jql`                   | extra JQL, ANDed with the project                             |
/// | `include_closed`        | `true` to also import issues in a done-category status        |
/// | `issue_type`            | what `publish` creates (default `Task`)                       |
/// | `cancelled_resolutions` | comma list replacing [`CANCELLED_RESOLUTIONS`]                |
/// | `status:<Jira status>`  | the local status an issue in that Jira status gets            |
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraConfig {
    /// The site's base URL, without a trailing slash.
    pub url: String,
    pub project: String,
    pub deployment: Deployment,
    pub jql: Option<String>,
    pub include_closed: bool,
    pub issue_type: Option<String>,
    pub cancelled_resolutions: Option<Vec<String>>,
    /// Jira status name → local status id. Names match case-insensitively.
    pub status_map: BTreeMap<String, String>,
}

impl JiraConfig {
    /// A config for project `key` on the site at `url`, everything else at its default.
    pub fn new(url: &str, key: &str) -> Result<Self> {
        let url = url.trim().trim_end_matches('/');
        let url = if url.contains("://") {
            url.to_owned()
        } else {
            format!("https://{url}")
        };
        let host = host_of(&url);
        if host.is_empty() {
            return Err(Error::Config(format!("invalid Jira URL `{url}`")));
        }
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(Error::Config(format!(
                "invalid Jira project key `{key}`: letters, digits and `_`, e.g. ABC"
            )));
        }
        Ok(Self {
            deployment: Deployment::guess(&host),
            url,
            project: key.to_ascii_uppercase(),
            jql: None,
            include_closed: false,
            issue_type: None,
            cancelled_resolutions: None,
            status_map: BTreeMap::new(),
        })
    }

    /// The site's host (for credentials).
    pub fn host(&self) -> String {
        host_of(&self.url)
    }

    pub fn is_cloud(&self) -> bool {
        self.deployment == Deployment::Cloud
    }

    /// `ABC @ acme.atlassian.net`.
    pub fn scope(&self) -> String {
        format!("{} @ {}", self.project, self.host())
    }

    pub fn issue_type(&self) -> &str {
        self.issue_type.as_deref().unwrap_or(DEFAULT_ISSUE_TYPE)
    }

    /// Whether `resolution` means "dropped".
    pub fn is_cancelled_resolution(&self, resolution: &str) -> bool {
        let resolution = resolution.trim().replace('\u{2019}', "'");
        match &self.cancelled_resolutions {
            Some(list) => list.iter().any(|r| r.eq_ignore_ascii_case(&resolution)),
            None => CANCELLED_RESOLUTIONS
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&resolution)),
        }
    }

    pub fn from_map(config: &BTreeMap<String, String>) -> Result<Self> {
        let url = config
            .get("url")
            .ok_or_else(|| Error::Config("a jira external needs `url`".into()))?;
        let project = config
            .get("project")
            .ok_or_else(|| Error::Config("a jira external needs `project`".into()))?;
        let mut cfg = Self::new(url, project)?;
        if let Some(d) = config.get("deployment").filter(|d| !d.trim().is_empty()) {
            cfg.deployment = Deployment::parse(d)?;
        }
        cfg.jql = config.get("jql").filter(|q| !q.trim().is_empty()).cloned();
        cfg.include_closed = config.get("include_closed").is_some_and(|v| v == "true");
        cfg.issue_type = config
            .get("issue_type")
            .filter(|t| !t.trim().is_empty())
            .cloned();
        cfg.cancelled_resolutions = config.get("cancelled_resolutions").map(|list| {
            list.split(',')
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_owned)
                .collect()
        });
        for (key, status) in config {
            if let Some(name) = key.strip_prefix(STATUS_MAP) {
                cfg.status_map.insert(name.to_owned(), status.clone());
            }
        }
        Ok(cfg)
    }

    pub fn to_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::from([
            ("url".to_owned(), self.url.clone()),
            ("project".to_owned(), self.project.clone()),
        ]);
        if self.deployment != Deployment::guess(&self.host()) {
            map.insert("deployment".into(), self.deployment.name().into());
        }
        if let Some(q) = &self.jql {
            map.insert("jql".into(), q.clone());
        }
        if self.include_closed {
            map.insert("include_closed".into(), "true".into());
        }
        if let Some(t) = &self.issue_type {
            map.insert("issue_type".into(), t.clone());
        }
        if let Some(list) = &self.cancelled_resolutions {
            map.insert("cancelled_resolutions".into(), list.join(","));
        }
        for (name, status) in &self.status_map {
            map.insert(format!("{STATUS_MAP}{name}"), status.clone());
        }
        map
    }

    pub fn to_external(&self) -> External {
        External {
            kind: JIRA.to_owned(),
            config: self.to_map(),
        }
    }

    /// Adds `Jira status=local status` (split at the last `=`).
    pub fn add_status(&mut self, spec: &str) -> Result<()> {
        let (name, status) = spec.rsplit_once('=').ok_or_else(|| {
            Error::Config(format!(
                "invalid --status-map `{spec}`: use 'Jira status=status', e.g. 'In Review=review'"
            ))
        })?;
        let (name, status) = (name.trim(), status.trim());
        if name.is_empty() || status.is_empty() {
            return Err(Error::Config(format!(
                "invalid --status-map `{spec}`: use 'Jira status=status'"
            )));
        }
        self.status_map.insert(name.to_owned(), status.to_owned());
        Ok(())
    }

    pub fn validate(&self, project: &Project) -> Result<()> {
        for (name, status) in &self.status_map {
            if project.status(status).is_none() {
                return Err(Error::Config(format!(
                    "--status-map `{name}={status}`: the workflow has no status `{status}`"
                )));
            }
        }
        Ok(())
    }

    /// The local status for an issue in Jira status `name`, if mapped.
    pub fn status_for(&self, name: &str) -> Option<&str> {
        self.status_map
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, s)| s.as_str())
    }

    /// The Jira statuses mapped to local `status`.
    pub fn jira_statuses_for<'a>(&'a self, status: &'a str) -> impl Iterator<Item = &'a str> {
        self.status_map
            .iter()
            .filter(move |(_, s)| *s == status)
            .map(|(n, _)| n.as_str())
    }

    /// An issue key `ABC-123`, or a bare `123` meaning this project's.
    pub fn parse_key(&self, input: &str) -> Result<String> {
        let input = input.trim();
        let invalid = || {
            Error::Invalid(format!(
                "invalid Jira issue `{input}`: use {}-123",
                self.project
            ))
        };
        let (project, number) = match input.rsplit_once('-') {
            Some((p, n)) => (p.to_ascii_uppercase(), n),
            None => (self.project.clone(), input),
        };
        let number: u64 = number.parse().map_err(|_| invalid())?;
        if project != self.project {
            return Err(Error::Invalid(format!(
                "this external mirrors Jira project {}, not {project}",
                self.project
            )));
        }
        Ok(format!("{project}-{number}"))
    }

    pub fn fingerprint(&self) -> String {
        format!(
            "jira|{}|{}|{}|{}|{}|{}|{}",
            self.url,
            self.project,
            self.deployment.name(),
            self.jql.as_deref().unwrap_or(""),
            self.include_closed,
            self.cancelled_resolutions
                .as_ref()
                .map(|l| l.join(","))
                .unwrap_or_default(),
            self.status_map
                .iter()
                .map(|(l, s)| format!("{l}={s}"))
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

/// The host of a URL: `https://acme.atlassian.net/jira` → `acme.atlassian.net`.
fn host_of(url: &str) -> String {
    url.split_once("://")
        .map_or(url, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

// --- Either --------------------------------------------------------------------------------------

/// An external's settings, whatever its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalConfig {
    Github(GithubConfig),
    Jira(JiraConfig),
}

impl ExternalConfig {
    /// Reads the config of external `name` from the project.
    pub fn of(project: &Project, name: &str) -> Result<Self> {
        let external = project
            .externals
            .get(name)
            .ok_or_else(|| Error::UnknownExternal(name.to_owned()))?;
        Self::from_external(name, external)
    }

    pub fn from_external(name: &str, external: &External) -> Result<Self> {
        match Service::of_kind(&external.kind) {
            Some(Service::Github) => GithubConfig::from_map(&external.config).map(Self::Github),
            Some(Service::Jira) => JiraConfig::from_map(&external.config).map(Self::Jira),
            None => Err(Error::Config(format!(
                "external `{name}` is a `{}` external; this taskr knows `github` and `jira`",
                external.kind
            ))),
        }
    }

    pub fn service(&self) -> Service {
        match self {
            Self::Github(_) => Service::Github,
            Self::Jira(_) => Service::Jira,
        }
    }

    /// What it mirrors, for people: `owner/name`, or `ABC @ acme.atlassian.net`.
    pub fn scope(&self) -> String {
        match self {
            Self::Github(c) => c.full_name(),
            Self::Jira(c) => c.scope(),
        }
    }

    /// The host its credentials are for.
    pub fn host(&self) -> String {
        match self {
            Self::Github(c) => c.host.clone(),
            Self::Jira(c) => c.host(),
        }
    }

    pub fn fingerprint(&self) -> String {
        match self {
            Self::Github(c) => c.fingerprint(),
            Self::Jira(c) => c.fingerprint(),
        }
    }

    pub fn include_closed(&self) -> bool {
        match self {
            Self::Github(c) => c.include_closed,
            Self::Jira(c) => c.include_closed,
        }
    }

    pub fn to_external(&self) -> External {
        match self {
            Self::Github(c) => c.to_external(),
            Self::Jira(c) => c.to_external(),
        }
    }

    pub fn validate(&self, project: &Project) -> Result<()> {
        match self {
            Self::Github(c) => c.validate(project),
            Self::Jira(c) => c.validate(project),
        }
    }
}

/// `owner/name` → (`owner`, `name`).
pub fn parse_repo(repo: &str) -> Result<(String, String)> {
    let invalid = || Error::Config(format!("invalid repo `{repo}`: use owner/name"));
    let (owner, name) = repo.trim().split_once('/').ok_or_else(invalid)?;
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !ok(owner) || !ok(name) {
        return Err(invalid());
    }
    Ok((owner.to_owned(), name.to_owned()))
}

/// An issue reference: `owner/name#123` (or `#123`, meaning `default_repo`).
pub fn parse_issue_ref(input: &str, default_repo: Option<&str>) -> Result<(String, String, u64)> {
    let invalid = || Error::Invalid(format!("invalid issue `{input}`: use owner/name#123"));
    let (repo, number) = input.trim().rsplit_once('#').ok_or_else(invalid)?;
    let number: u64 = number.parse().map_err(|_| invalid())?;
    let repo = if repo.is_empty() {
        default_repo.ok_or_else(invalid)?
    } else {
        repo
    };
    let (owner, name) = parse_repo(repo).map_err(|_| invalid())?;
    Ok((owner, name, number))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_the_document_map() {
        let mut cfg = GithubConfig::new("o/r").unwrap();
        cfg.host = "ghe.example.com".into();
        cfg.query = Some("label:backend".into());
        cfg.include_closed = true;
        cfg.add_status_label("in progress=doing").unwrap();
        cfg.add_status_label("a=b=review").unwrap();
        assert_eq!(cfg.status_labels["a=b"], "review");
        assert_eq!(GithubConfig::from_map(&cfg.to_map()).unwrap(), cfg);
        assert_eq!(cfg.api_base(), "https://ghe.example.com/api/v3");
        assert_eq!(
            GithubConfig::new("o/r").unwrap().api_base(),
            "https://api.github.com"
        );
        assert_eq!(cfg.status_for_label("In Progress"), Some("doing"));
        assert_eq!(cfg.label_for_status("doing"), Some("in progress"));
    }

    #[test]
    fn parses_repos_and_issue_refs() {
        assert!(parse_repo("nope").is_err());
        assert!(parse_repo("a/b/c").is_err());
        assert_eq!(
            parse_issue_ref("o/r#12", None).unwrap(),
            ("o".into(), "r".into(), 12)
        );
        assert_eq!(
            parse_issue_ref("#7", Some("o/r")).unwrap(),
            ("o".into(), "r".into(), 7)
        );
        assert!(parse_issue_ref("o/r#x", None).is_err());
    }

    #[test]
    fn jira_configs_round_trip() {
        let mut cfg = JiraConfig::new("acme.atlassian.net/", "abc").unwrap();
        assert_eq!(cfg.url, "https://acme.atlassian.net");
        assert_eq!(cfg.project, "ABC");
        assert!(cfg.is_cloud());
        cfg.jql = Some("labels = backend".into());
        cfg.include_closed = true;
        cfg.issue_type = Some("Bug".into());
        cfg.cancelled_resolutions = Some(vec!["Nope".into()]);
        cfg.add_status("In Review=review").unwrap();
        assert_eq!(JiraConfig::from_map(&cfg.to_map()).unwrap(), cfg);
        assert_eq!(cfg.status_for("in review"), Some("review"));
        assert!(cfg.is_cancelled_resolution("nope"));
        assert!(!cfg.is_cancelled_resolution("Duplicate"));

        let server = JiraConfig::new("https://jira.corp.example:8443/jira", "OPS").unwrap();
        assert_eq!(server.deployment, Deployment::Server);
        assert_eq!(server.host(), "jira.corp.example");
        assert!(server.is_cancelled_resolution("Won\u{2019}t Do"));
        assert!(JiraConfig::new("x", "A-B").is_err());

        assert_eq!(server.parse_key("ops-12").unwrap(), "OPS-12");
        assert_eq!(server.parse_key("12").unwrap(), "OPS-12");
        assert!(server.parse_key("ABC-12").is_err());
        assert!(server.parse_key("OPS-x").is_err());
    }
}
