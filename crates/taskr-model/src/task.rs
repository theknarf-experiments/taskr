use std::collections::{BTreeMap, BTreeSet};

use autosurgeon::{Hydrate, Reconcile};

use crate::{CollabText, DocUrl, Error, Project, SCHEMA_VERSION, Timestamp};

/// A task or backlog item.
///
/// The methods are pure edits to the struct, with validation; to apply them to a document, run
/// them inside [`Document::edit`](crate::Document::edit). Changes to `status`, `title`,
/// `assignee`, `priority`, `deadline`, `estimate` and `pinned_start` are recorded in [`Task::history`] with who made them and when; the
/// caller passes the time in, so the model has no hidden clock.
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate)]
pub struct Task {
    pub schema: u32,
    /// The project document this task belongs to.
    pub project: DocUrl,
    pub title: String,
    /// Automerge text, so concurrent edits merge character by character. Change it with
    /// [`Task::set_description`].
    pub description: CollabText,
    /// Id of a [`Status`](crate::Status) in the project's workflow.
    pub status: String,
    /// Higher is more important; unset means no priority. A plain number, so any scale works.
    pub priority: Option<i64>,
    /// Tags as a set: each present key is a tag (the value is always `true`).
    pub tags: BTreeMap<String, bool>,
    pub assignee: Option<String>,
    /// Tasks this one depends on, as a set keyed by task document URL.
    #[autosurgeon(with = "autosurgeon::map_with_parseable_keys")]
    pub depends_on: BTreeMap<DocUrl, bool>,
    pub links: Vec<Link>,
    pub claim: Option<Claim>,
    /// This task's counterpart in each external tracker, keyed by the project's external id.
    pub external: BTreeMap<String, ExternalLink>,
    /// Append-only audit of field changes.
    pub history: Vec<HistoryEntry>,
    pub created_at: Timestamp,
    /// When the task is due, if ever.
    #[autosurgeon(missing = "Default::default")]
    pub deadline: Option<Timestamp>,
    /// Free-form key/value data for agents and scripts. Never synced to externals.
    #[autosurgeon(missing = "Default::default")]
    pub meta: BTreeMap<String, String>,
    /// How long the task takes, in half working days (`3` = a day and a half), for planning
    /// (design §15). Unset: the planner leaves the task unscheduled. Change it with
    /// [`Task::set_estimate`].
    #[autosurgeon(missing = "Default::default")]
    pub estimate: Option<u32>,
    /// A fixed start the plan must respect (clingo-dragging's `locked`). The planner uses its
    /// local date; it moves no other way.
    #[autosurgeon(missing = "Default::default")]
    pub pinned_start: Option<Timestamp>,
}

/// The largest estimate [`Task::set_estimate`] accepts, in half-days: two working years. More is
/// almost certainly a typo, and it would blow up the planner's grounding.
pub const MAX_ESTIMATE: u32 = 1000;

