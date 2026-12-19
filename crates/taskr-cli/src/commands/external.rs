//! `taskr external …` (design §10): connect the project to GitHub or Jira, pull issues one way, and
//! the explicit commands that write to them.
//!
//! Only `publish`, `push` and `comment` write to an external. Each prints what it changes; with
//! `--dry-run` it reads what it needs and stops there. `sync`, `diff` and `link` only read;
//! `add`, `list`, `show`, `remove`, `status` and `unlink` don't touch the network at all.

use std::sync::Mutex;

use serde_json::{Value, json};
use taskr_external::http::Client;
use taskr_external::mirror::{self, Field};
use taskr_external::pull::{self, PullOptions, PullReport};
use taskr_external::tracker::connect;
use taskr_external::{
    ExternalConfig, GithubConfig, Item, JiraConfig, Service, Tracker, jira, write,
};
use taskr_model::{DocUrl, ExternalState, Project, Task, Timestamp};
use taskr_sync::Repo;

use crate::cli::{ExternalAddArgs, ExternalCommand, ExternalKind};
use crate::context::{Ctx, ProjectCtx};
use crate::dates;
use crate::error::{CliError, Result};
use crate::output::{Report, Style, paint};

/// One pull at a time per process: relayed `taskr external sync` and `serve`'s timer share it.
static PULLING: Mutex<()> = Mutex::new(());

pub fn run(ctx: &Ctx, cmd: ExternalCommand) -> Result<Report> {
    match cmd {
        ExternalCommand::Add(args) => add(ctx, *args),
        ExternalCommand::List => list(ctx),
        ExternalCommand::Show { name } => show(ctx, &name),
        ExternalCommand::Remove { name } => remove(ctx, &name),
        ExternalCommand::Sync { name, full } => sync(ctx, name.as_deref(), full),
        ExternalCommand::Status { id } => status(ctx, id.as_deref()),
        ExternalCommand::Diff { id, name } => diff(ctx, &id, name.as_deref()),
        ExternalCommand::Push {
            id,
            name,
            fields,
            dry_run,
        } => push(ctx, &id, name.as_deref(), &fields, dry_run),
        ExternalCommand::Publish {
            id,
            to,
            labels,
            dry_run,
        } => publish(ctx, &id, &to, labels, dry_run),
        ExternalCommand::Link { id, issue, dry_run } => link(ctx, &id, &issue, dry_run),
        ExternalCommand::Unlink { id, name } => unlink(ctx, &id, &name),
        ExternalCommand::Comment { id, args, dry_run } => comment(ctx, &id, &args, dry_run),
    }
}

/// A client for `cfg`'s API with credentials found as design §10.1 says (the relayed client's
/// environment first).
fn client(ctx: &Ctx, cfg: &ExternalConfig) -> Result<Client> {
    Ok(connect(cfg, |var| ctx.token_var(var))?)
}

fn config(pc: &ProjectCtx, name: &str) -> Result<ExternalConfig> {
    ExternalConfig::of(&pc.project, name).map_err(|e| match e {
        taskr_external::Error::UnknownExternal(_) => unknown_external(pc, name),
        other => other.into(),
    })
}

fn unknown_external(pc: &ProjectCtx, name: &str) -> CliError {
    let names: Vec<&str> = pc.project.externals.keys().map(String::as_str).collect();
    let hint = if names.is_empty() {
        "the project has no externals; add one with `taskr external add`".to_owned()
    } else {
        format!("the project's externals: {}", names.join(", "))
    };
    CliError::user(
        "unknown_external",
        format!("the project has no external named `{name}`; {hint}"),
    )
    .with("externals", names)
}

/// The external a task command means: `name`, else the only one the task is linked to.
fn external_of(
    pc: &ProjectCtx,
    task: &Task,
    name: Option<&str>,
) -> Result<(String, ExternalConfig)> {
    let name = match name {
        Some(n) => n.to_owned(),
        None => write::only_linked(task)?,
    };
    let cfg = config(pc, &name)?;
    Ok((name, cfg))
}

fn id(pc: &ProjectCtx, url: DocUrl) -> String {
    paint(&pc.short_id(url), Style::Id)
}

