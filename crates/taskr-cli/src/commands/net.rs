//! `taskr whoami`, `peer add | list | remove`, `sync` and `clone`.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use taskr_model::DocUrl;
use taskr_sync::{PeerAddr, PeerId, Repo};

use crate::cli::{CloneArgs, PeerCommand, SyncArgs};
use crate::config::{PeerEntry, Peers};
use crate::context::Ctx;
use crate::error::{CliError, Result};
use crate::net::{self, Connection, peer_error};
use crate::output::{Report, Style, paint, table};

// --- whoami ------------------------------------------------------------------------------

pub fn whoami(ctx: &Ctx) -> Result<Report> {
    let repo = &ctx.repo;
    let serving = ctx.server.is_some();
    let (iroh, iroh_direct) = iroh_addresses(repo, serving);
    let (veilid, veilid_status) = veilid_address(repo, serving);
    let json = json!({
        "name": ctx.actor,
        "peer_id": repo.peer_id().to_string(),
        "iroh": iroh,
        "iroh_direct": iroh_direct,
        "veilid": veilid,
        "veilid_status": veilid_status,
        "serve": serving,
    });
    let mut human = format!(
        "{}  {}\n{}  {}\n",
        paint("name   ", Style::Bold),
        ctx.actor,
        paint("peer id", Style::Bold),
        repo.peer_id()
    );
    let iroh_line = match (&iroh, &iroh_direct) {
        (Some(id), Some(direct)) if direct != id => format!("{id}\n         {direct}"),
        (Some(id), _) => id.clone(),
        (None, _) => "not available (built without Iroh)".to_owned(),
    };
    human.push_str(&format!("{}  {iroh_line}\n", paint("iroh   ", Style::Bold)));
    let veilid_line = match &veilid {
        Some(addr) => addr.clone(),
        None => veilid_status.clone(),
    };
    human.push_str(&format!(
        "{}  {veilid_line}\n",
        paint("veilid ", Style::Bold)
    ));
    human.push_str(&format!(
        "{}  {}",
        paint("serve  ", Style::Bold),
        if serving { "running" } else { "not running" }
    ));
    Ok(Report::new(json, human))
}

#[cfg(feature = "iroh")]
fn iroh_addresses(repo: &Repo, serving: bool) -> (Option<String>, Option<String>) {
    if serving && let Some(id) = repo.iroh_address() {
        let full = repo.iroh_full_address().map(|a| a.to_string());
        return (Some(id.to_string()), full);
    }
    (repo.iroh_id().ok().map(|a| a.to_string()), None)
}

#[cfg(not(feature = "iroh"))]
fn iroh_addresses(_: &Repo, _: bool) -> (Option<String>, Option<String>) {
    (None, None)
}

#[cfg(feature = "veilid")]
fn veilid_address(repo: &Repo, serving: bool) -> (Option<String>, String) {
    use taskr_sync::VeilidStatus;
    if !serving {
        return (None, "unknown (serve not running)".to_owned());
    }
    match repo.veilid_status() {
        VeilidStatus::Ready {
            address: Some(addr),
        } => (Some(addr.to_string()), "ready".to_owned()),
        VeilidStatus::Ready { address: None } => (None, "ready, address pending".to_owned()),
        VeilidStatus::Attaching => (None, "attaching".to_owned()),
        VeilidStatus::Stopped => (None, "off".to_owned()),
        VeilidStatus::Failed(why) => (None, format!("failed: {why}")),
    }
}

#[cfg(not(feature = "veilid"))]
fn veilid_address(_: &Repo, _: bool) -> (Option<String>, String) {
    (None, "not available (built without Veilid)".to_owned())
}

// --- peer --------------------------------------------------------------------------------

pub fn peer(command: PeerCommand) -> Result<Report> {
    match command {
        PeerCommand::Add {
            name,
            address,
            expect,
            force,
        } => peer_add(&name, &address, expect, force),
        PeerCommand::List => peer_list(),
        PeerCommand::Remove { name } => peer_remove(&name),
    }
}

fn valid_name(name: &str) -> Result<&str> {
    let name = name.trim();
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        return Err(CliError::user(
            "invalid_name",
            format!("invalid peer name `{name}`: use letters, digits, `-`, `_` and `.`"),
        ));
    }
    Ok(name)
}

fn peer_json(name: &str, entry: &PeerEntry) -> Value {
    json!({"name": name, "address": entry.address, "expect": entry.expect})
}

