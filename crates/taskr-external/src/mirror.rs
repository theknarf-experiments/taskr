//! The mirrored fields and the per-field three-way pull (design §10.2).
//!
//! An external item maps to [`Values`]: the task fields it determines, already in local terms
//! (a status id, normalized tags). A link's `base` holds the [`Values`] of the item as of the last
//! pull, encoded per field ([`Values::encode`]). Pulling compares the item's values now with
//! `base`, field by field:
//!
//! - **changed upstream** (now ≠ base) → the local field takes the new value (recorded in the
//!   history, by `external:<name>`) and `base` moves;
//! - **unchanged** → the local field is left alone, even if it was edited locally. Such a field
//!   "differs locally" ([`differs_locally`]) until the next upstream change overwrites it (the
//!   old local value stays in the history).
//!
//! Tags merge per tag: a label added upstream is added, one removed upstream is removed, and tags
//! that exist only locally stay.

use std::collections::{BTreeMap, BTreeSet};

use taskr_model::{Project, Task, Timestamp};

/// A mirrored task field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    Title,
    Description,
    Status,
    Tags,
    Assignee,
    Deadline,
}

impl Field {
    pub const ALL: [Field; 6] = [
        Field::Title,
        Field::Description,
        Field::Status,
        Field::Tags,
        Field::Assignee,
        Field::Deadline,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Field::Title => "title",
            Field::Description => "description",
            Field::Status => "status",
            Field::Tags => "tags",
            Field::Assignee => "assignee",
            Field::Deadline => "deadline",
        }
    }

    pub fn parse(name: &str) -> Option<Field> {
        Field::ALL
            .into_iter()
            .find(|f| f.name().eq_ignore_ascii_case(name.trim()))
    }

    /// Whether `taskr external push` can send it. The deadline comes from the milestone's due
    /// date, which belongs to every issue in the milestone, so it is never pushed.
    pub fn pushable(self) -> bool {
        self != Field::Deadline
    }
}

impl std::fmt::Display for Field {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// The values of the mirrored fields, in local terms.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Values {
    pub title: String,
    pub description: String,
    /// A status id of the project's workflow.
    pub status: String,
    /// Normalized tags.
    pub tags: BTreeSet<String>,
    pub assignee: Option<String>,
    pub deadline: Option<Timestamp>,
}

impl Values {
    /// The task's own values of the mirrored fields.
    pub fn of_task(task: &Task) -> Self {
        Self {
            title: task.title.clone(),
            description: task.description.as_str().to_owned(),
            status: task.status.clone(),
            tags: task.tags.keys().cloned().collect(),
            assignee: task.assignee.clone(),
            deadline: task.deadline,
        }
    }

    /// One field as stored in `base`: tags comma-separated in order (tags can't contain commas),
    /// an unset assignee or deadline as `""`, the deadline in milliseconds since the epoch.
    pub fn encode(&self, field: Field) -> String {
        match field {
            Field::Title => self.title.clone(),
            Field::Description => self.description.clone(),
            Field::Status => self.status.clone(),
            Field::Tags => self.tags.iter().cloned().collect::<Vec<_>>().join(","),
            Field::Assignee => self.assignee.clone().unwrap_or_default(),
            Field::Deadline => self
                .deadline
                .map(|d| d.as_millis().to_string())
                .unwrap_or_default(),
        }
    }

    /// Every field, encoded: what a link's `base` holds.
    pub fn to_base(&self) -> BTreeMap<String, String> {
        Field::ALL
            .into_iter()
            .map(|f| (f.name().to_owned(), self.encode(f)))
            .collect()
    }
}

/// The tags in an encoded `tags` value.
fn decode_tags(value: &str) -> BTreeSet<String> {
    value
        .split(',')
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The base value of `field` in `base`, if recorded.
pub fn base_value(base: &BTreeMap<String, String>, field: Field) -> Option<&str> {
    base.get(field.name()).map(String::as_str)
}

/// The fields whose local value differs from the base (local edits not sent anywhere). A field
/// without a base value is not reported.
pub fn differs_locally(task: &Task, base: &BTreeMap<String, String>) -> Vec<Field> {
    let local = Values::of_task(task);
    Field::ALL
        .into_iter()
        .filter(|&f| base_value(base, f).is_some_and(|b| b != local.encode(f)))
        .collect()
}

/// One field a pull changed locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub field: Field,
    pub from: String,
    pub to: String,
    /// The local value had been edited (it differed from the base) and was overwritten.
    pub overwrote_local_edit: bool,
}