/// A value for one line of output: quoted, first line only, at most 60 characters.
fn short(value: &str) -> String {
    if value.is_empty() {
        return "(none)".to_owned();
    }
    let first = value.lines().next().unwrap_or("");
    let mut out: String = first.chars().take(60).collect();
    if out.len() < first.len() || value.lines().nth(1).is_some() {
        out.push('…');
    }
    format!("{out:?}")
}

/// A field value for people: the deadline as a date.
fn shown(field: Field, value: &str) -> String {
    if field == Field::Deadline
        && let Ok(ms) = value.parse::<i64>()
    {
        return dates::human(Timestamp(ms));
    }
    short(value)
}

// --- add / list / show / remove ------------------------------------------------------------------

fn invalid(message: impl Into<String>) -> CliError {
    CliError::user("external_config", message.into())
}

/// Rejects the flags of the other kind.
fn only_for(kind: &str, flags: &[(&str, bool)]) -> Result<()> {
    let given: Vec<&str> = flags
        .iter()
        .filter(|(_, set)| *set)
        .map(|(f, _)| *f)
        .collect();
    if given.is_empty() {
        Ok(())
    } else {
        Err(invalid(format!(
            "{} {} only for {kind} externals",
            given.join(", "),
            if given.len() == 1 { "is" } else { "are" }
        )))
    }
}

fn github_config(args: &ExternalAddArgs) -> Result<GithubConfig> {
    only_for(
        "jira",
        &[
            ("--url", args.url.is_some()),
            ("--key", args.key.is_some()),
            ("--jql", args.jql.is_some()),
            ("--status-map", !args.status_map.is_empty()),
            ("--issue-type", args.issue_type.is_some()),
            ("--deployment", args.deployment.is_some()),
        ],
    )?;
    let repo = args
        .repo
        .as_deref()
        .ok_or_else(|| invalid("a github external needs --repo owner/name"))?;
    let mut cfg = GithubConfig::new(repo)?;
    if let Some(host) = args.host.as_deref().filter(|h| !h.trim().is_empty()) {
        cfg.host = host.trim().to_owned();
    }
    cfg.api_url = args.api_url.clone().filter(|u| !u.trim().is_empty());
    cfg.query = args.query.clone().filter(|q| !q.trim().is_empty());
    cfg.include_closed = args.include_closed;
    cfg.include_prs = args.include_prs;
    for spec in &args.status_labels {
        cfg.add_status_label(spec)?;
    }
    Ok(cfg)
}

fn jira_config(args: &ExternalAddArgs) -> Result<JiraConfig> {
    only_for(
        "github",
        &[
            ("--repo", args.repo.is_some()),
            ("--host", args.host.is_some()),
            ("--query", args.query.is_some()),
            ("--include-prs", args.include_prs),
            ("--status-label", !args.status_labels.is_empty()),
            ("--api-url", args.api_url.is_some()),
        ],
    )?;
    let (Some(url), Some(key)) = (args.url.as_deref(), args.key.as_deref()) else {
        return Err(invalid(
            "a jira external needs --url (the site, e.g. https://acme.atlassian.net) and --key \
             (the Jira project key, e.g. ABC)",
        ));
    };
    let mut cfg = JiraConfig::new(url, key)?;
    if let Some(d) = &args.deployment {
        cfg.deployment = taskr_external::config::Deployment::parse(d)?;
    }
    if let Some(jql) = args.jql.as_deref().filter(|q| !q.trim().is_empty()) {
        jira::check_jql(jql)?;
        cfg.jql = Some(jql.trim().to_owned());
    }
    cfg.include_closed = args.include_closed;
    cfg.issue_type = args.issue_type.clone().filter(|t| !t.trim().is_empty());
    for spec in &args.status_map {
        cfg.add_status(spec)?;
    }
    Ok(cfg)
}