impl Task {
    /// A task with an empty description and no optional fields set.
    pub fn new(
        project: DocUrl,
        title: impl Into<String>,
        status: impl Into<String>,
        created_at: Timestamp,
    ) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            project,
            title: title.into(),
            description: CollabText::default(),
            status: status.into(),
            priority: None,
            tags: BTreeMap::new(),
            assignee: None,
            depends_on: BTreeMap::new(),
            links: Vec::new(),
            claim: None,
            external: BTreeMap::new(),
            history: Vec::new(),
            created_at,
            deadline: None,
            meta: BTreeMap::new(),
            estimate: None,
            pinned_start: None,
        }
    }

    fn record(
        &mut self,
        field: &str,
        from: Option<String>,
        to: Option<String>,
        by: &str,
        at: Timestamp,
    ) {
        self.history.push(HistoryEntry {
            at,
            by: by.to_owned(),
            field: field.to_owned(),
            from,
            to,
        });
    }

    // --- Tracked fields -------------------------------------------------------------------

    /// Move the task to the status `id` of `project` (the task's own project). Returns whether
    /// anything changed; a change is recorded in the history.
    pub fn set_status(
        &mut self,
        project: &Project,
        id: &str,
        by: &str,
        at: Timestamp,
    ) -> Result<bool, Error> {
        if project.status(id).is_none() {
            return Err(Error::UnknownStatus(id.to_owned()));
        }
        if self.status == id {
            return Ok(false);
        }
        let from = std::mem::replace(&mut self.status, id.to_owned());
        self.record("status", Some(from), Some(id.to_owned()), by, at);
        Ok(true)
    }

    /// Set the title (trimmed, non-empty). Returns whether anything changed.
    pub fn set_title(&mut self, title: &str, by: &str, at: Timestamp) -> Result<bool, Error> {
        let title = title.trim();
        if title.is_empty() {
            return Err(Error::Empty("title"));
        }
        if self.title == title {
            return Ok(false);
        }
        let from = std::mem::replace(&mut self.title, title.to_owned());
        self.record("title", Some(from), Some(title.to_owned()), by, at);
        Ok(true)
    }

    /// Assign the task (trimmed, non-empty) or, with `None`, unassign it. Returns whether
    /// anything changed.
    pub fn set_assignee(
        &mut self,
        assignee: Option<&str>,
        by: &str,
        at: Timestamp,
    ) -> Result<bool, Error> {
        let assignee = match assignee.map(str::trim) {
            Some("") => return Err(Error::Empty("assignee")),
            other => other.map(str::to_owned),
        };
        if self.assignee == assignee {
            return Ok(false);
        }
        let from = std::mem::replace(&mut self.assignee, assignee.clone());
        self.record("assignee", from, assignee, by, at);
        Ok(true)
    }

    /// Set or clear the priority. Returns whether anything changed.
    pub fn set_priority(&mut self, priority: Option<i64>, by: &str, at: Timestamp) -> bool {
        if self.priority == priority {
            return false;
        }
        let from = std::mem::replace(&mut self.priority, priority);
        self.record(
            "priority",
            from.map(|p| p.to_string()),
            priority.map(|p| p.to_string()),
            by,
            at,
        );
        true
    }

    /// Set or clear the deadline. Returns whether anything changed. The history records it in
    /// milliseconds since the Unix epoch.
    pub fn set_deadline(&mut self, deadline: Option<Timestamp>, by: &str, at: Timestamp) -> bool {
        if self.deadline == deadline {
            return false;
        }
        let from = std::mem::replace(&mut self.deadline, deadline);
        self.record(
            "deadline",
            from.map(|d| d.as_millis().to_string()),
            deadline.map(|d| d.as_millis().to_string()),
            by,
            at,
        );
        true
    }

    /// Set or clear the estimate, in half working days (`1..=`[`MAX_ESTIMATE`]). Returns whether
    /// anything changed. The history records it in half-days.
    pub fn set_estimate(
        &mut self,
        estimate: Option<u32>,
        by: &str,
        at: Timestamp,
    ) -> Result<bool, Error> {
        if let Some(e) = estimate
            && !(1..=MAX_ESTIMATE).contains(&e)
        {
            return Err(Error::InvalidEstimate(e));
        }
        if self.estimate == estimate {
            return Ok(false);
        }
        let from = std::mem::replace(&mut self.estimate, estimate);
        self.record(
            "estimate",
            from.map(|e| e.to_string()),
            estimate.map(|e| e.to_string()),
            by,
            at,
        );
        Ok(true)
    }

    /// Pin the task's start to `start`, or with `None` unpin it. Returns whether anything
    /// changed. The history records it in milliseconds since the Unix epoch.
    pub fn set_pinned_start(&mut self, start: Option<Timestamp>, by: &str, at: Timestamp) -> bool {
        if self.pinned_start == start {
            return false;
        }
        let from = std::mem::replace(&mut self.pinned_start, start);
        self.record(
            "pinned_start",
            from.map(|d| d.as_millis().to_string()),
            start.map(|d| d.as_millis().to_string()),
            by,
            at,
        );
        true
    }

    /// Replace the description with `new`, as the smallest set of text edits (a diff), so that
    /// concurrent edits to other parts of the description survive the merge.
    ///
    /// Not recorded in the history: descriptions are long, and Automerge keeps every edit.
    /// Call it inside [`Document::edit`](crate::Document::edit), so the diff is taken against the
    /// document's current text (see [`CollabText`]).
    pub fn set_description(&mut self, new: &str) {
        self.description.set(new);
    }

    // --- Tags ------------------------------------------------------------------------------

    /// Add a tag. Tags are normalized: trimmed and lowercased, so `Backend` added on one peer
    /// and `backend` on another merge into one tag. Returns whether it was new.
    pub fn add_tag(&mut self, tag: &str) -> Result<bool, Error> {
        let tag = normalize_tag(tag)?;
        Ok(self.tags.insert(tag, true).is_none())
    }

    /// Remove a tag (normalized as in [`Task::add_tag`]). Returns whether it was there.
    pub fn remove_tag(&mut self, tag: &str) -> Result<bool, Error> {
        let tag = normalize_tag(tag)?;
        Ok(self.tags.remove(&tag).is_some())
    }

    // --- Dependencies ----------------------------------------------------------------------

    /// Make this task (whose URL is `this`) depend on `dep`. Returns whether it was new.
    ///
    /// Only self-dependency is checked here: a longer cycle runs through other task documents,
    /// so run [`check_dependency`] over the project's tasks first.
    pub fn add_dependency(&mut self, this: DocUrl, dep: DocUrl) -> Result<bool, Error> {
        if this == dep {
            return Err(Error::SelfDependency);
        }
        Ok(self.depends_on.insert(dep, true).is_none())
    }

    /// Drop the dependency on `dep`. Returns whether it was there.
    pub fn remove_dependency(&mut self, dep: DocUrl) -> bool {
        self.depends_on.remove(&dep).is_some()
    }

    // --- Links and meta --------------------------------------------------------------------

    /// Add a link, unless one with the same kind and reference exists. Returns whether it was
    /// added.
    pub fn add_link(&mut self, link: Link) -> Result<bool, Error> {
        if link.reference.trim().is_empty() {
            return Err(Error::Empty("link reference"));
        }
        if self
            .links
            .iter()
            .any(|l| l.kind == link.kind && l.reference == link.reference)
        {
            return Ok(false);
        }
        self.links.push(link);
        Ok(true)
    }

    /// Set a meta value. The key is trimmed and must not be empty.
    pub fn set_meta(&mut self, key: &str, value: impl Into<String>) -> Result<(), Error> {
        let key = key.trim();
        if key.is_empty() {
            return Err(Error::Empty("meta key"));
        }
        self.meta.insert(key.to_owned(), value.into());
        Ok(())
    }

    /// Remove a meta value. Returns whether it was there.
    pub fn remove_meta(&mut self, key: &str) -> bool {
        self.meta.remove(key.trim()).is_some()
    }

    // --- Claims ----------------------------------------------------------------------------

    /// Who holds a live claim at `now`. An expired lease (`until <= now`) counts as no claim.
    pub fn claim_holder(&self, now: Timestamp) -> Option<&str> {
        self.claim
            .as_ref()
            .filter(|c| c.until > now)
            .map(|c| c.by.as_str())
    }

    /// Claim the task for `by` until `until`. Renews the lease if `by` already holds it, and
    /// takes over an expired claim.
    ///
    /// This only writes the claim. Two peers may both claim while apart; Automerge keeps
    /// exactly one claim when they merge, the same on every peer. Re-reading the task after
    /// syncing and backing off if another claim won belongs to the sync/CLI layer (design §8).
    pub fn claim(&mut self, by: &str, until: Timestamp, now: Timestamp) -> Result<(), Error> {
        if until <= now {
            return Err(Error::ClaimInPast);
        }
        if let Some(claim) = &self.claim
            && claim.until > now
            && claim.by != by
        {
            return Err(Error::ClaimedBy {
                by: claim.by.clone(),
                until: claim.until,
            });
        }
        self.claim = Some(Claim {
            by: by.to_owned(),
            until,
        });
        Ok(())
    }

    /// Release `by`'s claim. Returns whether there was a claim to clear; fails if the claim is
    /// someone else's (even an expired one, which [`Task::claim`] takes over anyway).
    pub fn release(&mut self, by: &str) -> Result<bool, Error> {
        match &self.claim {
            None => Ok(false),
            Some(claim) if claim.by == by => {
                self.claim = None;
                Ok(true)
            }
            Some(claim) => Err(Error::ClaimedBy {
                by: claim.by.clone(),
                until: claim.until,
            }),
        }
    }

    // --- External links --------------------------------------------------------------------

    /// Ask for the task to be created in the external `external` on the next sync.
    /// A link that already exists keeps its key, id and base.
    ///
    /// Kept for documents written by earlier versions: externals now create items only through
    /// an explicit `taskr external publish` (design §10.3), so nothing sets this state any more.
    pub fn mark_external_pending_create(&mut self, external: &str) {
        self.external
            .entry(external.to_owned())
            .or_insert_with(ExternalLink::pending_create)
            .state = ExternalState::PendingCreate;
    }

    /// Record that the task is linked to the item `key`/`id` (at `url`) in `external`, as of
    /// `at`.
    pub fn mark_external_linked(
        &mut self,
        external: &str,
        key: impl Into<String>,
        id: impl Into<String>,
        url: Option<String>,
        at: Timestamp,
    ) {
        let link = self
            .external
            .entry(external.to_owned())
            .or_insert_with(ExternalLink::pending_create);
        link.key = Some(key.into());
        link.id = Some(id.into());
        link.url = url;
        link.state = ExternalState::Linked;
        link.synced_at = Some(at);
    }

    /// Append a history entry: `field` went from `from` to `to`, changed by `by` at `at`. For
    /// changes the setters don't record themselves (e.g. an external overwriting tags).
    pub fn record_change(
        &mut self,
        field: &str,
        from: Option<String>,
        to: Option<String>,
        by: &str,
        at: Timestamp,
    ) {
        self.record(field, from, to, by, at);
    }

    /// Replace the tags with `tags` (each normalized as in [`Task::add_tag`]). Returns whether
    /// anything changed.
    pub fn set_tags<'a>(&mut self, tags: impl IntoIterator<Item = &'a str>) -> Result<bool, Error> {
        let new = tags
            .into_iter()
            .map(|t| normalize_tag(t).map(|t| (t, true)))
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        if new == self.tags {
            return Ok(false);
        }
        self.tags = new;
        Ok(true)
    }

    /// Stop syncing with `external`, keeping the link for reference.
    pub fn mark_external_detached(&mut self, external: &str) -> Result<(), Error> {
        let link = self
            .external
            .get_mut(external)
            .ok_or_else(|| Error::UnknownExternal(external.to_owned()))?;
        link.state = ExternalState::Detached;
        Ok(())
    }
}