/// Pulls `upstream` into `task` against its link to `external`: every field that changed
/// upstream since the link's base takes the new value, the base moves, and the history records
/// each change by `by` at `at`. Returns the local changes (empty: nothing to do locally; the
/// base may still have moved, e.g. to a value the task already had).
///
/// The link must exist. Statuses in `upstream` must be in `project`'s workflow.
pub fn merge(
    task: &mut Task,
    project: &Project,
    external: &str,
    upstream: &Values,
    by: &str,
    at: Timestamp,
) -> Result<Vec<Change>, taskr_model::Error> {
    let base = task
        .external
        .get(external)
        .ok_or_else(|| taskr_model::Error::UnknownExternal(external.to_owned()))?
        .base
        .clone();
    let local = Values::of_task(task);
    let mut changes = Vec::new();
    let mut new_base = base.clone();
    for field in Field::ALL {
        let new = upstream.encode(field);
        let old_base = base_value(&base, field);
        if old_base == Some(new.as_str()) {
            continue; // Unchanged upstream: local edits stay.
        }
        new_base.insert(field.name().to_owned(), new.clone());
        let before = local.encode(field);
        if before == new {
            continue;
        }
        let overwrote = old_base.is_some_and(|b| b != before);
        match field {
            Field::Title => {
                task.set_title(&upstream.title, by, at)?;
            }
            Field::Description => {
                task.set_description(&upstream.description);
                // Descriptions are long and Automerge keeps every edit, so the setter records
                // nothing; a local edit about to be overwritten is kept in the history.
                if overwrote {
                    task.record_change(
                        "description",
                        Some(before.clone()),
                        Some(new.clone()),
                        by,
                        at,
                    );
                }
            }
            Field::Status => {
                task.set_status(project, &upstream.status, by, at)?;
            }
            Field::Tags => {
                // No base yet (a task just linked): the item's tags are added to the local ones.
                let base_tags = old_base.map(decode_tags).unwrap_or_default();
                let mut tags = local.tags.clone();
                for added in upstream.tags.difference(&base_tags) {
                    tags.insert(added.clone());
                }
                for removed in base_tags.difference(&upstream.tags) {
                    tags.remove(removed);
                }
                if tags == local.tags {
                    continue;
                }
                task.set_tags(tags.iter().map(String::as_str))?;
                let after = Values::of_task(task).encode(Field::Tags);
                task.record_change("tags", Some(before.clone()), Some(after.clone()), by, at);
                changes.push(Change {
                    field,
                    from: before,
                    to: after,
                    overwrote_local_edit: overwrote,
                });
                continue;
            }
            Field::Assignee => {
                task.set_assignee(upstream.assignee.as_deref(), by, at)?;
            }
            Field::Deadline => {
                task.set_deadline(upstream.deadline, by, at);
            }
        }
        changes.push(Change {
            field,
            from: before,
            to: new,
            overwrote_local_edit: overwrote,
        });
    }
    if let Some(link) = task.external.get_mut(external) {
        link.base = new_base;
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use taskr_model::{DocUrl, ExternalLink};

    fn project() -> Project {
        let mut p = Project::new("P", "P");
        p.add_status(
            taskr_model::Status::new(
                "cancelled",
                "Cancelled",
                taskr_model::StatusCategory::Cancelled,
            ),
            taskr_model::Position::Last,
        )
        .unwrap();
        p
    }

    fn values(title: &str, tags: &[&str]) -> Values {
        Values {
            title: title.into(),
            description: "body".into(),
            status: "todo".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            assignee: None,
            deadline: None,
        }
    }

    fn linked_task(upstream: &Values) -> Task {
        let mut task = Task::new(DocUrl::random(), "x", "todo", Timestamp(0));
        task.external
            .insert("gh".into(), ExternalLink::linked("o/r#1", "I_1", None));
        merge(
            &mut task,
            &project(),
            "gh",
            upstream,
            "external:gh",
            Timestamp(1),
        )
        .unwrap();
        task
    }

    #[test]
    fn a_first_pull_takes_every_value() {
        let up = values("Title", &["bug"]);
        let task = linked_task(&up);
        assert_eq!(Values::of_task(&task), up);
        assert_eq!(task.external["gh"].base, up.to_base());
        assert!(differs_locally(&task, &task.external["gh"].base).is_empty());
    }

    #[test]
    fn local_edits_stay_until_upstream_changes() {
        let p = project();
        let up = values("Title", &["bug"]);
        let mut task = linked_task(&up);
        task.set_title("Local title", "me", Timestamp(2)).unwrap();
        task.set_description("local body");
        task.add_tag("mine").unwrap();
        assert_eq!(
            differs_locally(&task, &task.external["gh"].base),
            [Field::Title, Field::Description, Field::Tags]
        );

        // Upstream unchanged: nothing moves.
        let changes = merge(&mut task, &p, "gh", &up, "external:gh", Timestamp(3)).unwrap();
        assert!(changes.is_empty());
        assert_eq!(task.title, "Local title");

        // Upstream title and tags change: those overwrite, the description stays local, the
        // local-only tag survives.
        let up2 = values("New upstream title", &["bug", "ui"]);
        let changes = merge(&mut task, &p, "gh", &up2, "external:gh", Timestamp(4)).unwrap();
        let fields: Vec<_> = changes.iter().map(|c| c.field).collect();
        assert_eq!(fields, [Field::Title, Field::Tags]);
        assert!(changes[0].overwrote_local_edit);
        assert_eq!(task.title, "New upstream title");
        assert_eq!(task.description.as_str(), "local body");
        assert_eq!(
            task.tags.keys().cloned().collect::<Vec<_>>(),
            ["bug", "mine", "ui"]
        );
        // The overwritten local title stays in the history.
        let h = task.history.iter().rfind(|h| h.field == "title").unwrap();
        assert_eq!(h.from.as_deref(), Some("Local title"));
        assert_eq!(h.by, "external:gh");

        // Upstream description changes too: the local edit is overwritten, and kept in history.
        let mut up3 = up2.clone();
        up3.description = "new body".into();
        merge(&mut task, &p, "gh", &up3, "external:gh", Timestamp(5)).unwrap();
        assert_eq!(task.description.as_str(), "new body");
        let h = task
            .history
            .iter()
            .rfind(|h| h.field == "description")
            .unwrap();
        assert_eq!(h.from.as_deref(), Some("local body"));
    }

    #[test]
    fn removed_labels_are_removed() {
        let p = project();
        let mut task = linked_task(&values("T", &["a", "b"]));
        merge(&mut task, &p, "gh", &values("T", &["a"]), "x", Timestamp(2)).unwrap();
        assert_eq!(task.tags.keys().cloned().collect::<Vec<_>>(), ["a"]);
    }
}