fn add(ctx: &Ctx, args: ExternalAddArgs) -> Result<Report> {
    let pc = ctx.project()?;
    let name = args.name.trim().to_owned();
    if name.is_empty() || name.contains(|c: char| c.is_whitespace() || c == ':') {
        return Err(CliError::user(
            "invalid_input",
            format!("invalid external name `{name}`: no spaces or `:`"),
        ));
    }
    if pc.project.externals.contains_key(&name) && !args.force {
        return Err(CliError::user(
            "external_exists",
            format!("the project already has an external named `{name}` (--force replaces it)"),
        ));
    }
    let cfg = match args.kind {
        ExternalKind::Github => ExternalConfig::Github(github_config(&args)?),
        ExternalKind::Jira => ExternalConfig::Jira(jira_config(&args)?),
    };
    cfg.validate(&pc.project)?;
    let external = cfg.to_external();
    ctx.repo.edit::<Project, _>(pc.url, |p| {
        p.externals.insert(name.clone(), external);
        Ok(())
    })?;
    let site = match &cfg {
        ExternalConfig::Github(c) if c.host == taskr_external::config::GITHUB_COM => {
            "GitHub".to_owned()
        }
        ExternalConfig::Github(c) => format!("GitHub at {}", c.host),
        ExternalConfig::Jira(c) => format!("Jira {}", c.deployment.name()),
    };
    let human = format!(
        "Added external {} → {} ({site}). Pull its issues with `taskr external sync {name}`.",
        paint(&name, Style::Bold),
        match &cfg {
            ExternalConfig::Github(c) => c.full_name(),
            ExternalConfig::Jira(c) => c.scope(),
        },
    );
    Ok(Report::new(external_json(&name, &cfg, None), human))
}

fn external_json(name: &str, cfg: &ExternalConfig, linked: Option<usize>) -> Value {
    let mut v = match cfg {
        ExternalConfig::Github(c) => json!({
            "name": name,
            "kind": taskr_external::GITHUB,
            "repo": c.full_name(),
            "host": c.host,
            "api_url": c.api_base(),
            "query": c.query,
            "include_closed": c.include_closed,
            "include_prs": c.include_prs,
            "status_labels": c.status_labels,
        }),
        ExternalConfig::Jira(c) => json!({
            "name": name,
            "kind": taskr_external::JIRA,
            "url": c.url,
            "project": c.project,
            "deployment": c.deployment.name(),
            "jql": c.jql,
            "include_closed": c.include_closed,
            "issue_type": c.issue_type(),
            "status_map": c.status_map,
            "cancelled_resolutions": c.cancelled_resolutions,
        }),
    };
    if let Some(n) = linked {
        v["linked_tasks"] = json!(n);
    }
    v
}

fn list(ctx: &Ctx) -> Result<Report> {
    let pc = ctx.project()?;
    let mut rows = Vec::new();
    let mut human = String::new();
    for (name, external) in &pc.project.externals {
        match ExternalConfig::from_external(name, external) {
            Ok(cfg) => {
                let extra = match &cfg {
                    ExternalConfig::Github(c) => c.query.clone(),
                    ExternalConfig::Jira(c) => c.jql.clone(),
                };
                human.push_str(&format!(
                    "{}  {}  {}{}\n",
                    paint(name, Style::Bold),
                    cfg.service().kind(),
                    cfg.scope(),
                    extra.map(|q| format!("  ({q})")).unwrap_or_default()
                ));
                rows.push(external_json(name, &cfg, None));
            }
            Err(_) => {
                human.push_str(&format!("{name}  {} (not supported)\n", external.kind));
                rows.push(json!({"name": name, "kind": external.kind}));
            }
        }
    }
    if rows.is_empty() {
        human = "No externals. Add one with `taskr external add <name> github --repo owner/name` \
                 or `taskr external add <name> jira --url <site> --key <KEY>`."
            .to_owned();
    }
    Ok(Report::new(json!({ "externals": rows }), human.trim_end()))
}

