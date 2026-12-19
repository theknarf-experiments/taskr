//! What every command works with: the open store, who is acting, and the selected project.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use taskr_model::{DocUrl, Project, Status, StatusCategory, Task, Timestamp, short_id};
use taskr_sync::Repo;

use crate::config::{self, Config};
use crate::error::{CliError, Result};
use crate::output::category_str;

/// How long to wait for another taskr process to release the store.
const LOCK_WAIT: Duration = Duration::from_millis(750);

#[derive(Debug)]
pub struct Ctx {
    pub repo: Arc<Repo>,
    pub config: Config,
    /// Set when the command runs inside `taskr serve` (relayed from another invocation).
    pub server: Option<Arc<crate::serve::ServerInfo>>,
    /// The name recorded as `by` in task history; `me` in filters; the holder of claims.
    pub actor: String,
    /// The clock for filters (`due:<now+3d`, `ready`) and claim leases: the current time, or
    /// `TASKR_NOW` when set (an RFC 3339 time or milliseconds since the epoch; a hidden hook for
    /// tests and scripts, read where the command runs).
    pub now: Timestamp,
    /// `--project` / `TASKR_PROJECT`, unparsed.
    project_arg: Option<String>,
    /// A relayed client's credential variables (`taskr_external::auth::relayed_vars`: GitHub
    /// tokens, Jira token, user and auth mode), looked at before this process's own. In memory
    /// only.
    pub token_env: BTreeMap<String, String>,
}

impl Ctx {
    pub fn open(project_arg: Option<String>, actor_flag: Option<&str>) -> Result<Self> {
        let config = Config::load()?;
        let actor = config::actor(actor_flag, &config);
        let repo = Repo::open_wait(config::data_dir()?, LOCK_WAIT)?;
        Ok(Self {
            repo: Arc::new(repo),
            actor,
            now: clock()?,
            config,
            server: None,
            project_arg: project_arg.filter(|p| !p.trim().is_empty()),
            token_env: BTreeMap::new(),
        })
    }

    /// Commands over a repo opened elsewhere (the board TUI's temporary store, a sync peer of
    /// a running `taskr serve`).
    pub fn with_repo(
        repo: Arc<Repo>,
        config: Config,
        actor: String,
        project_arg: Option<String>,
    ) -> Self {
        Self {
            repo,
            config,
            actor,
            now: clock().unwrap_or_else(|_| Timestamp::now()),
            server: None,
            project_arg: project_arg.filter(|p| !p.trim().is_empty()),
            token_env: BTreeMap::new(),
        }
    }

    /// A command relayed to `taskr serve`: the server's store and config, the client's project
    /// and (already resolved) name.
    pub fn relayed(
        server: Arc<crate::serve::ServerInfo>,
        project_arg: Option<String>,
        actor: String,
        token_env: BTreeMap<String, String>,
    ) -> Self {
        Self {
            repo: server.repo.clone(),
            config: server.config.clone(),
            actor,
            now: clock().unwrap_or_else(|_| Timestamp::now()),
            server: Some(server),
            project_arg: project_arg.filter(|p| !p.trim().is_empty()),
            token_env,
        }
    }

    /// A credential variable: the relayed client's, else this process's.
    pub fn token_var(&self, name: &str) -> Option<String> {
        self.token_env
            .get(name)
            .cloned()
            .or_else(|| std::env::var(name).ok())
            .filter(|v| !v.trim().is_empty())
    }

    /// Every project in the local store, by name.
    pub fn local_projects(&self) -> Result<Vec<(DocUrl, Project)>> {
        let mut projects = Vec::new();
        for url in self.repo.list()? {
            // Tasks and boards don't hydrate as projects (no key, no workflow): skip them.
            if let Ok(Some(project)) = self.repo.get::<Project>(url) {
                projects.push((url, project));
            }
        }
        projects.sort_by(|a, b| a.1.name.cmp(&b.1.name).then(a.0.cmp(&b.0)));
        Ok(projects)
    }

    /// The selected project: `--project`, else `TASKR_PROJECT`, else an error listing the local
    /// projects.
    pub fn project(&self) -> Result<ProjectCtx> {
        let Some(arg) = &self.project_arg else {
            return Err(self.with_projects(CliError::user(
                "no_project",
                "no project selected: pass --project <url> or set TASKR_PROJECT",
            ))?);
        };
        let url: DocUrl = arg.trim().parse().map_err(|e| {
            CliError::user(
                "invalid_url",
                format!("invalid project URL `{arg}`: {e} (expected automerge:…)"),
            )
        })?;
        let project = match self.repo.get::<Project>(url) {
            Ok(Some(project)) => project,
            Ok(None) => {
                return Err(self.with_projects(CliError::user(
                    "project_not_found",
                    format!("project {url} is not in the local store"),
                ))?);
            }
            Err(taskr_sync::Error::Model(_)) => {
                return Err(CliError::user(
                    "not_a_project",
                    format!("{url} is not a project document"),
                ));
            }
            Err(e) => return Err(e.into()),
        };
        Ok(ProjectCtx::new(url, project))
    }

    /// Adds the local projects to `err`, in its message and as `projects` in JSON.
    fn with_projects(&self, err: CliError) -> Result<CliError> {
        let projects = self.local_projects()?;
        let mut message = err.message.clone();
        if projects.is_empty() {
            message.push_str("\nno local projects yet: create one with `taskr project new <name>`");
        } else {
            message.push_str("\nlocal projects:");
            for (url, p) in &projects {
                message.push_str(&format!("\n  {url}  {} ({})", p.name, p.key));
            }
        }
        let list: Vec<_> = projects
            .iter()
            .map(|(url, p)| json!({"url": url.to_string(), "name": p.name, "key": p.key}))
            .collect();
        Ok(CliError { message, ..err }.with("projects", list))
    }

