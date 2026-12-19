//! One external, whatever its service: [`Tracker`] reads items for [`crate::pull`] and plans and
//! makes the explicit writes for the CLI, dispatching to [`crate::github`] and
//! [`crate::write`] (GitHub) or [`crate::jira`].
//!
//! Only [`Tracker::push`], [`Tracker::publish`] and [`Tracker::comment`] write.

use std::cell::OnceCell;

use serde_json::Value;
use taskr_model::{DocUrl, Project, StatusCategory, Task};

use crate::config::{ExternalConfig, parse_issue_ref};
use crate::github::{self, ListOptions};
use crate::http::{Auth, Client, Fetched};
use crate::item::{Item, Raw};
use crate::mirror::Field;
use crate::pull::key_number;
use crate::write::{self, PlannedChange};
use crate::{Error, Result, Service, auth, jira};

/// What a listing found.
#[derive(Debug)]
pub struct Listing {
    /// What its ETag is cached under (the first page's URL).
    pub cache_key: String,
    /// `NotModified` only for a conditional listing that didn't change.
    pub items: Fetched<Vec<Item>>,
    /// The ETag to send next time.
    pub etag: Option<String>,
}

/// A configured external and a client for its API.
#[derive(Debug)]
pub struct Tracker<'a> {
    pub cfg: ExternalConfig,
    pub client: &'a Client,
    /// Jira: the user's time zone, which JQL dates are read in (`None`: unknown).
    time_zone: OnceCell<Option<jiff::tz::TimeZone>>,
}

/// The credentials for `cfg`'s service, found as design §10.1 says. `env` looks up environment
/// variables (a relayed client's first).
pub fn connect(cfg: &ExternalConfig, env: impl Fn(&str) -> Option<String>) -> Result<Client> {
    match cfg {
        ExternalConfig::Github(c) => {
            let token = auth::find_token(&c.host, &env)?;
            Ok(Client::new(&c.api_base(), token))
        }
        ExternalConfig::Jira(c) => {
            let sources = auth::JiraSources::home(&env);
            let auth: Auth = auth::find_jira_auth(&c.host(), c.is_cloud(), &env, &sources)?;
            Ok(Client::jira(&c.url, auth))
        }
    }
}

impl<'a> Tracker<'a> {
    pub fn new(cfg: ExternalConfig, client: &'a Client) -> Self {
        Self {
            cfg,
            client,
            time_zone: OnceCell::new(),
        }
    }

    pub fn service(&self) -> Service {
        self.cfg.service()
    }

    pub fn scope(&self) -> String {
        self.cfg.scope()
    }

    /// Lists the scope: everything in it (`since` = `None`), or every item, whatever its state,
    /// updated at or after `since` (RFC 3339). GitHub listings are conditional on `etag`.
    pub fn list(
        &self,
        project: &Project,
        since: Option<&str>,
        etag: Option<&str>,
    ) -> Result<Listing> {
        match &self.cfg {
            ExternalConfig::Github(cfg) => {
                let opts = ListOptions {
                    since: since.map(str::to_owned),
                    all_states: since.is_some(),
                };
                let path = github::list_path(cfg, &opts);
                let cache_key = self.client.url(&path);
                Ok(match github::list_issues(self.client, &path, etag)? {
                    Fetched::NotModified => Listing {
                        cache_key,
                        items: Fetched::NotModified,
                        etag: None,
                    },
                    Fetched::Fresh { value, .. } => Listing {
                        cache_key,
                        etag: value.etag,
                        items: Fetched::Fresh {
                            value: value
                                .items
                                .iter()
                                .map(|i| github::item(i, cfg, project))
                                .collect(),
                            etag: None,
                        },
                    },
                })
            }
            ExternalConfig::Jira(cfg) => {
                let since = since.and_then(|s| self.jql_since(s));
                let jql = jira::scope_jql(cfg, since.is_some(), since.as_deref());
                let issues = jira::search(self.client, cfg, &jql, false, None)?;
                Ok(Listing {
                    cache_key: format!("jira:{jql}"),
                    items: Fetched::Fresh {
                        value: issues.iter().map(|i| jira::item(i, cfg, project)).collect(),
                        etag: None,
                    },
                    etag: None,
                })
            }
        }
    }

    /// What the listing for `since` caches its ETag under, if the service does conditional
    /// listings (GitHub).
    pub fn list_cache_key(&self, since: Option<&str>) -> Option<String> {
        match &self.cfg {
            ExternalConfig::Github(cfg) => {
                let opts = ListOptions {
                    since: since.map(str::to_owned),
                    all_states: since.is_some(),
                };
                Some(self.client.url(&github::list_path(cfg, &opts)))
            }
            ExternalConfig::Jira(_) => None,
        }
    }

