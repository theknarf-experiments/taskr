//! A direct evaluator for filters: the same semantics as the lowered Datalog plus the prelude,
//! computed in plain Rust over the documents. It exists because starting a dep2 engine for one
//! `taskr list` costs far more than the query; the tests check it against the engine on
//! generated backlogs.

use std::collections::{BTreeSet, HashMap};

use taskr_filter::{Category, Compare, Filter, Flag, Op, Predicate, Who};
use taskr_model::{DocUrl, Project, StatusCategory, Task, Timestamp};

use crate::facts::Doc;
use crate::rows::{Rows, TASK_COLUMNS, task_row};
use crate::{Error, parse_filter};

/// Evaluates filters over a fixed set of documents.
#[derive(Debug)]
pub struct Evaluator<'a> {
    projects: HashMap<DocUrl, &'a Project>,
    tasks: HashMap<DocUrl, &'a Task>,
    now: i64,
    me: Option<&'a str>,
}

impl<'a> Evaluator<'a> {
    pub fn new(
        docs: impl IntoIterator<Item = &'a (DocUrl, Doc)>,
        now: Timestamp,
        me: Option<&'a str>,
    ) -> Self {
        let mut eval = Self {
            projects: HashMap::new(),
            tasks: HashMap::new(),
            now: now.as_millis(),
            me,
        };
        for (url, doc) in docs {
            match doc {
                Doc::Project(p) => {
                    eval.projects.insert(*url, p);
                }
                Doc::Task(t) => {
                    eval.tasks.insert(*url, t);
                }
                Doc::Board(_) => {}
            }
        }
        eval
    }

    /// The URLs of the tasks `filter` matches.
    pub fn matches(&self, filter: &Filter) -> BTreeSet<DocUrl> {
        self.tasks
            .iter()
            .filter(|(url, task)| {
                filter
                    .terms
                    .iter()
                    .all(|term| self.predicate(url, task, &term.predicate) != term.negated)
            })
            .map(|(url, _)| *url)
            .collect()
    }

    /// The tasks `filter` matches, as [`crate::LiveEngine::tasks`] gives them.
    pub fn rows(&self, filter: &Filter) -> Rows {
        let rows = self
            .matches(filter)
            .into_iter()
            .map(|url| {
                let task = self.tasks.get(&url).copied();
                let project = task.and_then(|t| self.projects.get(&t.project).copied());
                task_row(&url.to_string(), task, project)
            })
            .collect();
        Rows::new(TASK_COLUMNS.iter().map(|c| (*c).to_owned()).collect(), rows)
    }

    /// `category_of`.
    fn category(&self, task: &Task) -> Option<StatusCategory> {
        self.projects
            .get(&task.project)?
            .status(&task.status)
            .map(|s| s.category)
    }

    /// `done`: only known tasks can be done.
    fn done(&self, url: &DocUrl) -> bool {
        self.tasks.get(url).is_some_and(|t| {
            matches!(
                self.category(t),
                Some(StatusCategory::Done | StatusCategory::Cancelled)
            )
        })
    }

    fn blocked(&self, task: &Task) -> bool {
        task.depends_on.keys().any(|d| !self.done(d))
    }

    fn claimed(&self, task: &Task) -> bool {
        task.claim
            .as_ref()
            .is_some_and(|c| c.until.as_millis() > self.now)
    }

    fn flag(&self, url: &DocUrl, task: &Task, flag: Flag) -> bool {
        match flag {
            Flag::Done => self.done(url),
            Flag::Open => !self.done(url),
            Flag::Blocked => self.blocked(task),
            Flag::Claimed => self.claimed(task),
            Flag::Ready => !self.done(url) && !self.blocked(task) && !self.claimed(task),
        }
    }

    fn who(&self, who: &Who, actual: Option<&str>) -> bool {
        match who {
            Who::Me => self.me.is_some() && actual == self.me,
            Who::Nobody => actual.is_none(),
            Who::Name(name) => actual == Some(name.as_str()),
        }
    }

    fn time(&self, value: Option<i64>, compare: &Compare<taskr_filter::Time>) -> bool {
        match (compare, value) {
            (Compare::Unset, v) => v.is_none(),
            (Compare::Op(..), None) => false,
            (Compare::Op(op, time), Some(v)) => {
                let (lo, hi) = time.bounds(*op, self.now);
                lo.is_none_or(|lo| v >= lo) && hi.is_none_or(|hi| v < hi)
            }
        }
    }

    fn predicate(&self, url: &DocUrl, task: &Task, predicate: &Predicate) -> bool {
        match predicate {
            Predicate::Status(s) => s.iter().any(|s| task.status == s.value),
            Predicate::Category(c) => {
                let actual = self.category(task).map(category);
                c.iter().any(|c| Some(c.value) == actual)
            }
            Predicate::Tag(tags) => tags.iter().any(|t| task.tags.contains_key(&t.value)),
            Predicate::Project(keys) => {
                let key = self.projects.get(&task.project).map(|p| p.key.as_str());
                keys.iter().any(|k| Some(k.value.as_str()) == key)
            }
            Predicate::Assignee(who) => who
                .iter()
                .any(|w| self.who(&w.value, task.assignee.as_deref())),
            Predicate::ClaimedBy(who) => {
                let holder = task
                    .claim
                    .as_ref()
                    .filter(|c| c.until.as_millis() > self.now)
                    .map(|c| c.by.as_str());
                holder.is_some() && who.iter().any(|w| self.who(&w.value, holder))
            }
            Predicate::Priority(cmps) => cmps.iter().any(|c| match (&c.value, task.priority) {
                (Compare::Unset, p) => p.is_none(),
                (Compare::Op(..), None) => false,
                (Compare::Op(op, n), Some(p)) => match op {
                    Op::Eq => p == *n,
                    Op::Lt => p < *n,
                    Op::Le => p <= *n,
                    Op::Gt => p > *n,
                    Op::Ge => p >= *n,
                },
            }),
            Predicate::Due(cmps) => {
                let deadline = task.deadline.map(Timestamp::as_millis);
                cmps.iter().any(|c| self.time(deadline, &c.value))
            }
            Predicate::Created(cmps) => {
                let created = Some(task.created_at.as_millis());
                cmps.iter().any(|c| self.time(created, &c.value))
            }
            Predicate::Flag(flag, wanted) => {
                let actual = self.flag(url, task, *flag);
                wanted.iter().any(|w| w.value == actual)
            }
            Predicate::Text(text) => {
                let needle = text.value.to_lowercase();
                task.title.to_lowercase().contains(&needle)
                    || task.description.as_str().to_lowercase().contains(&needle)
            }
        }
    }
}

fn category(c: StatusCategory) -> Category {
    match c {
        StatusCategory::Todo => Category::Todo,
        StatusCategory::Active => Category::Active,
        StatusCategory::Done => Category::Done,
        StatusCategory::Cancelled => Category::Cancelled,
    }
}

/// Evaluate filter shorthand over `docs` directly: the fast path for one-shot listing. Same
/// rows as [`crate::query_once`] with [`crate::Query::Filter`].
pub fn query(
    docs: &[(DocUrl, Doc)],
    now: Timestamp,
    me: Option<&str>,
    filter: &str,
) -> Result<Rows, Error> {
    let filter = parse_filter(filter)?;
    Ok(Evaluator::new(docs, now, me).rows(&filter))
}