fn show(ctx: &Ctx, name: &str) -> Result<Report> {
    let pc = ctx.project()?;
    let cfg = config(&pc, name)?;
    let linked = ctx
        .tasks(&pc)?
        .iter()
        .filter(|(_, t)| {
            t.external
                .get(name)
                .is_some_and(|l| l.state == ExternalState::Linked)
        })
        .count();
    let mut human = format!("{}  {}\n", paint(name, Style::Bold), cfg.service().kind());
    let mut line = |k: &str, v: &dyn std::fmt::Display| human.push_str(&format!("  {k:<15} {v}\n"));
    match &cfg {
        ExternalConfig::Github(c) => {
            line("repo", &c.full_name());
            line("host", &c.host);
            line("api", &c.api_base());
            if let Some(q) = &c.query {
                line("query", q);
            }
            line("include closed", &c.include_closed);
            line("include PRs", &c.include_prs);
            for (label, status) in &c.status_labels {
                line("status label", &format!("{label} → {status}"));
            }
        }
        ExternalConfig::Jira(c) => {
            line("site", &c.url);
            line("project", &c.project);
            line("deployment", &c.deployment.name());
            if let Some(q) = &c.jql {
                line("jql", q);
            }
            line("include closed", &c.include_closed);
            line("issue type", &c.issue_type());
            for (jira_status, status) in &c.status_map {
                line("status", &format!("{jira_status} → {status}"));
            }
            if let Some(list) = &c.cancelled_resolutions {
                line("cancelled as", &list.join(", "));
            }
        }
    }
    line("linked tasks", &linked);
    Ok(Report::new(
        external_json(name, &cfg, Some(linked)),
        human.trim_end(),
    ))
}

fn remove(ctx: &Ctx, name: &str) -> Result<Report> {
    let pc = ctx.project()?;
    if !pc.project.externals.contains_key(name) {
        return Err(unknown_external(&pc, name));
    }
    // Its tasks stay; their links are kept for reference, detached.
    let mut detached = 0;
    for (url, task) in ctx.tasks(&pc)? {
        if task
            .external
            .get(name)
            .is_some_and(|l| l.state != ExternalState::Detached)
        {
            ctx.repo
                .edit::<Task, _>(url, |t| t.mark_external_detached(name))?;
            detached += 1;
        }
    }
    ctx.repo.edit::<Project, _>(pc.url, |p| {
        p.externals.remove(name);
        Ok(())
    })?;
    Ok(Report::new(
        json!({"removed": name, "detached": detached}),
        format!("Removed external {name}; {detached} task(s) keep their link, detached."),
    ))
}

// --- sync / status ------------------------------------------------------------------------------

/// Whether taskr can pull externals of this `kind`.
pub fn is_supported(kind: &str) -> bool {
    Service::of_kind(kind).is_some()
}

/// Pulls every external of `project` (or just `only`), one at a time per process.
pub fn pull_project(
    repo: &Repo,
    project: DocUrl,
    only: Option<&str>,
    full: bool,
    now: Timestamp,
    token_var: impl Fn(&str) -> Option<String>,
) -> Result<Vec<PullReport>> {
    let p = repo
        .get::<Project>(project)?
        .ok_or_else(|| CliError::user("project_not_found", format!("no project {project}")))?;
    let names: Vec<String> = match only {
        Some(name) => vec![name.to_owned()],
        None => p
            .externals
            .iter()
            .filter(|(_, e)| is_supported(&e.kind))
            .map(|(n, _)| n.clone())
            .collect(),
    };
    let _one_at_a_time = PULLING.lock().unwrap_or_else(|e| e.into_inner());
    let mut reports = Vec::new();
    for name in names {
        let cfg = ExternalConfig::of(&p, &name)?;
        let client = connect(&cfg, &token_var)?;
        reports.push(pull::sync(
            repo,
            project,
            &name,
            &client,
            &PullOptions { full, now },
        )?);
    }
    Ok(reports)
}

/// A pull's report as one line for people.
pub fn report_line(r: &PullReport) -> String {
    let mut line = format!(
        "{} ({}): {} created, {} updated, {} detached, {} unchanged",
        r.external, r.repo, r.created, r.updated, r.detached, r.unchanged
    );
    if r.skipped > 0 {
        line.push_str(&format!(", {} skipped", r.skipped));
    }
    if r.not_modified {
        line.push_str(" (no changes upstream)");
    }
    line
}