    /// `since` as a JQL date in the user's time zone. Unknown zone: UTC, 14 hours earlier, so the
    /// listing covers every offset (re-listing unchanged issues costs nothing locally).
    fn jql_since(&self, since: &str) -> Option<String> {
        let tz = self.time_zone.get_or_init(|| {
            jira::time_zone(self.client).unwrap_or_else(|e| {
                tracing::debug!(error = %e, "can't read the Jira user's time zone");
                None
            })
        });
        match tz {
            Some(tz) => jira::jql_time(since, tz),
            None => {
                let t: jiff::Timestamp = since.parse().ok()?;
                let earlier = t.checked_sub(jiff::SignedDuration::from_hours(14)).ok()?;
                jira::jql_time(&earlier.to_string(), &jiff::tz::TimeZone::UTC)
            }
        }
    }

    /// Where a single item's ETag is cached.
    pub fn item_cache_key(&self, key: &str, id: &str) -> String {
        match &self.cfg {
            ExternalConfig::Github(cfg) => {
                let number = key_number(key).unwrap_or(0);
                self.client.url(&github::issue_path(cfg, number))
            }
            ExternalConfig::Jira(_) => format!("jira:issue:{id}"),
        }
    }

    /// One item, by its link's `key` (GitHub) or `id` (Jira, whose keys change when an issue
    /// moves); conditional on `etag` where the service supports it.
    pub fn get(
        &self,
        project: &Project,
        key: &str,
        id: &str,
        etag: Option<&str>,
    ) -> Result<Fetched<Item>> {
        match &self.cfg {
            ExternalConfig::Github(cfg) => {
                let number = key_number(key)
                    .ok_or_else(|| Error::Invalid(format!("`{key}` is not a GitHub issue key")))?;
                Ok(match github::get_issue(self.client, cfg, number, etag)? {
                    Fetched::NotModified => Fetched::NotModified,
                    Fetched::Fresh { value, etag } => Fetched::Fresh {
                        value: github::item(&value, cfg, project),
                        etag,
                    },
                })
            }
            ExternalConfig::Jira(cfg) => {
                let which = if id.is_empty() { key } else { id };
                let issue = jira::fetch_issue(self.client, which)?;
                Ok(Fetched::Fresh {
                    value: jira::item(&issue, cfg, project),
                    etag: None,
                })
            }
        }
    }

    /// One item, unconditionally.
    pub fn fetch(&self, project: &Project, key: &str, id: &str) -> Result<Item> {
        match self.get(project, key, id, None)? {
            Fetched::Fresh { value, .. } => Ok(value),
            Fetched::NotModified => Err(Error::Decode {
                service: self.service(),
                what: key.to_owned(),
                message: "304 without a conditional request".into(),
            }),
        }
    }

    /// The canonical key of an issue reference: `owner/name#123` or `#123` (GitHub, which must
    /// be the external's repository), `ABC-123` or `123` (Jira).
    pub fn parse_ref(&self, input: &str) -> Result<String> {
        match &self.cfg {
            ExternalConfig::Github(cfg) => {
                let (owner, repo, number) = parse_issue_ref(input, Some(&cfg.full_name()))?;
                if !owner.eq_ignore_ascii_case(&cfg.owner) || !repo.eq_ignore_ascii_case(&cfg.repo)
                {
                    return Err(Error::Invalid(format!(
                        "this external mirrors {}, not {owner}/{repo}",
                        cfg.full_name()
                    )));
                }
                Ok(format!("{}#{number}", cfg.full_name()))
            }
            ExternalConfig::Jira(cfg) => cfg.parse_key(input),
        }
    }

    /// The fields `push` can send by default.
    pub fn pushable(&self) -> Vec<Field> {
        Field::ALL
            .into_iter()
            .filter(|f| f.pushable(self.service()))
            .collect()
    }

    /// Plans pushing `fields` of `task` to `item` (reads only).
    pub fn plan_push(
        &self,
        project: &Project,
        task: &Task,
        item: &Item,
        fields: &[Field],
    ) -> Result<PushPlan> {
        match (&self.cfg, &item.raw) {
            (ExternalConfig::Github(cfg), Raw::Github(issue)) => {
                let plan = write::plan_push(task, project, cfg, issue, fields);
                Ok(PushPlan {
                    key: plan.key.clone(),
                    changes: plan.changes.clone(),
                    skipped: plan.skipped.clone(),
                    request: if plan.patch.is_empty() {
                        Value::Null
                    } else {
                        Value::Object(plan.patch.clone())
                    },
                    inner: PushInner::Github(plan),
                })
            }
            (ExternalConfig::Jira(cfg), Raw::Jira(issue)) => {
                let plan = jira::plan_push(self.client, cfg, project, task, issue, fields)?;
                Ok(PushPlan {
                    key: plan.key.clone(),
                    changes: plan.changes.clone(),
                    skipped: plan.skipped.clone(),
                    request: if plan.is_empty() {
                        Value::Null
                    } else {
                        plan.request()
                    },
                    inner: PushInner::Jira(plan),
                })
            }
            _ => Err(mismatch()),
        }
    }