fn normalize_tag(tag: &str) -> Result<String, Error> {
    let tag = tag.trim();
    if tag.is_empty() {
        return Err(Error::Empty("tag"));
    }
    if tag.chars().any(|c| c.is_whitespace() || c == ',') {
        return Err(Error::InvalidTag(tag.to_owned()));
    }
    Ok(tag.to_lowercase())
}

/// Check that `task` may depend on `dep`: not itself, and no path of existing dependencies leads
/// from `dep` back to `task`. `deps_of(url)` gives a task's current dependencies (nothing for
/// unknown tasks); the caller builds it from the project's task documents.
///
/// On a cycle, [`Error::Cycle`] holds the path `task -> dep -> … -> task`.
pub fn check_dependency<I>(
    task: DocUrl,
    dep: DocUrl,
    mut deps_of: impl FnMut(DocUrl) -> I,
) -> Result<(), Error>
where
    I: IntoIterator<Item = DocUrl>,
{
    if task == dep {
        return Err(Error::SelfDependency);
    }
    // Depth-first search from `dep`, remembering how each task was reached.
    let mut came_from: BTreeMap<DocUrl, DocUrl> = BTreeMap::new();
    let mut seen = BTreeSet::from([dep]);
    let mut stack = vec![dep];
    while let Some(current) = stack.pop() {
        for next in deps_of(current) {
            if next == task {
                let mut path = vec![task, current];
                let mut at = current;
                while let Some(&prev) = came_from.get(&at) {
                    path.push(prev);
                    at = prev;
                }
                path[1..].reverse();
                path.push(task);
                return Err(Error::Cycle { path });
            }
            if seen.insert(next) {
                came_from.insert(next, current);
                stack.push(next);
            }
        }
    }
    Ok(())
}