fn peer_add(name: &str, address: &str, expect: Option<String>, force: bool) -> Result<Report> {
    let name = valid_name(name)?;
    let addr: PeerAddr = address.parse().map_err(|e: taskr_sync::AddrParseError| {
        CliError::user("invalid_address", e.to_string())
    })?;
    if let PeerAddr::Ws(url) = &addr {
        return Err(CliError::user(
            "unsupported",
            format!("{url}: WebSocket peers are not supported yet"),
        ));
    }
    let expect = expect
        .map(|e| {
            taskr_sync::parse_peer_id(e.trim())
                .map(|id| id.to_string())
                .map_err(|e| CliError::user("invalid_peer_id", e.to_string()))
        })
        .transpose()?;
    let mut peers = Peers::load()?;
    if peers.peers.contains_key(name) && !force {
        return Err(CliError::user(
            "peer_exists",
            format!("there is already a peer `{name}`; pass --force to replace it"),
        ));
    }
    let entry = PeerEntry {
        address: addr.to_string(),
        expect,
    };
    peers.peers.insert(name.to_owned(), entry.clone());
    peers.save()?;
    let trust = match &entry.expect {
        Some(id) => format!("expecting peer {id}"),
        None => "its key will be recorded on first contact".to_owned(),
    };
    Ok(Report::new(
        peer_json(name, &entry),
        format!("Added peer {name} at {} ({trust}).", entry.address),
    ))
}

fn peer_list() -> Result<Report> {
    let peers = Peers::load()?;
    let json: Vec<_> = peers
        .peers
        .iter()
        .map(|(name, e)| peer_json(name, e))
        .collect();
    let human = if peers.peers.is_empty() {
        "No peers yet: add one with `taskr peer add <name> <address>`.".to_owned()
    } else {
        let rows: Vec<_> = peers
            .peers
            .iter()
            .map(|(name, e)| {
                vec![
                    (name.clone(), Style::Id),
                    (e.address.clone(), Style::Plain),
                    match &e.expect {
                        Some(id) => (id.clone(), Style::Plain),
                        None => ("(first contact)".to_owned(), Style::Dim),
                    },
                ]
            })
            .collect();
        table(&["NAME", "ADDRESS", "PEER ID"], &rows)
    };
    Ok(Report::new(json!({ "peers": json }), human))
}

fn peer_remove(name: &str) -> Result<Report> {
    let mut peers = Peers::load()?;
    let Some(entry) = peers.peers.remove(name.trim()) else {
        return Err(unknown_peer(name, &peers));
    };
    peers.save()?;
    Ok(Report::new(
        peer_json(name.trim(), &entry),
        format!("Removed peer {}.", name.trim()),
    ))
}

fn unknown_peer(name: &str, peers: &Peers) -> CliError {
    let names: Vec<&str> = peers.peers.keys().map(String::as_str).collect();
    let mut message = format!("no peer named `{name}`, and it is not an address either");
    if names.is_empty() {
        message.push_str("; no peers configured (see `taskr peer add`)");
    } else {
        message.push_str(&format!("; peers: {}", names.join(", ")));
    }
    CliError::user("unknown_peer", message).with("peers", names)
}

// --- Reaching peers ----------------------------------------------------------------------

/// A peer to sync with: configured (with a name) or given by address.
#[derive(Debug)]
struct Target {
    name: Option<String>,
    addr: PeerAddr,
    expect: Option<PeerId>,
}

impl Target {
    fn label(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.addr.to_string())
    }
}

fn resolve(peers: &Peers, input: &str) -> Result<Target> {
    if let Some(entry) = peers.peers.get(input.trim()) {
        return Ok(Target {
            name: Some(input.trim().to_owned()),
            addr: entry.addr()?,
            expect: entry.expected()?,
        });
    }
    match input.parse::<PeerAddr>() {
        Ok(addr) => Ok(Target {
            name: None,
            addr,
            expect: None,
        }),
        Err(_) => Err(unknown_peer(input, peers)),
    }
}

/// Connected to `target`: the connection if we dialled it (`None` if it was connected
/// already, e.g. kept by `taskr serve`).
fn connect(ctx: &Ctx, target: &Target, timeout: Duration) -> Result<(PeerId, Option<Connection>)> {
    if let Some(id) = target.expect
        && ctx.repo.peers().contains(&id)
    {
        return Ok((id, None));
    }
    let conn = net::dial(&ctx.repo, &ctx.config, &target.addr, target.expect, timeout)?;
    Ok((conn.peer, Some(conn)))
}