fn sync(ctx: &Ctx, name: Option<&str>, full: bool) -> Result<Report> {
    let pc = ctx.project()?;
    if let Some(name) = name {
        config(&pc, name)?;
    } else if !pc.project.externals.values().any(|e| is_supported(&e.kind)) {
        return Err(CliError::user(
            "no_externals",
            "the project has no externals; add one with `taskr external add`",
        ));
    }
    let reports = pull_project(&ctx.repo, pc.url, name, full, ctx.now, |v| ctx.token_var(v))?;
    // Imports lengthen short ids: recompute them.
    let pc = ctx.project()?;
    let mut human = String::new();
    let mut out = Vec::new();
    for r in &reports {
        human.push_str(&report_line(r));
        human.push('\n');
        let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
        if let Some(tasks) = v.get_mut("tasks").and_then(Value::as_array_mut) {
            for (t, change) in tasks.iter_mut().zip(&r.tasks) {
                let url: Option<DocUrl> = change.url.parse().ok();
                if let Some(url) = url {
                    t["id"] = json!(pc.short_id(url));
                    let title = ctx.task(url).map(|t| t.title).unwrap_or_default();
                    human.push_str(&format!(
                        "  {:<8}  {}  {}  {title}{}\n",
                        change.action,
                        id(&pc, url),
                        change.key,
                        if change.overwrote.is_empty() {
                            String::new()
                        } else {
                            format!("  (overwrote local {})", change.overwrote.join(", "))
                        }
                    ));
                }
            }
        }
        out.push(v);
    }
    Ok(Report::new(json!({ "externals": out }), human.trim_end()))
}

fn status(ctx: &Ctx, only: Option<&str>) -> Result<Report> {
    let pc = ctx.project()?;
    let tasks: Vec<(DocUrl, Task)> = match only {
        Some(input) => {
            let url = ctx.resolve(&pc, input)?;
            vec![(url, ctx.task(url)?)]
        }
        None => ctx.tasks(&pc)?,
    };
    let mut rows = Vec::new();
    let mut human = String::new();
    for (url, task) in &tasks {
        for (name, link) in &task.external {
            let differs: Vec<&str> = if link.state == ExternalState::Linked {
                mirror::differs_locally(task, &link.base)
                    .into_iter()
                    .map(Field::name)
                    .collect()
            } else {
                Vec::new()
            };
            let state = state_str(link.state);
            human.push_str(&format!(
                "{}  {name}  {}  {state}{}{}  {}\n",
                id(&pc, *url),
                link.key.as_deref().unwrap_or("-"),
                link.synced_at
                    .map(|t| format!("  synced {}", dates::human(t)))
                    .unwrap_or_default(),
                if differs.is_empty() {
                    String::new()
                } else {
                    format!("  differs locally: {}", differs.join(", "))
                },
                task.title
            ));
            rows.push(json!({
                "id": pc.short_id(*url),
                "url": url.to_string(),
                "title": task.title,
                "external": name,
                "key": link.key,
                "issue_url": link.url,
                "state": state,
                "synced_at": link.synced_at.map(dates::rfc3339),
                "differs_locally": differs,
            }));
        }
    }
    if rows.is_empty() {
        human = match only {
            Some(_) => "The task is not linked to any external.".to_owned(),
            None => "No task is linked to an external.".to_owned(),
        };
    }
    Ok(Report::new(json!({ "links": rows }), human.trim_end()))
}

pub fn state_str(state: ExternalState) -> &'static str {
    match state {
        ExternalState::Linked => "linked",
        ExternalState::PendingCreate => "pending_create",
        ExternalState::Detached => "detached",
    }
}

// --- diff / push -------------------------------------------------------------------------------

/// The task, its external, and its issue as the external has it now.
struct Live {
    pc: ProjectCtx,
    url: DocUrl,
    task: Task,
    name: String,
    cfg: ExternalConfig,
    client: Client,
    item: Item,
}

impl Live {
    fn tracker(&self) -> Tracker<'_> {
        Tracker::new(self.cfg.clone(), &self.client)
    }
}

fn live(ctx: &Ctx, input: &str, name: Option<&str>) -> Result<Live> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, input)?;
    let task = ctx.task(url)?;
    let (name, cfg) = external_of(&pc, &task, name)?;
    let link = write::linked(&task, &name)?;
    let client = client(ctx, &cfg)?;
    let item = Tracker::new(cfg.clone(), &client).fetch(
        &pc.project,
        link.key.as_deref().unwrap_or(""),
        link.id.as_deref().unwrap_or(""),
    )?;
    Ok(Live {
        pc,
        url,
        task,
        name,
        cfg,
        client,
        item,
    })
}

