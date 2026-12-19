//! `taskr external sync`: pull one external into the local store (design §10.2). Reads only: every
//! request this module makes is a `GET`.
//!
//! 1. List the items in scope ([`Tracker::list`]: GitHub's issues listing or search, a Jira JQL
//!    search). An *incremental* pull asks only for items updated since the newest one pulled
//!    before (minus [`SINCE_OVERLAP`]; on GitHub conditional on the last answer's ETag, so an
//!    unchanged repo costs one free 304), in every state, so linked issues being closed are
//!    seen. A *full* pull (the first on this machine, then once a day, or `--full`) lists the
//!    whole scope.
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
use crate::config::ExternalConfig;
use crate::http::{Client, Fetched};
use crate::item::Item;
use crate::mirror::{self, Field};
use crate::tracker::Tracker;
use crate::{Result, derive};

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

/// The issue number in a GitHub key `owner/name#123`.
pub fn key_number(key: &str) -> Option<u64> {
    key.rsplit_once('#')?.1.parse().ok()
}

/// Pulls external `name` of `project` into `repo`, through `client` (a client for the
/// external's service: [`crate::tracker::connect`]).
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
    let cfg = ExternalConfig::of(&project, name)?;
    let tracker = Tracker::new(cfg, client);
    let cfg = &tracker.cfg;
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
        include_closed: cfg.include_closed(),
        name,
        now: opts.now,
        by: crate::actor(name),
        index: index(repo, &project, name)?,
        report: PullReport {
            external: name.to_owned(),
            repo: cfg.scope(),
            full,
            ..PullReport::default()
        },
    };

    let since = if full {
        None
    } else {
        cache.since.as_deref().map(listing_since)
    };
    let mut seen = BTreeSet::new();
    let mut newest: Option<(Timestamp, String)> = cache
        .since
        .as_ref()
        .and_then(|s| parse_rfc3339(s).map(|t| (t, s.clone())));
    let mut etags = BTreeMap::new();
    // A full listing is never conditional: it must say which linked issues are missing.
    let etag = match tracker.list_cache_key(since.as_deref()) {
        Some(key) if !full => cache.etags.get(&key).cloned(),
        _ => None,
    };
    let listing = tracker.list(&project, since.as_deref(), etag.as_deref())?;
    match listing.items {
        Fetched::NotModified => puller.report.not_modified = true,
        Fetched::Fresh { value, .. } => {
            for item in &value {
                seen.insert(item.id.clone());
                if newest.as_ref().is_none_or(|(t, _)| item.updated > *t) {
                    newest = Some((item.updated, item.updated_at.clone()));
                }
                puller.listed(item)?;
            }
            if let Some(etag) = listing.etag {
                etags.insert(listing.cache_key, etag);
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
        for (id, linked) in missing {
            let Some(key) = linked.key.clone() else {
                continue;
            };
            let item_key = tracker.item_cache_key(&key, &id);
            let etag = cache.etags.get(&item_key).map(String::as_str);
            match tracker.get(&project, &key, &id, etag) {
                Err(e) if e.is_missing() => puller.detach(&linked)?,
                Err(e) => return Err(e),
                Ok(Fetched::NotModified) => puller.report.unchanged += 1,
                Ok(Fetched::Fresh { value: item, etag }) => {
                    if item.id != id
                        || (item.open && !linked.explicit)
                        || (item.excluded && !linked.explicit)
                    {
                        // Another item now, or it left the scope.
                        puller.detach(&linked)?;
                    } else {
                        puller.update(linked.url, &item)?;
                        if let Some(etag) = etag {
                            etags.insert(item_key, etag);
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

/// An RFC 3339 time as a [`Timestamp`].
fn parse_rfc3339(s: &str) -> Option<Timestamp> {
    s.parse::<jiff::Timestamp>()
        .ok()
        .map(|t| Timestamp(t.as_millisecond()))
}

struct Puller<'a> {
    repo: &'a Repo,
    project_url: DocUrl,
    project: &'a Project,
    include_closed: bool,
    name: &'a str,
    now: Timestamp,
    by: String,
    index: BTreeMap<String, Linked>,
    report: PullReport,
}

impl Puller<'_> {
    /// An item from the listing.
    fn listed(&mut self, item: &Item) -> Result<()> {
        match self.index.get(&item.id).cloned() {
            Some(linked) if linked.state == ExternalState::Linked => self.update(linked.url, item),
            // Detached (or an old pending link): no longer mirrored.
            Some(_) => {
                self.report.unchanged += 1;
                Ok(())
            }
            None if item.excluded || (!item.open && !self.include_closed) => {
                self.report.skipped += 1;
                Ok(())
            }
            None => self.import(item),
        }
    }

    /// A new item: its task at the derived URL.
    fn import(&mut self, item: &Item) -> Result<()> {
        let url = derive::task_url(self.project_url, self.name, &item.id);
        if self.repo.contains(url)? {
            // Imported before (here or by a peer) but not in the project's index.
            self.add_to_project(url, item)?;
            return self.update(url, item);
        }
        let values = &item.values;
        let created = item.created;
        // Only the item, the project and the config decide this content: see `derive`.
        let mut task = Task::new(self.project_url, &values.title, &values.status, created);
        task.set_description(&values.description);
        task.set_tags(values.tags.iter().map(String::as_str))?;
        task.assignee = values.assignee.clone();
        task.deadline = values.deadline;
        let mut link =
            ExternalLink::linked(item.key.clone(), item.id.clone(), Some(item.url.clone()));
        link.base = values.to_base();
        link.synced_at = Some(item.updated);
        task.external.insert(self.name.to_owned(), link);
        let doc = derive::initial_doc(url, &task, created.as_millis().div_euclid(1000))?;
        match self.repo.create_with(url, doc) {
            Ok(()) => {}
            Err(taskr_sync::Error::Exists(_)) => {
                self.add_to_project(url, item)?;
                return self.update(url, item);
            }
            Err(e) => return Err(e.into()),
        }
        self.add_to_project(url, item)?;
        let now = self.now;
        let name = self.name;
        self.repo.edit::<Task, _>(url, |t| {
            if let Some(link) = t.external.get_mut(name) {
                link.synced_at = Some(now);
            }
            Ok(())
        })?;
        self.index.insert(
            item.id.clone(),
            Linked {
                url,
                key: Some(item.key.clone()),
                state: ExternalState::Linked,
                explicit: false,
            },
        );
        self.report.created += 1;
        self.report.tasks.push(TaskChange {
            url: url.to_string(),
            key: item.key.clone(),
            action: "created",
            fields: Vec::new(),
            overwrote: Vec::new(),
        });
        Ok(())
    }

    fn add_to_project(&self, url: DocUrl, item: &Item) -> Result<()> {
        // The item's creation time, so concurrent imports write the same entry.
        let at = item.created;
        self.repo.edit::<Project, _>(self.project_url, |p| {
            p.add_task(url, at);
            Ok(())
        })?;
        Ok(())
    }

    /// A known item: merge it into its task.
    fn update(&mut self, url: DocUrl, item: &Item) -> Result<()> {
        let changes = apply_item(
            self.repo,
            url,
            self.project,
            self.name,
            item,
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
                    key: item.key.clone(),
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

/// Merges `item` into task `url`'s link to `name`, creating the link if the task has none
/// (`explicit` says whether that link is made on purpose). The key, URL and `synced_at` are
/// refreshed. `None` if the link is detached (left alone).
#[allow(clippy::too_many_arguments)]
pub fn apply_item(
    repo: &Repo,
    url: DocUrl,
    project: &Project,
    name: &str,
    item: &Item,
    explicit: bool,
    by: &str,
    now: Timestamp,
) -> Result<Option<Vec<mirror::Change>>> {
    Ok(repo.edit::<Task, _>(url, |t| {
        let link = t.external.entry(name.to_owned()).or_insert_with(|| {
            let mut link = ExternalLink::linked(item.key.clone(), item.id.clone(), None);
            link.explicit = explicit;
            link
        });
        if link.state != ExternalState::Linked {
            return Ok(None);
        }
        link.key = Some(item.key.clone());
        link.id = Some(item.id.clone());
        link.url = Some(item.url.clone());
        link.synced_at = Some(now);
        let changes = mirror::merge(t, project, name, &item.values, by, now)?;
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
