//! A GitHub external's settings, as stored in the project document.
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

use crate::{Error, GITHUB, Result};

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
}
