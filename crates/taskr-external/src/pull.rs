//! `taskr external sync`: pull one external into the local store (design §10.2). Reads GitHub
//! only: every request this module makes is a `GET`.
//!
//! 1. List the issues in scope (`GET /repos/{o}/{r}/issues`, or `/search/issues` for a `query`).
//!    An *incremental* pull asks only for issues updated since the newest one pulled before
//!    (`since=`, conditional on the last answer's ETag, so an unchanged repo costs one free 304),
//!    in every state, so linked issues being closed are seen. A *full* pull (the first on this
//!    machine, then once a day, or `--full`) lists the whole scope.
//! 2. A new issue becomes a task at its derived URL ([`crate::derive`]), linked.
//! 3. A known issue is merged field by field against the link's base ([`crate::mirror::merge`]).
//! 4. On a full pull, linked tasks whose issue wasn't listed are checked one by one: deleted
//!    (404/410) → `detached`; open but outside the scope → `detached`, unless the link was made on
//!    purpose (`publish`/`link`); closed → merged (the task moves to done or cancelled).
//!
//! Pull requests are skipped unless the external includes them; closed issues are imported only
//! with `include_closed`, but always update tasks already linked to them.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Serialize;
use taskr_model::{DocUrl, ExternalLink, ExternalState, Project, Task, Timestamp};
use taskr_sync::Repo;

use crate::cache::{self, PullCache};
use crate::config::GithubConfig;
use crate::github::{self, Issue, ListOptions, map_issue};
use crate::http::{Client, Fetched};
use crate::mirror::{self, Field};
use crate::{Error, Result, derive};

/// How often an incremental pull is replaced by a full one.
pub const FULL_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// How far before the newest issue already pulled an incremental listing starts. GitHub's issue
/// listing is eventually consistent: an issue updated a few seconds before a request can be
/// missing from it while a later one is present, and a `since=` cursor at the newest issue seen
/// would then skip it until the next full pull. Re-listing the overlap is cheap: an issue that
/// hasn't changed since its base merges to nothing.
pub const SINCE_OVERLAP: Duration = Duration::from_secs(10 * 60);

/// The `since=` to ask for: [`SINCE_OVERLAP`] before `cursor`, the newest `updated_at` pulled.
fn listing_since(cursor: &str) -> String {
    match cursor.parse::<jiff::Timestamp>() {
        Ok(t) => t
            .checked_sub(jiff::SignedDuration::try_from(SINCE_OVERLAP).unwrap_or_default())
            .map_or_else(|_| cursor.to_owned(), |t| t.to_string()),
        Err(_) => cursor.to_owned(),
    }
}

#[derive(Debug, Clone)]
pub struct PullOptions {
    /// Pull the whole scope, and check linked issues that weren't listed.
    pub full: bool,
    /// The time recorded as `synced_at` (and for history entries).
    pub now: Timestamp,
}

/// What a pull did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PullReport {
    pub external: String,
    pub repo: String,
    pub full: bool,
    /// The listing hadn't changed since the last pull (a 304).
    pub not_modified: bool,
    pub created: usize,
    pub updated: usize,
    pub detached: usize,
    pub unchanged: usize,
    /// Pull requests, and closed issues not imported.
    pub skipped: usize,
    /// Each task created, updated or detached.
    pub tasks: Vec<TaskChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskChange {
    pub url: String,
    pub key: String,
    /// `created`, `updated` or `detached`.
    pub action: &'static str,
    /// The fields that changed locally (`updated`).
    pub fields: Vec<String>,
    /// Fields whose local edits were overwritten by an upstream change.
    pub overwrote: Vec<String>,
}

/// A task linked to the external.
#[derive(Debug, Clone)]
struct Linked {
    url: DocUrl,
    key: Option<String>,
    state: ExternalState,
    explicit: bool,
}

/// The project's tasks linked to `external`, by issue node id.
fn index(repo: &Repo, project: &Project, external: &str) -> Result<BTreeMap<String, Linked>> {
    let mut index = BTreeMap::new();
    for &url in project.tasks.keys() {
        let Some(task) = repo.get::<Task>(url)? else {
            continue;
        };
        if let Some(link) = task.external.get(external)
            && let Some(id) = &link.id
        {
            index.entry(id.clone()).or_insert(Linked {
                url,
                key: link.key.clone(),
                state: link.state,
                explicit: link.explicit,
            });
        }
    }
    Ok(index)
}

/// The issue number in a key `owner/name#123`.
pub fn key_number(key: &str) -> Option<u64> {
    key.rsplit_once('#')?.1.parse().ok()
}