/// A reference from a task to something outside taskr.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Link {
    pub kind: LinkKind,
    /// A commit hash, PR reference, URL or path, depending on `kind`.
    pub reference: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Reconcile, Hydrate)]
pub enum LinkKind {
    #[autosurgeon(rename = "commit")]
    Commit,
    #[autosurgeon(rename = "pr")]
    Pr,
    #[autosurgeon(rename = "url")]
    Url,
    #[autosurgeon(rename = "file")]
    File,
}

/// Someone (a person or an agent) working on the task until a deadline.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Claim {
    /// Keyed by holder: a renewal updates `until` in place, while a claim by someone else is
    /// written as a new object. Two concurrent claims therefore conflict as whole values and
    /// one wins intact, rather than merging into one holder with the other's deadline.
    #[key]
    pub by: String,
    pub until: Timestamp,
}

impl Claim {
    /// Whether `self` wins over `other` when both were written concurrently (an Automerge
    /// conflict on the task's `claim` field, after peers that claimed while apart sync).
    ///
    /// **The lowest holder name wins** (byte order); the same holder twice keeps the later
    /// `until`. The rule reads only the claims, never a clock, so every peer that holds the same
    /// changes picks the same winner, whichever value Automerge itself happens to show.
    pub fn wins_over(&self, other: &Claim) -> bool {
        (self.by.as_str(), std::cmp::Reverse(self.until))
            < (other.by.as_str(), std::cmp::Reverse(other.until))
    }
}

