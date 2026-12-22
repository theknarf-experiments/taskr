//! The command line, as clap parses it.

use std::ffi::OsString;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Marks a negated filter term so clap takes it as a value, not an option (see
/// [`protect_negated_terms`]); [`crate::select::join`] removes it.
pub const NEGATED_MARK: char = '\u{1}';

/// Lets negated filter terms through clap: an argument like `-tag:wip` or `-"some text"` (a `-`,
/// then a filter key and `:`, or a quote) would otherwise be read as short options. Such
/// arguments get [`NEGATED_MARK`] in front. Only filter keys are recognised, so no option is
/// ever mistaken for a term; other negated words need `--` first (`taskr list -- -wip`).
pub fn protect_negated_terms(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    args.into_iter()
        .map(|arg| {
            let Some(text) = arg.to_str() else {
                return arg;
            };
            let Some(rest) = text.strip_prefix('-') else {
                return arg;
            };
            let is_term = rest.starts_with('"')
                || rest
                    .split_once(':')
                    .is_some_and(|(key, _)| taskr_filter::Key::from_name(key).is_some());
            if is_term {
                format!("{NEGATED_MARK}{text}").into()
            } else {
                arg
            }
        })
        .collect()
}

#[derive(Debug, Parser)]
#[command(name = "taskr", version, about)]
pub struct Cli {
    /// URL of the project document to work in (`automerge:…`).
    #[arg(short, long, global = true, env = "TASKR_PROJECT", value_name = "URL")]
    pub project: Option<String>,

    /// Print exactly one JSON value (errors included) instead of human-readable output.
    #[arg(long, global = true)]
    pub json: bool,

    /// Who you are in task history (default: `name` from the config, else $USER).
    #[arg(long = "as", global = true, env = "TASKR_AS", value_name = "NAME")]
    pub actor: Option<String>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create, list and show projects.
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Add a task to the project.
    Add(AddArgs),
    /// List tasks matching a filter (default: open tasks).
    #[command(long_about = LIST_HELP)]
    List {
        /// Filter terms, joined by spaces (default: `open:true`), e.g. `ready:true tag:backend`.
        #[arg(value_name = "FILTER")]
        filter: Vec<String>,
        /// Print the Datalog the filter compiles to instead of the tasks.
        #[arg(long)]
        explain: bool,
    },
    /// Show a task in full.
    Show {
        /// Task id (`TSK-4fq2`, `4fq2` or an `automerge:` URL).
        id: String,
    },
    /// Change a task's fields.
    Edit(EditArgs),
    /// Move a task to a status of the workflow.
    Status {
        /// Task id.
        id: String,
        /// Status id (see `taskr workflow list`).
        status: String,
    },
    /// Move a task to the workflow's first `active` status and assign it to you (`--as`).
    Start {
        /// Task id.
        id: String,
    },
    /// Move a task to the workflow's first `done` status.
    Done(DoneArgs),
    /// Move a task to the workflow's first `cancelled` status.
    Cancel {
        /// Task id.
        id: String,
    },
    /// Add or remove dependencies between tasks.
    #[command(subcommand)]
    Dep(DepCommand),
    /// Link a task to a commit, PR, URL or file.
    Link(LinkArgs),
    /// Claim a task for a while (a lease), or the best ready task with --next.
    #[command(long_about = CLAIM_HELP, after_long_help = WORKER_LOOP)]
    Claim(ClaimArgs),
    /// Claim the best ready task matching a filter: `taskr claim --next`.
    #[command(after_long_help = WORKER_LOOP)]
    Next(NextArgs),
    /// Give up your claim on a task.
    Release {
        /// Task id.
        id: String,
    },
    /// Show and change the project's workflow (its statuses).
    #[command(subcommand)]
    Workflow(WorkflowCommand),
    /// Open a board in the terminal (`taskr board [name]`), or create, list and show boards.
    Board(BoardArgs),
    /// Propose when to work on each open task with an estimate, and show deadlines at risk.
    Plan(PlanArgs),
    /// Run the sync server: own the store, keep peers connected, sync followed projects.
    Serve(ServeArgs),
    /// Show who you are: your name, peer id and addresses.
    Whoami,
    /// Add, list and remove the peers this machine syncs with.
    #[command(subcommand)]
    Peer(PeerCommand),
    /// Sync every local project with the given peers (default: all configured peers).
    Sync(SyncArgs),
    /// Fetch a project (and its tasks and boards) from a peer.
    Clone(CloneArgs),
    /// Mirror an issue tracker (GitHub, Jira) into the project, one way, and write to it on request.
    #[command(subcommand, long_about = EXTERNAL_HELP)]
    External(ExternalCommand),
}

const EXTERNAL_HELP: &str = "\
Mirror an issue tracker (GitHub issues, Jira) into the project.

  taskr external add gh github --repo owner/name
  taskr external add jira jira --url https://acme.atlassian.net --key ABC

Sync is one way: `taskr external sync` (and `taskr serve`, when the config sets
`[external] interval`) only reads the tracker and updates local tasks. Nothing automatic ever
writes to it: `publish`, `push` and `comment` are the only commands that do, each prints what it
changes, and `--dry-run` shows it without doing it.

A field edited locally stays as it is until it changes upstream; then the tracker's value wins
and the local one stays in the task's history. `taskr external status` lists such local edits,
`taskr external diff` compares a task with its issue, `taskr external push` sends local values.

Credentials are never stored. GitHub: TASKR_GITHUB_TOKEN, GH_TOKEN or GITHUB_TOKEN, else the
GitHub CLI (`gh auth token`). Jira: the token from TASKR_JIRA_TOKEN or JIRA_API_TOKEN (else
~/.netrc's entry for the site), the user from TASKR_JIRA_USER, JIRA_USER or JIRA_EMAIL (else
~/.netrc, else jira-cli's config). Jira Cloud takes your email and an API token; Data Center a
personal access token (no user needed; TASKR_JIRA_AUTH=basic|bearer overrides).";

#[derive(Debug, Subcommand)]
pub enum ExternalCommand {
    /// Connect the project to a GitHub repository's issues or a Jira project.
    Add(Box<ExternalAddArgs>),
    /// List the project's externals.
    List,
    /// Show an external's settings and how many tasks it mirrors.
    Show {
        /// The external's name.
        name: String,
    },
    /// Disconnect an external; its tasks stay, their links detached.
    #[command(alias = "rm")]
    Remove {
        /// The external's name.
        name: String,
    },
    /// Pull issues into the project (reads the tracker only).
    Sync {
        /// Only this external (default: all of the project's).
        name: Option<String>,
        /// List the whole scope instead of what changed since the last pull, and check linked
        /// issues that left it.
        #[arg(long)]
        full: bool,
    },
    /// Linked tasks and which fields differ locally from the last pull (no network).
    Status {
        /// Only this task.
        id: Option<String>,
    },
    /// Compare a task with its issue, field by field (reads the tracker).
    Diff {
        /// Task id.
        id: String,
        /// The external (default: the only one the task is linked to).
        name: Option<String>,
    },
    /// Send a task's local values to its issue (writes to the tracker).
    Push {
        /// Task id.
        id: String,
        /// The external (default: the only one the task is linked to).
        name: Option<String>,
        /// Only these fields: title, description, status, tags, assignee, deadline (default:
        /// every field that differs; GitHub never takes the deadline).
        #[arg(long = "field", value_name = "FIELD", value_delimiter = ',')]
        fields: Vec<String>,
        /// Show what would change without changing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Create an issue from a local task and link them (writes to the tracker).
    Publish {
        /// Task id.
        id: String,
        /// The external to publish to.
        #[arg(long, value_name = "NAME")]
        to: String,
        /// Also send the tags (and, on GitHub, the status label) as labels.
        #[arg(long)]
        labels: bool,
        /// Show what would happen without doing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Link a task to an existing issue and pull its values (reads the tracker).
    Link {
        /// Task id.
        id: String,
        /// `<external>:owner/name#123` (GitHub) or `<external>:ABC-123` (Jira).
        #[arg(value_name = "NAME:ISSUE")]
        issue: String,
        /// Show what would change without changing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop mirroring a task (it stays; the link is kept, detached).
    Unlink {
        /// Task id.
        id: String,
        /// The external.
        name: String,
    },
    /// Comment on a task's issue (writes to the tracker).
    Comment {
        /// Task id.
        id: String,
        /// `[<external>] <text>`: the external (default: the only one the task is linked to),
        /// then the comment.
        #[arg(value_name = "[NAME] TEXT", num_args = 1..=2, required = true)]
        args: Vec<String>,
        /// Show the comment without posting it.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ExternalKind {
    /// GitHub issues (github.com or GitHub Enterprise).
    Github,
    /// Jira issues (Jira Cloud, or Jira Server / Data Center).
    Jira,
}

#[derive(Debug, Args)]
pub struct ExternalAddArgs {
    /// A name for the external, e.g. `gh`.
    pub name: String,
    /// What it is.
    #[arg(value_enum)]
    pub kind: ExternalKind,
    /// GitHub: the repository, `owner/name`.
    #[arg(long, value_name = "OWNER/NAME")]
    pub repo: Option<String>,
    /// GitHub: the GitHub Enterprise host (default: github.com).
    #[arg(long)]
    pub host: Option<String>,
    /// GitHub: extra search qualifiers selecting the issues, e.g. 'label:backend milestone:v2'.
    #[arg(long)]
    pub query: Option<String>,
    /// Also import closed issues (Jira: issues in a done-category status).
    #[arg(long)]
    pub include_closed: bool,
    /// GitHub: also import pull requests.
    #[arg(long)]
    pub include_prs: bool,
    /// GitHub: an open issue with this label gets this status: 'label=status' (repeatable).
    #[arg(long = "status-label", value_name = "LABEL=STATUS")]
    pub status_labels: Vec<String>,
    /// GitHub: the API's base URL, when it isn't https://api.github.com or https://<host>/api/v3.
    #[arg(long, value_name = "URL")]
    pub api_url: Option<String>,
    /// Jira: the site, e.g. https://acme.atlassian.net.
    #[arg(long, value_name = "URL")]
    pub url: Option<String>,
    /// Jira: the project key, e.g. ABC.
    #[arg(long, value_name = "KEY")]
    pub key: Option<String>,
    /// Jira: extra JQL selecting the issues, ANDed with the project, e.g. 'labels = backend'.
    #[arg(long)]
    pub jql: Option<String>,
    /// Jira: an issue in this Jira status gets this status: 'Jira status=status' (repeatable).
    /// Unmapped statuses go by category: to do → todo, in progress → the first active status,
    /// done → done (cancelled for resolutions like Won't Do or Duplicate).
    #[arg(long = "status-map", value_name = "JIRA STATUS=STATUS")]
    pub status_map: Vec<String>,
    /// Jira: the issue type `publish` creates (default: Task).
    #[arg(long, value_name = "TYPE")]
    pub issue_type: Option<String>,
    /// Jira: `cloud` or `server` (Data Center); default: cloud for *.atlassian.net.
    #[arg(long, value_name = "KIND")]
    pub deployment: Option<String>,
    /// Replace an external of the same name.
    #[arg(long)]
    pub force: bool,
}

const LIST_HELP: &str = "\
List tasks matching a filter (default: `open:true`, the tasks neither done nor cancelled).

Filter terms are ANDed; a comma list is an OR; a leading `-` negates a term; bare words search
the title and description:

  taskr list ready:true tag:backend,api -tag:wip priority:>=5 due:<now+3d assignee:me login

Keys: status category tag assignee claimed_by project priority due created, and the flags
ready blocked claimed open done (`true`/`false`). `me` is you (--as, TASKR_AS, the config's
name). Times: 2027-01-15, 2027-01-15T09:30Z, now, now+3d, now-12h, today. Quote a phrase for
the filter, not just the shell: '\"two words\"'.

Order: priority (highest first, unset last), then due date (soonest first, unset last), then
oldest first. A filter syntax error exits with code 2 (`filter_syntax` with --json).";

const CLAIM_HELP: &str = "\
Claim a task: write a lease `{by: you, until: now + --for}` on it, so other workers leave it
alone (`ready:true` excludes claimed tasks). `--renew` extends your own lease while you work;
`taskr done`, `taskr cancel` and `taskr release` clear it, and an expired lease counts as no
claim, so a crashed worker's task becomes claimable again.

`--next [FILTER]` picks the best `ready:true` task matching the filter, in this order: priority
(highest first, unset last), then due date (soonest first, unset last), then oldest first. It
claims it, and if it loses the claim to another worker it tries the next one. Nothing ready
exits with code 1 and error kind `nothing_ready`.

Claims are at-least-once (usually once), not locks. On one store (one machine, or through a
running `taskr serve`) claims are atomic. Across peers, a claim is written, synced with the
peers within reach (a few seconds at most) and re-read: if another worker claimed the same task concurrently, the claim
with the lowest holder name wins on every peer and the others back off. Peers that are apart
can both run a task, so make the work idempotent.";

const WORKER_LOOP: &str = "\
An agent worker loop:

  export TASKR_AS=agent-1
  while true; do
    if task=$(taskr --json claim --next --for 1h tag:agent); then
      id=$(printf '%s' \"$task\" | jq -r .id)
      do-the-work \"$id\"            # long jobs: taskr claim \"$id\" --renew --for 1h
      taskr done \"$id\"
    else
      sleep 60                   # exit 1, kind nothing_ready (other errors: back off too)
    fi
  done";

#[derive(Debug, Args)]
pub struct ClaimArgs {
    /// The task id; with --next, filter terms instead (ANDed with `ready:true`).
    #[arg(value_name = "ID|FILTER")]
    pub args: Vec<String>,
    /// Claim the best ready task matching the filter.
    #[arg(long)]
    pub next: bool,
    /// How long the lease lasts: `30m`, `1h`, `1h30m`, `2d` (units s m h d w).
    #[arg(long = "for", value_name = "DURATION", default_value = "30m")]
    pub duration: String,
    /// Extend your own claim (fails if you don't hold it).
    #[arg(long, conflicts_with = "next")]
    pub renew: bool,
}

#[derive(Debug, Args)]
pub struct NextArgs {
    /// Filter terms (ANDed with `ready:true`).
    #[arg(value_name = "FILTER")]
    pub filter: Vec<String>,
    /// How long the lease lasts: `30m`, `1h`, `1h30m`, `2d` (units s m h d w).
    #[arg(long = "for", value_name = "DURATION", default_value = "30m")]
    pub duration: String,
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Speak the sync protocol over stdin and stdout (for `ssh host taskr serve --stdio`).
    /// Exits when the connection closes; Iroh and Veilid stay off unless asked for.
    #[arg(long)]
    pub stdio: bool,
    /// Also accept sync connections here: `unix:<path>` or `tcp:<ip:port>` (repeatable).
    #[arg(long, value_name = "ADDR")]
    pub listen: Vec<String>,
    /// Listen on Iroh (default: on, or `serve.iroh` in the config).
    #[arg(long, overrides_with = "no_iroh")]
    pub iroh: bool,
    /// Don't start Iroh.
    #[arg(long, overrides_with = "iroh")]
    pub no_iroh: bool,
    /// Run a Veilid node (default: on, or `serve.veilid` in the config).
    #[arg(long, overrides_with = "no_veilid")]
    pub veilid: bool,
    /// Don't start Veilid.
    #[arg(long, overrides_with = "veilid")]
    pub no_veilid: bool,
    /// How Iroh reaches peers (default: `iroh.relay` in the config, else `default`).
    #[arg(long, value_enum, value_name = "MODE")]
    pub iroh_relay: Option<crate::config::IrohRelayMode>,
    /// The UDP socket Iroh binds, `ip:port` (default: `iroh.bind`, else any).
    #[arg(long, value_name = "ADDR")]
    pub iroh_bind: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum PeerCommand {
    /// Add a peer.
    Add {
        /// A name for the peer.
        name: String,
        /// Its address: `iroh:<id>[@ip:port,…]`, `veilid:VLD0:…`, `ssh://[user@]host[:port][/data-dir]`,
        /// `unix:<path>` or `tcp:<ip:port>`.
        address: String,
        /// The peer's key (its peer id, see `taskr whoami`). Without it, the key seen on the first
        /// connection is recorded and expected from then on.
        #[arg(long, value_name = "PEER_ID")]
        expect: Option<String>,
        /// Replace a peer of the same name.
        #[arg(long)]
        force: bool,
    },
    /// List the peers.
    List,
    /// Remove a peer.
    #[command(alias = "rm")]
    Remove {
        /// The peer's name.
        name: String,
    },
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Peer names or addresses (default: every configured peer).
    pub peers: Vec<String>,
    /// Give up on a peer after this many seconds.
    #[arg(long, value_name = "SECS", default_value_t = 60)]
    pub timeout: u64,
}

#[derive(Debug, Args)]
pub struct CloneArgs {
    /// The project's URL (`automerge:…`).
    pub url: String,
    /// The peer to fetch it from: a configured peer's name or an address.
    #[arg(long, value_name = "PEER")]
    pub from: String,
    /// Give up after this many seconds.
    #[arg(long, value_name = "SECS", default_value_t = 120)]
    pub timeout: u64,
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Create a project and print its URL.
    New {
        /// The project's name.
        name: String,
        /// Prefix for short task ids, e.g. `TSK` (default: from the name).
        #[arg(long)]
        key: Option<String>,
    },
    /// List the projects in the local store.
    List,
    /// Show the current project.
    Show,
    /// Show or change the project's planning settings (for `taskr plan`).
    Planning(PlanningArgs),
}

#[derive(Debug, Args)]
pub struct PlanningArgs {
    /// How many tasks can be worked on at the same time.
    #[arg(long, value_name = "N")]
    pub capacity: Option<u32>,
    /// How many calendar days ahead to plan.
    #[arg(long, value_name = "DAYS")]
    pub horizon: Option<u32>,
    /// Working days, comma-separated: `mon,tue,wed,thu,fri`.
    #[arg(long, value_name = "DAYS", value_delimiter = ',')]
    pub workdays: Option<Vec<String>>,
    /// Go back to the defaults (1 task at a time, Monday to Friday, 60 days).
    #[arg(long, conflicts_with_all = ["capacity", "horizon", "workdays"])]
    pub reset: bool,
}

#[derive(Debug, Args)]
pub struct PlanArgs {
    /// Plan this many calendar days ahead (default: the project's horizon).
    #[arg(long, value_name = "N")]
    pub days: Option<u32>,
    /// Plan as of this date, YYYY-MM-DD (default: today).
    #[arg(long, value_name = "DATE")]
    pub today: Option<String>,
    /// A previous `taskr plan --json` output: tasks move as little as possible from it.
    #[arg(long, value_name = "FILE")]
    pub previous: Option<std::path::PathBuf>,
    /// Give up searching for a better plan after this many seconds.
    #[arg(long, value_name = "SECS", default_value_t = 5.0)]
    pub time_limit: f64,
}

#[derive(Debug, Args)]
pub struct AddArgs {
    /// The task's title.
    pub title: String,
    /// Description.
    #[arg(short, long = "description", value_name = "TEXT")]
    pub description: Option<String>,
    /// A tag (repeatable).
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// A task this one depends on (repeatable).
    #[arg(long = "dep", value_name = "ID")]
    pub deps: Vec<String>,
    /// Initial status (default: the workflow's first `todo` status).
    #[arg(long)]
    pub status: Option<String>,
    /// Priority: higher is more important.
    #[arg(long, allow_negative_numbers = true)]
    pub priority: Option<i64>,
    /// Due date: YYYY-MM-DD (local midnight) or RFC 3339.
    #[arg(long, value_name = "DATE")]
    pub due: Option<String>,
    /// Estimate in working days, in half-day steps: `2`, `1.5`, `0.5d`.
    #[arg(long, value_name = "DAYS")]
    pub estimate: Option<String>,
}

#[derive(Debug, Args)]
pub struct EditArgs {
    /// Task id.
    pub id: String,
    /// New title.
    #[arg(long)]
    pub title: Option<String>,
    /// New description.
    #[arg(short, long = "description", value_name = "TEXT")]
    pub description: Option<String>,
    /// `+tag` or `tag` adds a tag, `-tag` removes it (repeatable).
    #[arg(long = "tag", value_name = "±TAG", allow_hyphen_values = true)]
    pub tags: Vec<String>,
    /// Assign the task.
    #[arg(long, value_name = "NAME", conflicts_with = "unassign")]
    pub assignee: Option<String>,
    /// Clear the assignee.
    #[arg(long)]
    pub unassign: bool,
    /// Set the priority.
    #[arg(
        long,
        allow_negative_numbers = true,
        conflicts_with = "no_priority",
        value_name = "N"
    )]
    pub priority: Option<i64>,
    /// Clear the priority.
    #[arg(long)]
    pub no_priority: bool,
    /// Set the due date: YYYY-MM-DD (local midnight) or RFC 3339.
    #[arg(long, value_name = "DATE", conflicts_with = "no_due")]
    pub due: Option<String>,
    /// Clear the due date.
    #[arg(long)]
    pub no_due: bool,
    /// Set a meta value `key=value` (repeatable).
    #[arg(long = "meta", value_name = "KEY=VALUE")]
    pub meta: Vec<String>,
    /// Remove a meta value (repeatable).
    #[arg(long = "unset-meta", value_name = "KEY")]
    pub unset_meta: Vec<String>,
    /// Set the estimate in working days, in half-day steps: `2`, `1.5`, `0.5d`.
    #[arg(long, value_name = "DAYS", conflicts_with = "no_estimate")]
    pub estimate: Option<String>,
    /// Clear the estimate.
    #[arg(long)]
    pub no_estimate: bool,
    /// Pin the planned start: YYYY-MM-DD (morning) or RFC 3339 (from 12:00: afternoon).
    #[arg(long, value_name = "DATE", conflicts_with = "unpin")]
    pub pin: Option<String>,
    /// Unpin the start.
    #[arg(long)]
    pub unpin: bool,
}

#[derive(Debug, Args)]
pub struct DoneArgs {
    /// Task id.
    pub id: String,
    /// Link the commit that finished it.
    #[arg(long, value_name = "SHA")]
    pub commit: Option<String>,
    /// Link the pull request that finished it.
    #[arg(long, value_name = "REF")]
    pub pr: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum DepCommand {
    /// Make a task depend on another.
    Add {
        /// The task that waits.
        id: String,
        /// The task it waits for.
        dep: String,
    },
    /// Remove a dependency.
    Rm {
        /// The task that waits.
        id: String,
        /// The task it no longer waits for.
        dep: String,
    },
}

#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("target").required(true).multiple(false))]
pub struct LinkArgs {
    /// Task id.
    pub id: String,
    /// A commit hash.
    #[arg(long, group = "target", value_name = "SHA")]
    pub commit: Option<String>,
    /// A pull request reference or URL.
    #[arg(long, group = "target", value_name = "REF")]
    pub pr: Option<String>,
    /// A URL.
    #[arg(long, group = "target", value_name = "URL")]
    pub url: Option<String>,
    /// A file path.
    #[arg(long, group = "target", value_name = "PATH")]
    pub file: Option<String>,
    /// A note on the link.
    #[arg(long)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Category {
    Todo,
    Active,
    Done,
    Cancelled,
}

impl From<Category> for taskr_model::StatusCategory {
    fn from(c: Category) -> Self {
        match c {
            Category::Todo => Self::Todo,
            Category::Active => Self::Active,
            Category::Done => Self::Done,
            Category::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum WorkflowCommand {
    /// List the statuses in order.
    List,
    /// Add a status (at the end unless --after or --first).
    Add {
        /// Status id: a lowercase slug, stored in tasks.
        id: String,
        /// Display name.
        #[arg(long)]
        name: String,
        /// What the status means.
        #[arg(long, value_enum)]
        category: Category,
        /// Put it right after this status.
        #[arg(long, value_name = "ID", conflicts_with = "first")]
        after: Option<String>,
        /// Put it before every other status.
        #[arg(long)]
        first: bool,
    },
    /// Remove a status no task is in.
    Rm {
        /// Status id.
        id: String,
    },
    /// Rename a status (its id stays).
    Rename {
        /// Status id.
        id: String,
        /// New display name.
        name: String,
    },
    /// Move a status within the workflow.
    #[command(group = clap::ArgGroup::new("to").required(true).multiple(false))]
    Move {
        /// Status id.
        id: String,
        /// Right after this status.
        #[arg(long, group = "to", value_name = "ID")]
        after: Option<String>,
        /// First.
        #[arg(long, group = "to")]
        first: bool,
        /// Last.
        #[arg(long, group = "to")]
        last: bool,
    },
}

/// `taskr board [<board>] [--dump]` opens the board TUI; `taskr board new|list|show` manage
/// boards.
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct BoardArgs {
    #[command(subcommand)]
    pub command: Option<BoardCommand>,
    /// Board name or `automerge:` URL (default: the first board; a picker if there are several).
    pub board: Option<String>,
    /// Render one frame as text to stdout and exit, instead of running the TUI.
    #[arg(long)]
    pub dump: bool,
    /// Width of the `--dump` frame (default: the terminal's, else 120).
    #[arg(long, requires = "dump", value_name = "COLUMNS")]
    pub width: Option<u16>,
    /// Height of the `--dump` frame (default: the terminal's, else 40).
    #[arg(long, requires = "dump", value_name = "ROWS")]
    pub height: Option<u16>,
}

#[derive(Debug, Subcommand)]
pub enum BoardCommand {
    /// Create an empty board.
    New {
        /// The board's name.
        name: String,
    },
    /// List the project's boards.
    List,
    /// Show a board.
    Show {
        /// Board name or `automerge:` URL.
        board: String,
    },
}
