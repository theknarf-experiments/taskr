//! The explicit commands (design §10.3): diff, push, publish, link, unlink, comment. The generic
//! parts (diff, link, unlink, absorbing an item after a write) work on [`Item`]s; planning and
//! writing are GitHub's here and Jira's in [`crate::jira`], both reached through
//! [`crate::Tracker`].
//!
//! Only [`push`], [`publish`] and [`comment`] write to GitHub, and the CLI calls them only from
//! `taskr external push | publish | comment`, after printing the plan, and never with
//! `--dry-run`. Planning ([`plan_push`], [`plan_publish`]) only reads.

use serde::Serialize;
use serde_json::{Value, json};
use taskr_model::{DocUrl, ExternalLink, ExternalState, Project, StatusCategory, Task, Timestamp};
use taskr_sync::Repo;

use crate::config::GithubConfig;
use crate::github::{self, Issue, label_to_tag, map_issue};
use crate::http::Client;
use crate::item::Item;
use crate::mirror::{self, Field, Values, base_value};
use crate::pull::{apply_item, key_number};
use crate::{Error, Result};

/// The task's live link to `name`, and its GitHub issue number.
pub fn linked_issue(task: &Task, name: &str) -> Result<(ExternalLink, u64)> {
    let link = linked(task, name)?;
    let number =
        link.key.as_deref().and_then(key_number).ok_or_else(|| {
            Error::NotLinked(format!("the task's link to `{name}` has no issue key"))
        })?;
    Ok((link, number))
}

/// The task's live link to `name`; it has a key and an id.
pub fn linked(task: &Task, name: &str) -> Result<ExternalLink> {
    let link = task
        .external
        .get(name)
        .ok_or_else(|| Error::NotLinked(format!("the task is not linked to `{name}`")))?;
    if link.state != ExternalState::Linked {
        return Err(Error::NotLinked(format!(
            "the task's link to `{name}` is {}; link it again with `taskr external link`",
            match link.state {
                ExternalState::Detached => "detached",
                _ => "not created yet",
            }
        )));
    }
    if link.key.is_none() {
        return Err(Error::NotLinked(format!(
            "the task's link to `{name}` has no issue key"
        )));
    }
    Ok(link.clone())
}

