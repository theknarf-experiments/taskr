//! An upstream item (a GitHub issue, a Jira issue) as pulling sees it: identity, times, whether it
//! is still open, and its mapped [`Values`]. Each service turns its own JSON into an [`Item`]
//! ([`crate::github::item`], [`crate::jira::item`]); [`crate::pull`] and the generic parts of
//! [`crate::write`] only deal in items.

use taskr_model::{DocUrl, Timestamp};

use crate::github::Issue;
use crate::jira::JiraIssue;
use crate::mirror::Values;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// What people call it: `owner/name#123`, `ABC-123`.
    pub key: String,
    /// The stable id the link stores (GitHub's `node_id`, Jira's numeric issue id): keys change
    /// when an issue moves, ids don't.
    pub id: String,
    /// Its web page.
    pub url: String,
    pub created: Timestamp,
    pub updated: Timestamp,
    /// `updated` as RFC 3339: the incremental pull's cursor.
    pub updated_at: String,
    /// Not finished upstream (an open issue; a Jira issue outside the done category).
    pub open: bool,
    /// Never imported by a pull, only linked on purpose (a pull request, unless the external
    /// includes them).
    pub excluded: bool,
    /// The task this item was published from (its hidden marker or issue property).
    pub marker: Option<DocUrl>,
    /// The mapped fields, in local terms.
    pub values: Values,
    /// The service's own JSON, for planning writes.
    pub raw: Raw,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Raw {
    Github(Box<Issue>),
    Jira(Box<JiraIssue>),
}