/// Pulls external `name` of `project` into `repo`.
pub fn sync(
    repo: &Repo,
    project_url: DocUrl,
    name: &str,
    client: &Client,
    opts: &PullOptions,
) -> Result<PullReport> {
    let project = repo
        .get::<Project>(project_url)?
        .ok_or(taskr_sync::Error::NotFound(project_url))?;
    let cfg = GithubConfig::of(&project, name)?;
    let cache_path = cache::path(repo.dir(), project_url, name);
    let mut cache = PullCache::load(&cache_path, &cfg.fingerprint());
    let stale = cache
        .last_full
        .is_none_or(|t| opts.now.as_millis() - t > FULL_EVERY.as_millis() as i64);
    let full = opts.full || cache.since.is_none() || stale;

    let mut puller = Puller {
        repo,
        project_url,
        project: &project,
        cfg: &cfg,
        name,
        now: opts.now,
        by: crate::actor(name),
        index: index(repo, &project, name)?,
        report: PullReport {
            external: name.to_owned(),
            repo: cfg.full_name(),
            full,
            ..PullReport::default()
        },
    };

    let list = if full {
        ListOptions::default()
    } else {
        ListOptions {
            since: cache.since.as_deref().map(listing_since),
            all_states: true,
        }
    };
    let path = github::list_path(&cfg, &list);
    let list_url = client.url(&path);
    // A full listing is never conditional: it must say which linked issues are missing.
    let etag = if full {
        None
    } else {
        cache.etags.get(&list_url).map(String::as_str)
    };
    let mut seen = BTreeSet::new();
    let mut newest: Option<(Timestamp, String)> = cache
        .since
        .as_ref()
        .and_then(|s| github::parse_time(s).map(|t| (t, s.clone())));
    let mut etags = BTreeMap::new();
    match github::list_issues(client, &path, etag)? {
        Fetched::NotModified => puller.report.not_modified = true,
        Fetched::Fresh { value, .. } => {
            for issue in &value.items {
                seen.insert(issue.node_id.clone());
                if newest.as_ref().is_none_or(|(t, _)| issue.updated() > *t) {
                    newest = Some((issue.updated(), issue.updated_at.clone()));
                }
                puller.listed(issue)?;
            }
            if let Some(etag) = value.etag {
                etags.insert(list_url, etag);
            }
        }
    }

    if full {
        let missing: Vec<(String, Linked)> = puller
            .index
            .iter()
            .filter(|(id, l)| l.state == ExternalState::Linked && !seen.contains(*id))
            .map(|(id, l)| (id.clone(), l.clone()))
            .collect();
        for (node_id, linked) in missing {
            let Some(number) = linked.key.as_deref().and_then(key_number) else {
                continue;
            };
            let issue_url = client.url(&github::issue_path(&cfg, number));
            let etag = cache.etags.get(&issue_url).map(String::as_str);
            match github::get_issue(client, &cfg, number, etag) {
                Err(Error::NotFound(_) | Error::Gone(_)) => puller.detach(&linked)?,
                Err(e) => return Err(e),
                Ok(Fetched::NotModified) => puller.report.unchanged += 1,
                Ok(Fetched::Fresh { value: issue, etag }) => {
                    if issue.node_id != node_id
                        || (issue.is_open() && !linked.explicit)
                        || (issue.is_pull_request() && !cfg.include_prs && !linked.explicit)
                    {
                        // Another item now, or it left the scope.
                        puller.detach(&linked)?;
                    } else {
                        puller.update(linked.url, &issue)?;
                        if let Some(etag) = etag {
                            etags.insert(issue_url, etag);
                        }
                    }
                }
            }
        }
    }

    // Only now that everything was applied: answers we hold ETags for were all used.
    if let Some((_, since)) = newest {
        cache.since = Some(since);
    }
    if full {
        cache.last_full = Some(opts.now.as_millis());
    }
    cache.etags.extend(etags);
    cache.save(&cache_path)?;
    Ok(puller.report)
}

struct Puller<'a> {
    repo: &'a Repo,
    project_url: DocUrl,
    project: &'a Project,
    cfg: &'a GithubConfig,
    name: &'a str,
    now: Timestamp,
    by: String,
    index: BTreeMap<String, Linked>,
    report: PullReport,
}