/// Closes a connection we dialled for one command.
fn release(repo: &Repo, peer: PeerId, conn: Option<Connection>) {
    if let Some(conn) = conn {
        let stream = conn.transport().is_some();
        drop(conn);
        if !stream {
            repo.disconnect(peer);
        }
    }
}

/// Trust on first use: records the key a configured peer showed, if none was expected.
/// Returns whether it did.
fn remember(target: &Target, peer: PeerId) -> Result<bool> {
    let (Some(name), None) = (&target.name, target.expect) else {
        return Ok(false);
    };
    let mut peers = Peers::load()?;
    let Some(entry) = peers.peers.get_mut(name) else {
        return Ok(false);
    };
    if entry.expect.is_some() || entry.address != target.addr.to_string() {
        return Ok(false);
    }
    entry.expect = Some(peer.to_string());
    peers.save()?;
    Ok(true)
}

/// Every local project followed: their tasks and boards are fetched as they appear.
fn follow_local_projects(ctx: &Ctx) -> Result<usize> {
    let projects = ctx.local_projects()?;
    for (url, _) in &projects {
        ctx.repo.follow_project(*url)?;
    }
    Ok(projects.len())
}

/// Syncs everything with the connected peers, again while new documents keep arriving (the
/// tasks and boards a followed project links to).
fn sync_until_complete(repo: &Repo, timeout: Duration) -> Result<(usize, usize)> {
    let deadline = Instant::now() + timeout;
    let (mut sent, mut received) = (0, 0);
    let mut known = repo.list()?.len();
    for _ in 0..8 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(peer_error(taskr_sync::Error::Timeout(timeout)));
        }
        let report = repo.sync_all(left).map_err(peer_error)?;
        sent += report.sent;
        received += report.received;
        let now = repo.list()?.len();
        if now == known {
            break;
        }
        known = now;
    }
    Ok((sent, received))
}

/// Syncs the one document `url` with the peers within reach, at most `timeout` per peer, and
/// ignores the ones that fail (being offline is fine). Inside `taskr serve`: the connected
/// peers. Without a server: the configured peers, dialled for this (never Veilid, which takes
/// minutes to attach). For `claim`: a concurrent claim shows up before the re-read.
pub(super) fn sync_doc_with_peers(ctx: &Ctx, url: DocUrl, timeout: Duration) {
    if ctx.server.is_some() {
        if !ctx.repo.peers().is_empty()
            && let Err(e) = ctx.repo.sync_doc(url, timeout)
        {
            tracing::debug!("syncing {url} with the connected peers: {e}");
        }
        return;
    }
    let Ok(peers) = Peers::load() else { return };
    for name in peers.peers.keys() {
        let Ok(target) = resolve(&peers, name) else {
            continue;
        };
        if matches!(target.addr, PeerAddr::Veilid(_)) {
            continue;
        }
        match connect(ctx, &target, timeout) {
            Ok((peer, conn)) => {
                if let Err(e) = ctx.repo.sync_doc(url, timeout) {
                    tracing::debug!("syncing {url} with {name}: {e}");
                }
                release(&ctx.repo, peer, conn);
            }
            Err(e) => tracing::debug!("reaching {name}: {}", e.message),
        }
    }
}

// --- sync --------------------------------------------------------------------------------

pub fn sync(ctx: &Ctx, args: SyncArgs) -> Result<Report> {
    let peers = Peers::load()?;
    let explicit = !args.peers.is_empty();
    let targets: Vec<Target> = if explicit {
        args.peers
            .iter()
            .map(|p| resolve(&peers, p))
            .collect::<Result<_>>()?
    } else {
        peers
            .peers
            .keys()
            .map(|name| resolve(&peers, name))
            .collect::<Result<_>>()?
    };
    if targets.is_empty() {
        return Err(CliError::user(
            "no_peers",
            "no peers to sync with: add one with `taskr peer add <name> <address>`",
        ));
    }
    let projects = follow_local_projects(ctx)?;
    let timeout = Duration::from_secs(args.timeout.max(1));

    let mut results = Vec::new();
    for target in &targets {
        results.push(sync_one(ctx, target, explicit, timeout));
    }
    let ok = results.iter().filter(|r| r["status"] == "ok").count();
    let mut human = String::new();
    for r in &results {
        let label = r["peer"].as_str().unwrap_or_default();
        let line = match r["status"].as_str() {
            Some("ok") => format!(
                "{}  {}  sent {}, received {}{}",
                paint(label, Style::Id),
                paint(
                    "ok",
                    Style::Category(Some(taskr_model::StatusCategory::Active))
                ),
                r["sent"],
                r["received"],
                if r["trusted"] == true {
                    " (recorded its peer id)"
                } else {
                    ""
                }
            ),
            Some("skipped") => format!(
                "{}  {}  {}",
                paint(label, Style::Id),
                paint("skipped", Style::Dim),
                r["reason"].as_str().unwrap_or_default()
            ),
            _ => format!(
                "{}  {}  {}",
                paint(label, Style::Id),
                paint("failed", Style::Category(None)),
                r["error"].as_str().unwrap_or_default()
            ),
        };
        human.push_str(&line);
        human.push('\n');
    }
    let human = human.trim_end().to_owned();
    if ok == 0 {
        return Err(CliError::user(
            "sync_failed",
            format!("could not sync with any peer\n{human}"),
        )
        .with("peers", results));
    }
    Ok(Report::new(
        json!({"peers": results, "projects": projects}),
        human,
    ))
}