/// The external a command means when the user didn't name one: the only external the task is
/// linked to.
pub fn only_linked(task: &Task) -> Result<String> {
    let linked: Vec<&String> = task
        .external
        .iter()
        .filter(|(_, l)| l.state == ExternalState::Linked)
        .map(|(n, _)| n)
        .collect();
    match linked.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(Error::NotLinked(
            "the task is not linked to any external".into(),
        )),
        many => Err(Error::Invalid(format!(
            "the task is linked to several externals ({}); name one",
            many.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

// --- Diff ----------------------------------------------------------------------------------------

/// One mirrored field, local against the issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldDiff {
    pub field: &'static str,
    pub local: String,
    pub upstream: String,
    /// The issue's value at the last pull.
    pub base: Option<String>,
    /// Local ≠ upstream.
    pub differs: bool,
    /// Edited locally since the last pull (local ≠ base).
    pub changed_locally: bool,
    /// Changed upstream since the last pull (upstream ≠ base): the next pull takes it.
    pub changed_upstream: bool,
}

pub fn diff(task: &Task, link: &ExternalLink, upstream: &Values) -> Vec<FieldDiff> {
    let local = Values::of_task(task);
    Field::ALL
        .into_iter()
        .map(|f| {
            let (l, u) = (local.encode(f), upstream.encode(f));
            let base = base_value(&link.base, f).map(str::to_owned);
            FieldDiff {
                field: f.name(),
                differs: l != u,
                changed_locally: base.as_deref().is_some_and(|b| b != l),
                changed_upstream: base.as_deref() != Some(u.as_str()),
                local: l,
                upstream: u,
                base,
            }
        })
        .collect()
}

// --- Push ----------------------------------------------------------------------------------------

/// What `push` would send.
#[derive(Debug, Clone, Serialize)]
pub struct PushPlan {
    pub key: String,
    pub number: u64,
    /// The `PATCH` body; empty when there is nothing to send.
    pub patch: serde_json::Map<String, Value>,
    /// Each field sent: from (the issue's value) → to (the local value).
    pub changes: Vec<PlannedChange>,
    /// Fields asked for that can't be sent, and why.
    pub skipped: Vec<PlannedChange>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedChange {
    pub field: &'static str,
    pub from: String,
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The status labels, by name, on `issue`.
fn status_labels<'a>(cfg: &'a GithubConfig, issue: &'a Issue) -> impl Iterator<Item = &'a str> {
    issue
        .labels
        .iter()
        .map(|l| l.name.as_str())
        .filter(|l| cfg.is_status_label(l))
}

/// The issue state for a local status: `(state, state_reason)`.
fn state_for(project: &Project, status: &str) -> (&'static str, Option<&'static str>) {
    match project.status(status).map(|s| s.category) {
        Some(StatusCategory::Done) => ("closed", Some("completed")),
        Some(StatusCategory::Cancelled) => ("closed", Some("not_planned")),
        _ => ("open", None),
    }
}

/// Plans pushing `fields` (only those whose local value differs from the issue's) of `task`
/// to `issue`.
pub fn plan_push(
    task: &Task,
    project: &Project,
    cfg: &GithubConfig,
    issue: &Issue,
    fields: &[Field],
) -> PushPlan {
    let local = Values::of_task(task);
    let upstream = map_issue(issue, cfg, project);
    let mut plan = PushPlan {
        key: issue.key(cfg),
        number: issue.number,
        patch: serde_json::Map::new(),
        changes: Vec::new(),
        skipped: Vec::new(),
    };
    let mut labels_changed = false;
    // Status labels and tag labels, as they will be.
    let mut new_status_labels: Vec<String> = status_labels(cfg, issue).map(str::to_owned).collect();
    let mut new_tag_labels: Vec<String> = issue
        .labels
        .iter()
        .map(|l| l.name.clone())
        .filter(|l| !cfg.is_status_label(l))
        .collect();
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
                plan.patch.insert("title".into(), json!(local.title));
            }
            Field::Description => {
                // Keep the marker of a published issue.
                let body = match issue.marker() {
                    Some(task) => github::body_with_marker(&local.description, task),
                    None => local.description.clone(),
                };
                plan.patch.insert("body".into(), json!(body));
            }
            Field::Status => {
                let (state, reason) = state_for(project, &local.status);
                let label = (state == "open")
                    .then(|| cfg.label_for_status(&local.status))
                    .flatten();
                let mut note = None;
                if state == "open" && label.is_none() && issue.is_open() {
                    // An open issue without a status label already reads as the first todo
                    // status; anything else open needs a label.
                    let todo = github::first_status(project, StatusCategory::Todo);
                    if local.status != todo {
                        plan.skipped.push(change(Some(format!(
                            "no --status-label maps to `{}`, so GitHub can't show it",
                            local.status
                        ))));
                        continue;
                    }
                }
                if state != issue.state
                    || (state == "closed" && issue.state_reason.as_deref() != reason)
                {
                    plan.patch.insert("state".into(), json!(state));
                    if let Some(reason) = reason {
                        plan.patch.insert("state_reason".into(), json!(reason));
                    }
                }
                let wanted: Vec<String> = label.map(str::to_owned).into_iter().collect();
                if !same_labels(&wanted, &new_status_labels) {
                    if wanted.is_empty() {
                        note = Some("removes the status label".into());
                    }
                    new_status_labels = wanted;
                    labels_changed = true;
                }
                plan.changes.push(change(note));
                continue;
            }
            Field::Tags => {
                let mut labels = Vec::new();
                for tag in &local.tags {
                    // Keep an existing label's spelling.
                    let existing = issue.labels.iter().find(|l| {
                        !cfg.is_status_label(&l.name)
                            && label_to_tag(&l.name).as_deref() == Some(tag)
                    });
                    labels.push(
                        existing
                            .map(|l| l.name.clone())
                            .unwrap_or_else(|| tag.clone()),
                    );
                }
                new_tag_labels = labels;
                labels_changed = true;
            }
            Field::Assignee => {
                let assignees: Vec<&str> = local.assignee.as_deref().into_iter().collect();
                plan.patch.insert("assignees".into(), json!(assignees));
            }
            Field::Deadline => {
                plan.skipped.push(change(Some(
                    "the deadline comes from the milestone, which taskr doesn't change".into(),
                )));
                continue;
            }
        }
        plan.changes.push(change(None));
    }
    if labels_changed {
        let mut labels = new_status_labels;
        labels.extend(new_tag_labels);
        let current: Vec<String> = issue.labels.iter().map(|l| l.name.clone()).collect();
        if !same_labels(&labels, &current) {
            plan.patch.insert("labels".into(), json!(labels));
        }
    }
    plan
}

fn same_labels(a: &[String], b: &[String]) -> bool {
    let norm = |v: &[String]| -> std::collections::BTreeSet<String> {
        v.iter().map(|s| s.to_lowercase()).collect()
    };
    norm(a) == norm(b)
}

/// **Writes to GitHub.** Sends the plan's `PATCH`; returns the issue as GitHub now has it.
pub fn push(client: &Client, cfg: &GithubConfig, plan: &PushPlan) -> Result<Issue> {
    github::update_issue(client, cfg, plan.number, &Value::Object(plan.patch.clone()))
}

/// After a write, pulls the issue GitHub answered with into task `url`, so the base moves to the
/// values just sent (and other fields follow the usual three-way rule).
#[allow(clippy::too_many_arguments)]
pub fn absorb(
    repo: &Repo,
    url: DocUrl,
    project: &Project,
    cfg: &GithubConfig,
    name: &str,
    issue: &Issue,
    explicit: bool,
    now: Timestamp,
) -> Result<Vec<mirror::Change>> {
    let item = github::item(issue, cfg, project);
    absorb_item(repo, url, project, name, &item, explicit, now)
}

/// [`absorb`] for any service's item.
pub fn absorb_item(
    repo: &Repo,
    url: DocUrl,
    project: &Project,
    name: &str,
    item: &Item,
    explicit: bool,
    now: Timestamp,
) -> Result<Vec<mirror::Change>> {
    let by = crate::actor(name);
    Ok(apply_item(repo, url, project, name, item, explicit, &by, now)?.unwrap_or_default())
}

// --- Publish -------------------------------------------------------------------------------------

/// What `publish` would do.
#[derive(Debug, Clone, Serialize)]
pub struct PublishPlan {
    /// An issue already published from this task (found by its marker): it is linked instead.
    pub existing: Option<Issue>,
    /// The `POST` body otherwise.
    pub create: Value,
    /// Then closed with this `state_reason` (a done or cancelled task).
    pub close: Option<&'static str>,
}

/// Plans publishing task `url`: searches for its marker first (reads only).
pub fn plan_publish(
    client: &Client,
    cfg: &GithubConfig,
    project: &Project,
    url: DocUrl,
    task: &Task,
    labels: bool,
) -> Result<PublishPlan> {
    let existing = github::find_published(client, cfg, url)?;
    let mut create = json!({
        "title": task.title,
        "body": github::body_with_marker(task.description.as_str(), url),
    });
    if labels {
        let mut names: Vec<String> = task.tags.keys().cloned().collect();
        if let Some(label) = cfg.label_for_status(&task.status) {
            names.insert(0, label.to_owned());
        }
        create["labels"] = json!(names);
    }
    let close = match state_for(project, &task.status) {
        ("closed", reason) => reason,
        _ => None,
    };
    Ok(PublishPlan {
        existing,
        create,
        close,
    })
}

/// **Writes to GitHub.** Creates the issue (and closes it for a finished task); returns it. With
/// `plan.existing`, writes nothing and returns that issue.
pub fn publish(client: &Client, cfg: &GithubConfig, plan: &PublishPlan) -> Result<Issue> {
    if let Some(issue) = &plan.existing {
        return Ok(issue.clone());
    }
    let issue = github::create_issue(client, cfg, &plan.create)?;
    match plan.close {
        Some(reason) => github::update_issue(
            client,
            cfg,
            issue.number,
            &json!({"state": "closed", "state_reason": reason}),
        ),
        None => Ok(issue),
    }
}

/// Links task `url` to `issue` after publishing it: the base is the issue's values (which came
/// from the task), so nothing local changes and the next pull sees no difference.
#[allow(clippy::too_many_arguments)]
pub fn link_published(
    repo: &Repo,
    url: DocUrl,
    project: &Project,
    cfg: &GithubConfig,
    name: &str,
    issue: &Issue,
    now: Timestamp,
) -> Result<()> {
    link_published_item(repo, url, name, &github::item(issue, cfg, project), now)
}

/// [`link_published`] for any service's item.
pub fn link_published_item(
    repo: &Repo,
    url: DocUrl,
    name: &str,
    item: &Item,
    now: Timestamp,
) -> Result<()> {
    repo.edit::<Task, _>(url, |t| {
        let mut link =
            ExternalLink::linked(item.key.clone(), item.id.clone(), Some(item.url.clone()));
        link.explicit = true;
        link.base = item.values.to_base();
        link.synced_at = Some(now);
        t.external.insert(name.to_owned(), link);
        Ok(())
    })?;
    Ok(())
}

// --- Link / unlink -------------------------------------------------------------------------------

/// The task in `tasks` (other than `except`) already linked to issue `node_id` through `name`.
pub fn linked_elsewhere<'a>(
    tasks: impl IntoIterator<Item = (&'a DocUrl, &'a Task)>,
    name: &str,
    node_id: &str,
    except: DocUrl,
) -> Option<DocUrl> {
    tasks.into_iter().find_map(|(url, t)| {
        let link = t.external.get(name)?;
        (*url != except
            && link.state == ExternalState::Linked
            && link.id.as_deref() == Some(node_id))
        .then_some(*url)
    })
}

/// Links task `url` to `issue` on purpose and pulls the issue's values into it (with no base,
/// every field takes the issue's value; tags merge in). Returns the local changes.
#[allow(clippy::too_many_arguments)]
pub fn link(
    repo: &Repo,
    url: DocUrl,
    project: &Project,
    cfg: &GithubConfig,
    name: &str,
    issue: &Issue,
    now: Timestamp,
) -> Result<Vec<mirror::Change>> {
    link_item(
        repo,
        url,
        project,
        name,
        &github::item(issue, cfg, project),
        now,
    )
}

/// [`link`] for any service's item.
pub fn link_item(
    repo: &Repo,
    url: DocUrl,
    project: &Project,
    name: &str,
    item: &Item,
    now: Timestamp,
) -> Result<Vec<mirror::Change>> {
    repo.edit::<Task, _>(url, |t| {
        let mut link =
            ExternalLink::linked(item.key.clone(), item.id.clone(), Some(item.url.clone()));
        link.explicit = true;
        t.external.insert(name.to_owned(), link);
        Ok(())
    })?;
    absorb_item(repo, url, project, name, item, true, now)
}

/// Stops mirroring: the link is kept, detached, for reference. Returns whether it was linked.
pub fn unlink(repo: &Repo, url: DocUrl, name: &str) -> Result<bool> {
    Ok(repo.edit::<Task, _>(url, |t| {
        let was = t
            .external
            .get(name)
            .is_some_and(|l| l.state == ExternalState::Linked);
        t.mark_external_detached(name)?;
        Ok(was)
    })?)
}

// --- Comment -------------------------------------------------------------------------------------

/// **Writes to GitHub.** Comments on the issue; returns the comment's URL.
pub fn comment(client: &Client, cfg: &GithubConfig, number: u64, text: &str) -> Result<String> {
    if text.trim().is_empty() {
        return Err(Error::Invalid("the comment is empty".into()));
    }
    Ok(github::add_comment(client, cfg, number, text)?.html_url)
}