impl Puller<'_> {
    /// An issue from the listing.
    fn listed(&mut self, issue: &Issue) -> Result<()> {
        if issue.is_pull_request() && !self.cfg.include_prs {
            self.report.skipped += 1;
            return Ok(());
        }
        match self.index.get(&issue.node_id).cloned() {
            Some(linked) if linked.state == ExternalState::Linked => self.update(linked.url, issue),
            // Detached (or an old pending link): no longer mirrored.
            Some(_) => {
                self.report.unchanged += 1;
                Ok(())
            }
            None if !issue.is_open() && !self.cfg.include_closed => {
                self.report.skipped += 1;
                Ok(())
            }
            None => self.import(issue),
        }
    }

    /// A new issue: its task at the derived URL.
    fn import(&mut self, issue: &Issue) -> Result<()> {
        let url = derive::task_url(self.project_url, self.name, &issue.node_id);
        if self.repo.contains(url)? {
            // Imported before (here or by a peer) but not in the project's index.
            self.add_to_project(url, issue)?;
            return self.update(url, issue);
        }
        let values = map_issue(issue, self.cfg, self.project);
        let created = issue.created();
        // Only the issue, the project and the config decide this content: see `derive`.
        let mut task = Task::new(self.project_url, &values.title, &values.status, created);
        task.set_description(&values.description);
        task.set_tags(values.tags.iter().map(String::as_str))?;
        task.assignee = values.assignee.clone();
        task.deadline = values.deadline;
        let mut link = ExternalLink::linked(
            issue.key(self.cfg),
            issue.node_id.clone(),
            Some(issue.html_url.clone()),
        );
        link.base = values.to_base();
        link.synced_at = Some(issue.updated());
        task.external.insert(self.name.to_owned(), link);
        let doc = derive::initial_doc(url, &task, created.as_millis().div_euclid(1000))?;
        match self.repo.create_with(url, doc) {
            Ok(()) => {}
            Err(taskr_sync::Error::Exists(_)) => {
                self.add_to_project(url, issue)?;
                return self.update(url, issue);
            }
            Err(e) => return Err(e.into()),
        }
        self.add_to_project(url, issue)?;
        let now = self.now;
        let name = self.name;
        self.repo.edit::<Task, _>(url, |t| {
            if let Some(link) = t.external.get_mut(name) {
                link.synced_at = Some(now);
            }
            Ok(())
        })?;
        self.index.insert(
            issue.node_id.clone(),
            Linked {
                url,
                key: Some(issue.key(self.cfg)),
                state: ExternalState::Linked,
                explicit: false,
            },
        );
        self.report.created += 1;
        self.report.tasks.push(TaskChange {
            url: url.to_string(),
            key: issue.key(self.cfg),
            action: "created",
            fields: Vec::new(),
            overwrote: Vec::new(),
        });
        Ok(())
    }

    fn add_to_project(&self, url: DocUrl, issue: &Issue) -> Result<()> {
        // The issue's creation time, so concurrent imports write the same entry.
        let at = issue.created();
        self.repo.edit::<Project, _>(self.project_url, |p| {
            p.add_task(url, at);
            Ok(())
        })?;
        Ok(())
    }

    /// A known issue: merge it into its task.
    fn update(&mut self, url: DocUrl, issue: &Issue) -> Result<()> {
        let values = map_issue(issue, self.cfg, self.project);
        let changes = apply_issue(
            self.repo,
            url,
            self.project,
            self.cfg,
            self.name,
            issue,
            &values,
            false,
            &self.by,
            self.now,
        )?;
        match changes {
            None => self.report.unchanged += 1,
            Some(changes) if changes.is_empty() => self.report.unchanged += 1,
            Some(changes) => {
                self.report.updated += 1;
                self.report.tasks.push(TaskChange {
                    url: url.to_string(),
                    key: issue.key(self.cfg),
                    action: "updated",
                    fields: changes.iter().map(|c| c.field.name().to_owned()).collect(),
                    overwrote: changes
                        .iter()
                        .filter(|c| c.overwrote_local_edit)
                        .map(|c| c.field.name().to_owned())
                        .collect(),
                });
            }
        }
        Ok(())
    }

    fn detach(&mut self, linked: &Linked) -> Result<()> {
        let name = self.name;
        self.repo
            .edit::<Task, _>(linked.url, |t| t.mark_external_detached(name))?;
        self.report.detached += 1;
        self.report.tasks.push(TaskChange {
            url: linked.url.to_string(),
            key: linked.key.clone().unwrap_or_default(),
            action: "detached",
            fields: Vec::new(),
            overwrote: Vec::new(),
        });
        Ok(())
    }
}

/// Merges `issue` (mapped to `values`) into task `url`'s link to `name`, creating the link if the
/// task has none (`explicit` says whether that link is made on purpose). The key, URL and
/// `synced_at` are refreshed. `None` if the link is detached (left alone).
#[allow(clippy::too_many_arguments)]
pub fn apply_issue(
    repo: &Repo,
    url: DocUrl,
    project: &Project,
    cfg: &GithubConfig,
    name: &str,
    issue: &Issue,
    values: &mirror::Values,
    explicit: bool,
    by: &str,
    now: Timestamp,
) -> Result<Option<Vec<mirror::Change>>> {
    let key = issue.key(cfg);
    Ok(repo.edit::<Task, _>(url, |t| {
        let link = t.external.entry(name.to_owned()).or_insert_with(|| {
            let mut link = ExternalLink::linked(key.clone(), issue.node_id.clone(), None);
            link.explicit = explicit;
            link
        });
        if link.state != ExternalState::Linked {
            return Ok(None);
        }
        link.key = Some(key.clone());
        link.id = Some(issue.node_id.clone());
        link.url = Some(issue.html_url.clone());
        link.synced_at = Some(now);
        let changes = mirror::merge(t, project, name, values, by, now)?;
        Ok(Some(changes))
    })?)
}

/// The fields of `task` that differ locally from its link to `name` (local edits not sent).
pub fn local_differences(task: &Task, name: &str) -> Vec<Field> {
    task.external
        .get(name)
        .map(|link| mirror::differs_locally(task, &link.base))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_listing_overlaps_the_cursor() {
        assert_eq!(
            listing_since("2026-12-18T11:45:51Z"),
            "2026-12-18T11:35:51Z"
        );
        // Not a time: used as is.
        assert_eq!(listing_since("garbage"), "garbage");
    }
}