    /// **Writes.** Sends the plan; returns the item as the service now has it.
    pub fn push(&self, project: &Project, plan: &PushPlan) -> Result<Item> {
        match (&self.cfg, &plan.inner) {
            (ExternalConfig::Github(cfg), PushInner::Github(p)) => Ok(github::item(
                &write::push(self.client, cfg, p)?,
                cfg,
                project,
            )),
            (ExternalConfig::Jira(cfg), PushInner::Jira(p)) => {
                Ok(jira::item(&jira::push(self.client, p)?, cfg, project))
            }
            _ => Err(mismatch()),
        }
    }

    /// Plans publishing task `url` (reads only: looks for an item already published from it).
    pub fn plan_publish(
        &self,
        project: &Project,
        url: DocUrl,
        task: &Task,
        labels: bool,
    ) -> Result<PublishPlan> {
        match &self.cfg {
            ExternalConfig::Github(cfg) => {
                let plan = write::plan_publish(self.client, cfg, project, url, task, labels)?;
                Ok(PublishPlan {
                    existing: plan
                        .existing
                        .as_ref()
                        .map(|i| github::item(i, cfg, project)),
                    request: plan.create.clone(),
                    then: plan.close.map(|reason| format!("closed as {reason}")),
                    inner: PublishInner::Github(plan),
                })
            }
            ExternalConfig::Jira(cfg) => {
                let plan = jira::plan_publish(self.client, cfg, project, url, task, labels)?;
                let then = plan.then_status.as_ref().map(|s| {
                    let category = project.status(s).map(|s| s.category);
                    match category {
                        Some(StatusCategory::Cancelled) => {
                            format!("moved to a status for `{s}` (resolution: won't do)")
                        }
                        _ => format!("moved to a status for `{s}`"),
                    }
                });
                Ok(PublishPlan {
                    existing: plan.existing.as_ref().map(|i| jira::item(i, cfg, project)),
                    request: plan.create.clone(),
                    then,
                    inner: PublishInner::Jira(plan),
                })
            }
        }
    }

    /// **Writes.** Creates the item (unless the plan found one); returns it and, when a step
    /// after creating it couldn't be done, why.
    pub fn publish(&self, project: &Project, plan: &PublishPlan) -> Result<(Item, Option<String>)> {
        match (&self.cfg, &plan.inner) {
            (ExternalConfig::Github(cfg), PublishInner::Github(p)) => Ok((
                github::item(&write::publish(self.client, cfg, p)?, cfg, project),
                None,
            )),
            (ExternalConfig::Jira(cfg), PublishInner::Jira(p)) => {
                let (issue, note) = jira::publish(self.client, cfg, project, p)?;
                Ok((jira::item(&issue, cfg, project), note))
            }
            _ => Err(mismatch()),
        }
    }

    /// **Writes.** Comments on the item `key`; returns the comment's URL.
    pub fn comment(&self, key: &str, text: &str) -> Result<String> {
        match &self.cfg {
            ExternalConfig::Github(cfg) => {
                let number = key_number(key)
                    .ok_or_else(|| Error::Invalid(format!("`{key}` is not a GitHub issue key")))?;
                write::comment(self.client, cfg, number, text)
            }
            ExternalConfig::Jira(cfg) => jira::comment(self.client, cfg, key, text),
        }
    }
}

fn mismatch() -> Error {
    Error::Invalid("the item came from another kind of external".into())
}

/// What `push` would send, whatever the service.
#[derive(Debug, Clone)]
pub struct PushPlan {
    pub key: String,
    /// Each field sent: from (the item's value) → to (the local value).
    pub changes: Vec<PlannedChange>,
    /// Fields asked for that can't be sent, and why.
    pub skipped: Vec<PlannedChange>,
    /// The request(s), for showing; `null` when there is nothing to send.
    pub request: Value,
    inner: PushInner,
}

impl PushPlan {
    pub fn is_empty(&self) -> bool {
        self.request.is_null()
    }
}

#[derive(Debug, Clone)]
enum PushInner {
    Github(write::PushPlan),
    Jira(jira::PushPlan),
}

/// What `publish` would do, whatever the service.
#[derive(Debug, Clone)]
pub struct PublishPlan {
    /// An item already published from the task: it is linked instead.
    pub existing: Option<Item>,
    /// The create request otherwise.
    pub request: Value,
    /// What happens after creating it, for showing (`closed as completed`).
    pub then: Option<String>,
    inner: PublishInner,
}

#[derive(Debug, Clone)]
enum PublishInner {
    Github(write::PublishPlan),
    Jira(jira::PublishPlan),
}