fn diff(ctx: &Ctx, input: &str, name: Option<&str>) -> Result<Report> {
    let l = live(ctx, input, name)?;
    let link = &l.task.external[&l.name];
    let fields = write::diff(&l.task, link, &l.item.values);
    let service = l.cfg.service();
    let upstream = service.kind();
    let mut human = format!("{} ↔ {}  {}\n", id(&l.pc, l.url), l.item.key, l.item.url);
    for f in &fields {
        let field = Field::parse(f.field).unwrap_or(Field::Title);
        if !f.differs && !f.changed_upstream {
            human.push_str(&format!("  {:<12} same\n", f.field));
            continue;
        }
        let why = match (f.changed_locally, f.changed_upstream) {
            (true, true) => format!("changed on both sides; the next pull takes {service}'s"),
            (true, false) => "changed locally; `taskr external push` sends it".to_owned(),
            (false, true) => format!("changed on {service}; the next pull takes it"),
            (false, false) => "differs".to_owned(),
        };
        human.push_str(&format!(
            "  {:<12} local {}  {upstream} {}  ({why})\n",
            f.field,
            shown(field, &f.local),
            shown(field, &f.upstream)
        ));
    }
    Ok(Report::new(
        json!({
            "id": l.pc.short_id(l.url),
            "external": l.name,
            "key": l.item.key,
            "issue_url": l.item.url,
            "fields": fields,
        }),
        human.trim_end(),
    ))
}