fn sync_one(ctx: &Ctx, target: &Target, explicit: bool, timeout: Duration) -> Value {
    let label = target.label();
    let base = json!({"peer": label, "address": target.addr.to_string()});
    let with = |mut v: Value, extra: Value| {
        if let (Some(v), Some(extra)) = (v.as_object_mut(), extra.as_object()) {
            v.extend(extra.clone());
        }
        v
    };
    // Veilid attaches in minutes: one-shot syncs use it only when the peer is named.
    if matches!(target.addr, PeerAddr::Veilid(_)) && ctx.server.is_none() && !explicit {
        return with(
            base,
            json!({"status": "skipped", "reason": "Veilid peers sync through `taskr serve` (or name the peer)"}),
        );
    }
    let run = || -> Result<Value> {
        let (peer, conn) = connect(ctx, target, timeout)?;
        let trusted = remember(target, peer)?;
        let synced = sync_until_complete(&ctx.repo, timeout);
        release(&ctx.repo, peer, conn);
        let (sent, received) = synced?;
        Ok(json!({
            "status": "ok",
            "peer_id": peer.to_string(),
            "sent": sent,
            "received": received,
            "trusted": trusted,
        }))
    };
    match run() {
        Ok(v) => with(base, v),
        Err(e) => with(
            base,
            json!({"status": "failed", "error": e.message, "kind": e.kind}),
        ),
    }
}

// --- clone -------------------------------------------------------------------------------

pub fn clone(ctx: &Ctx, args: CloneArgs) -> Result<Report> {
    let url: DocUrl = args.url.trim().parse().map_err(|e| {
        CliError::user(
            "invalid_url",
            format!(
                "invalid project URL `{}`: {e} (expected automerge:…)",
                args.url
            ),
        )
    })?;
    let peers = Peers::load()?;
    let target = resolve(&peers, &args.from)?;
    let timeout = Duration::from_secs(args.timeout.max(1));
    let (peer, conn) = connect(ctx, &target, timeout)?;
    let trusted = remember(&target, peer)?;
    let fetched = ctx.repo.fetch_project(url, timeout);
    release(&ctx.repo, peer, conn);
    let fetched = fetched.map_err(|e| match e {
        taskr_sync::Error::NotFound(_) => CliError::user(
            "project_not_found",
            format!("{} does not have project {url}", target.label()),
        ),
        taskr_sync::Error::Model(_) => {
            CliError::user("not_a_project", format!("{url} is not a project document"))
        }
        other => peer_error(other),
    })?;
    ctx.repo.follow_project(url)?;
    let project = &fetched.project;
    let mut human = format!(
        "Cloned project {} ({}) from {}: {} documents fetched",
        project.name,
        project.key,
        target.label(),
        fetched.fetched.len()
    );
    if !fetched.missing.is_empty() {
        human.push_str(&format!(
            ", {} not found yet (run `taskr sync` later)",
            fetched.missing.len()
        ));
    }
    if trusted {
        human.push_str(&format!("\nRecorded {}'s peer id {peer}.", target.label()));
    }
    human.push_str(&format!(
        "\n\nSelect it for a repository in its mise.toml:\n\n  [env]\n  TASKR_PROJECT = \"{url}\"\n\n\
         or run: export TASKR_PROJECT={url}"
    ));
    let list = |v: &[DocUrl]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
    Ok(Report::new(
        json!({
            "url": url.to_string(),
            "name": project.name,
            "key": project.key,
            "from": target.label(),
            "peer_id": peer.to_string(),
            "fetched": list(&fetched.fetched),
            "missing": list(&fetched.missing),
        }),
        human,
    ))
}