/// Every claim the task document `doc` holds at once: none or one normally, several when peers
/// claimed concurrently and merged (Automerge keeps all of them as a conflict). A concurrent
/// release (a `null` claim) is not a claim and is left out.
pub fn concurrent_claims(doc: &impl automerge::ReadDoc) -> Vec<Claim> {
    use automerge::{ObjType, ROOT, ScalarValue, Value};
    let Ok(values) = doc.get_all(ROOT, "claim") else {
        return Vec::new();
    };
    values
        .into_iter()
        .filter_map(|(value, id)| {
            if !matches!(value, Value::Object(ObjType::Map)) {
                return None;
            }
            let by = match doc.get(&id, "by").ok()?? {
                (Value::Scalar(s), _) => match &*s {
                    ScalarValue::Str(by) => by.to_string(),
                    _ => return None,
                },
                _ => return None,
            };
            let until = match doc.get(&id, "until").ok()?? {
                (Value::Scalar(s), _) => match &*s {
                    ScalarValue::Timestamp(t) | ScalarValue::Int(t) => Timestamp(*t),
                    _ => return None,
                },
                _ => return None,
            };
            Some(Claim { by, until })
        })
        .collect()
}

/// The claim that counts for the task document `doc`: the winner ([`Claim::wins_over`]) among
/// its [`concurrent_claims`], or `None` when it holds no claim. [`Task`]'s
/// [`Document::load`](crate::Document::load) applies it, so every reader agrees.
pub fn winning_claim(doc: &impl automerge::ReadDoc) -> Option<Claim> {
    concurrent_claims(doc)
        .into_iter()
        .reduce(|best, c| if c.wins_over(&best) { c } else { best })
}

/// The task's counterpart in one external tracker.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct ExternalLink {
    /// Human-facing key in the tracker (e.g. `PROJ-123`); unset until the item exists there.
    pub key: Option<String>,
    /// The tracker's internal id; unset until the item exists there.
    pub id: Option<String>,
    pub url: Option<String>,
    pub state: ExternalState,
    /// The external's field values as of the last sync: the base of the three-way merge.
    #[autosurgeon(missing = "Default::default")]
    pub base: BTreeMap<String, String>,
    /// When the link was last synced; unset if never.
    pub synced_at: Option<Timestamp>,
    /// Linked on purpose (`taskr external publish` or `link`) rather than imported because the
    /// item is in the external's scope. Such a link stays linked when the item leaves the scope;
    /// an imported one is detached.
    #[autosurgeon(missing = "Default::default")]
    pub explicit: bool,
}

impl ExternalLink {
    /// A link to an item not created yet.
    pub fn pending_create() -> Self {
        Self {
            key: None,
            id: None,
            url: None,
            state: ExternalState::PendingCreate,
            base: BTreeMap::new(),
            synced_at: None,
            explicit: false,
        }
    }

    /// A link to the existing item `key`/`id` (at `url`), with no base yet.
    pub fn linked(key: impl Into<String>, id: impl Into<String>, url: Option<String>) -> Self {
        Self {
            key: Some(key.into()),
            id: Some(id.into()),
            url,
            state: ExternalState::Linked,
            base: BTreeMap::new(),
            synced_at: None,
            explicit: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Reconcile, Hydrate)]
pub enum ExternalState {
    /// Linked to an existing item in the tracker.
    #[autosurgeon(rename = "linked")]
    Linked,
    /// To be created in the tracker on the next sync.
    #[autosurgeon(rename = "pending_create")]
    PendingCreate,
    /// Was linked; no longer synced.
    #[autosurgeon(rename = "detached")]
    Detached,
}

/// One recorded change to a task field.
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct HistoryEntry {
    pub at: Timestamp,
    pub by: String,
    pub field: String,
    pub from: Option<String>,
    pub to: Option<String>,
}