/// The fields named, or `None` for the default: every field the service takes.
fn parse_fields(names: &[String]) -> Result<Option<Vec<Field>>> {
    if names.is_empty() {
        return Ok(None);
    }
    names
        .iter()
        .filter(|n| !n.trim().is_empty())
        .map(|n| {
            Field::parse(n).ok_or_else(|| {
                CliError::user(
                    "invalid_field",
                    format!(
                        "unknown field `{n}`: use title, description, status, tags, assignee or \
                         deadline"
                    ),
                )
            })
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

fn push(
    ctx: &Ctx,
    input: &str,
    name: Option<&str>,
    fields: &[String],
    dry_run: bool,
) -> Result<Report> {
    let fields = parse_fields(fields)?;
    let l = live(ctx, input, name)?;
    let tracker = l.tracker();
    let fields = fields.unwrap_or_else(|| tracker.pushable());
    let plan = tracker.plan_push(&l.pc.project, &l.task, &l.item, &fields)?;
    let mut human = String::new();
    let verb = if dry_run { "Would push" } else { "Pushing" };
    if plan.is_empty() {
        human.push_str(&format!(
            "Nothing to push: {} matches {} in the chosen fields.\n",
            id(&l.pc, l.url),
            plan.key
        ));
    } else {
        human.push_str(&format!("{verb} {} → {}:\n", id(&l.pc, l.url), plan.key));
        for c in &plan.changes {
            let field = Field::parse(c.field).unwrap_or(Field::Title);
            human.push_str(&format!(
                "  {:<12} {} → {}{}\n",
                c.field,
                shown(field, &c.from),
                shown(field, &c.to),
                c.note
                    .as_deref()
                    .map(|n| format!("  ({n})"))
                    .unwrap_or_default()
            ));
        }
    }
    for c in &plan.skipped {
        human.push_str(&format!(
            "  {:<12} not sent: {}\n",
            c.field,
            c.note.as_deref().unwrap_or("")
        ));
    }
    let mut pushed = false;
    if !dry_run && !plan.is_empty() {
        let item = tracker.push(&l.pc.project, &plan)?;
        write::absorb_item(
            &ctx.repo,
            l.url,
            &l.pc.project,
            &l.name,
            &item,
            false,
            ctx.now,
        )?;
        pushed = true;
        human.push_str("Done.");
    }
    Ok(Report::new(
        json!({
            "id": l.pc.short_id(l.url),
            "external": l.name,
            "key": plan.key,
            "dry_run": dry_run,
            "pushed": pushed,
            "changes": plan.changes,
            "skipped": plan.skipped,
            "request": plan.request,
        }),
        human.trim_end(),
    ))
}

// --- publish / link / unlink / comment ------------------------------------------------------------

/// The title, body and labels of a create request (GitHub's, or Jira's `fields`).
fn request_parts(request: &Value) -> (String, String, Option<Vec<String>>) {
    let fields = request.get("fields").unwrap_or(request);
    let text = |a: &str, b: &str| {
        fields
            .get(a)
            .or_else(|| fields.get(b))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let labels = fields.get("labels").and_then(Value::as_array).map(|l| {
        l.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    (
        text("title", "summary"),
        text("body", "description"),
        labels,
    )
}

fn publish(ctx: &Ctx, input: &str, to: &str, labels: bool, dry_run: bool) -> Result<Report> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, input)?;
    let task = ctx.task(url)?;
    let cfg = config(&pc, to)?;
    if let Some(link) = task
        .external
        .get(to)
        .filter(|l| l.state == ExternalState::Linked)
    {
        return Err(CliError::user(
            "already_linked",
            format!(
                "{} is already linked to {} through `{to}`",
                pc.short_id(url),
                link.key.as_deref().unwrap_or("an issue")
            ),
        ));
    }
    let client = client(ctx, &cfg)?;
    let tracker = Tracker::new(cfg.clone(), &client);
    let plan = tracker.plan_publish(&pc.project, url, &task, labels)?;
    let mut human = String::new();
    match &plan.existing {
        Some(item) => human.push_str(&format!(
            "{} was already published as {} (found by its marker); {}linking it.\n",
            id(&pc, url),
            item.key,
            if dry_run { "would be " } else { "" }
        )),
        None => {
            let (title, body, labels) = request_parts(&plan.request);
            human.push_str(&format!(
                "{} {} as a new issue in {}:\n  title   {}\n  body    {}\n",
                if dry_run {
                    "Would publish"
                } else {
                    "Publishing"
                },
                id(&pc, url),
                cfg.scope(),
                short(&title),
                short(&body)
            ));
            if let Some(labels) = labels {
                human.push_str(&format!("  labels  {}\n", labels.join(", ")));
            }
            if let Some(then) = &plan.then {
                human.push_str(&format!("  then {then}\n"));
            }
        }
    }
    let mut issue_json = Value::Null;
    let mut note_json = Value::Null;
    if !dry_run {
        let (item, note) = tracker.publish(&pc.project, &plan)?;
        write::link_published_item(&ctx.repo, url, to, &item, ctx.now)?;
        if let Some(note) = &note {
            human.push_str(&format!("Note: {note}\n"));
            note_json = json!(note);
        }
        human.push_str(&format!("Linked to {}  {}", item.key, item.url));
        issue_json = json!({"key": item.key, "url": item.url, "id": item.id});
    }
    Ok(Report::new(
        json!({
            "id": pc.short_id(url),
            "external": to,
            "dry_run": dry_run,
            "existing": plan.existing.as_ref().map(|i| i.key.clone()),
            "request": if plan.existing.is_some() { Value::Null } else { plan.request.clone() },
            "then": plan.then,
            "issue": issue_json,
            "note": note_json,
        }),
        human.trim_end(),
    ))
}

fn link(ctx: &Ctx, input: &str, target: &str, dry_run: bool) -> Result<Report> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, input)?;
    let task = ctx.task(url)?;
    let (name, issue_ref) = target.split_once(':').ok_or_else(|| {
        CliError::user(
            "invalid_input",
            format!(
                "invalid issue `{target}`: use <external>:owner/name#123 (GitHub) or \
                 <external>:ABC-123 (Jira)"
            ),
        )
    })?;
    let cfg = config(&pc, name)?;
    let client = client(ctx, &cfg)?;
    let tracker = Tracker::new(cfg, &client);
    let key = tracker.parse_ref(issue_ref)?;
    if let Some(link) = task
        .external
        .get(name)
        .filter(|l| l.state == ExternalState::Linked)
        && !link
            .key
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case(&key))
    {
        return Err(CliError::user(
            "already_linked",
            format!(
                "{} is already linked to {} through `{name}`; unlink it first",
                pc.short_id(url),
                link.key.as_deref().unwrap_or("an issue")
            ),
        ));
    }
    let item = tracker.fetch(&pc.project, &key, "")?;
    let tasks = ctx.tasks(&pc)?;
    if let Some(other) =
        write::linked_elsewhere(tasks.iter().map(|(u, t)| (u, t)), name, &item.id, url)
    {
        return Err(CliError::user(
            "already_linked",
            format!(
                "{} is already linked to task {}",
                item.key,
                pc.short_id(other)
            ),
        )
        .with("task", pc.short_id(other)));
    }
    let changes = if dry_run {
        // The same merge, on a copy.
        let mut copy = task.clone();
        let mut new_link = taskr_model::ExternalLink::linked(
            item.key.clone(),
            item.id.clone(),
            Some(item.url.clone()),
        );
        new_link.base = task
            .external
            .get(name)
            .filter(|l| l.id.as_deref() == Some(item.id.as_str()))
            .map(|l| l.base.clone())
            .unwrap_or_default();
        copy.external.insert(name.to_owned(), new_link);
        mirror::merge(
            &mut copy,
            &pc.project,
            name,
            &item.values,
            &taskr_external::actor(name),
            ctx.now,
        )?
    } else {
        write::link_item(&ctx.repo, url, &pc.project, name, &item, ctx.now)?
    };
    let mut human = format!(
        "{} {} to {}  {}\n",
        if dry_run { "Would link" } else { "Linked" },
        id(&pc, url),
        item.key,
        item.url
    );
    for c in &changes {
        human.push_str(&format!(
            "  {:<12} {} → {}\n",
            c.field,
            shown(c.field, &c.from),
            shown(c.field, &c.to)
        ));
    }
    let changed: Vec<Value> = changes
        .iter()
        .map(|c| json!({"field": c.field.name(), "from": c.from, "to": c.to}))
        .collect();
    Ok(Report::new(
        json!({
            "id": pc.short_id(url),
            "external": name,
            "key": item.key,
            "issue_url": item.url,
            "dry_run": dry_run,
            "changes": changed,
        }),
        human.trim_end(),
    ))
}

fn unlink(ctx: &Ctx, input: &str, name: &str) -> Result<Report> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, input)?;
    let task = ctx.task(url)?;
    if !task.external.contains_key(name) {
        return Err(CliError::user(
            "not_linked",
            format!("{} has no link to `{name}`", pc.short_id(url)),
        ));
    }
    let was = write::unlink(&ctx.repo, url, name)?;
    let key = task.external[name].key.clone();
    let human = if was {
        format!(
            "Unlinked {} from {}; the task stays, the link is kept detached.",
            id(&pc, url),
            key.as_deref().unwrap_or(name)
        )
    } else {
        format!("{} was not linked to `{name}`.", id(&pc, url))
    };
    Ok(Report::new(
        json!({"id": pc.short_id(url), "external": name, "key": key, "unlinked": was}),
        human,
    ))
}

fn comment(ctx: &Ctx, input: &str, args: &[String], dry_run: bool) -> Result<Report> {
    let (name, text) = match args {
        [text] => (None, text.as_str()),
        [name, text] => (Some(name.as_str()), text.as_str()),
        _ => return Err(CliError::usage("comment takes [<external>] <text>")),
    };
    if text.trim().is_empty() {
        return Err(CliError::user("invalid_input", "the comment is empty"));
    }
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, input)?;
    let task = ctx.task(url)?;
    let (name, cfg) = external_of(&pc, &task, name)?;
    let link = write::linked(&task, &name)?;
    let key = link.key.clone().unwrap_or_default();
    if dry_run {
        return Ok(Report::new(
            json!({"id": pc.short_id(url), "external": name, "key": key, "dry_run": true, "body": text}),
            format!("Would comment on {key}:\n{text}"),
        ));
    }
    let client = client(ctx, &cfg)?;
    let comment_url = Tracker::new(cfg, &client).comment(&key, text)?;
    Ok(Report::new(
        json!({"id": pc.short_id(url), "external": name, "key": key, "dry_run": false, "comment_url": comment_url}),
        format!("Commented on {key}: {comment_url}"),
    ))
}