    /// The task document `url`, or a `not_found` error if it isn't stored locally.
    pub fn task(&self, url: DocUrl) -> Result<Task> {
        self.repo.get::<Task>(url)?.ok_or_else(|| {
            CliError::user("not_found", format!("task {url} is not in the local store"))
        })
    }

    /// Every task of the project that is stored locally.
    pub fn tasks(&self, project: &ProjectCtx) -> Result<Vec<(DocUrl, Task)>> {
        let mut tasks = Vec::new();
        for &url in project.project.tasks.keys() {
            if let Some(task) = self.repo.get::<Task>(url)? {
                tasks.push((url, task));
            }
        }
        Ok(tasks)
    }

    /// The task `input` names in the project: a short id (`TSK-4fq2`, `4fq2`) or a full URL.
    /// An ambiguous id lists its candidates.
    pub fn resolve(&self, project: &ProjectCtx, input: &str) -> Result<DocUrl> {
        match short_id::resolve(&project.project.key, project.task_urls(), input) {
            Ok(url) => Ok(url),
            Err(taskr_model::Error::Ambiguous { input, candidates }) => {
                let mut message = format!("`{input}` is ambiguous; it matches:");
                let mut list = Vec::new();
                for url in candidates {
                    let title = self
                        .repo
                        .get::<Task>(url)
                        .ok()
                        .flatten()
                        .map(|t| t.title)
                        .unwrap_or_default();
                    let id = project.short_id(url);
                    message.push_str(&format!("\n  {id}  {title}"));
                    list.push(json!({"id": id, "url": url.to_string(), "title": title}));
                }
                Err(CliError::user("ambiguous", message).with("candidates", list))
            }
            Err(
                taskr_model::Error::NotFound(input) | taskr_model::Error::InvalidShortId(input),
            ) if input.contains('#') => self.resolve_external_key(project, &input),
            Err(taskr_model::Error::NotFound(input)) => Err(CliError::user(
                "not_found",
                format!(
                    "no task in project {} matches `{input}`",
                    project.project.name
                ),
            )),
            Err(e) => Err(e.into()),
        }
    }
}

impl Ctx {
    /// The task linked to the external item `key` (`owner/name#123`, design §4.5).
    fn resolve_external_key(&self, project: &ProjectCtx, key: &str) -> Result<DocUrl> {
        let key = key.trim();
        for (url, task) in self.tasks(project)? {
            if task.external.values().any(|l| {
                l.key
                    .as_deref()
                    .is_some_and(|k| k.eq_ignore_ascii_case(key))
            }) {
                return Ok(url);
            }
        }
        Err(CliError::user(
            "not_found",
            format!(
                "no task in project {} matches `{key}`",
                project.project.name
            ),
        ))
    }
}

/// The current time, or `TASKR_NOW` (see [`Ctx::now`]).
fn clock() -> Result<Timestamp> {
    let Some(value) = std::env::var("TASKR_NOW")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        return Ok(Timestamp::now());
    };
    let value = value.trim();
    if let Ok(ms) = value.parse::<i64>() {
        return Ok(Timestamp(ms));
    }
    value
        .parse::<jiff::Timestamp>()
        .map(|t| Timestamp(t.as_millisecond()))
        .map_err(|_| {
            CliError::usage(format!(
                "invalid TASKR_NOW `{value}`: use an RFC 3339 time or milliseconds since the epoch"
            ))
        })
}

/// The selected project, with its tasks' short ids.
#[derive(Debug)]
pub struct ProjectCtx {
    pub url: DocUrl,
    pub project: Project,
    short: BTreeMap<DocUrl, String>,
}

impl ProjectCtx {
    pub fn new(url: DocUrl, project: Project) -> Self {
        let short = short_id::short_ids(&project.key, project.tasks.keys().copied());
        Self {
            url,
            project,
            short,
        }
    }

    pub fn task_urls(&self) -> impl Iterator<Item = DocUrl> + '_ {
        self.project.tasks.keys().copied()
    }

    /// The task's short id in this project; the full URL for a task outside it.
    pub fn short_id(&self, url: DocUrl) -> String {
        self.short
            .get(&url)
            .cloned()
            .unwrap_or_else(|| url.to_string())
    }

    /// The category of the status `id`, if the workflow still has it.
    pub fn category(&self, id: &str) -> Option<StatusCategory> {
        self.project.status(id).map(|s| s.category)
    }

    /// The first status in `category`, or an error naming the category.
    pub fn first_in(&self, category: StatusCategory) -> Result<&Status> {
        self.project.statuses_in(category).next().ok_or_else(|| {
            CliError::user(
                "no_status_in_category",
                format!(
                    "the workflow has no `{}` status; add one with `taskr workflow add`",
                    category_str(category)
                ),
            )
            .with("category", category_str(category))
        })
    }

    /// Turns an unknown-status error into one that lists the valid statuses.
    pub fn status_error(&self, e: CliError) -> CliError {
        if e.kind != "unknown_status" {
            return e;
        }
        let valid: Vec<&str> = self
            .project
            .workflow
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        CliError {
            message: format!("{}; valid statuses: {}", e.message, valid.join(", ")),
            ..e
        }
        .with("valid", valid)
    }
}
