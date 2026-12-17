//! `taskr claim`, `claim --next` (and `taskr next`), `release` (design §8).
//!
//! A claim is a lease `{by, until}` on the task. Claiming writes it (refused while someone
//! else's lease runs), syncs the task with the peers within reach (those connected to
//! `taskr serve`, or else the configured peers but Veilid, dialled for it) and re-reads it. If another worker claimed it concurrently, taskr's rule picks the
//! same winner on every peer, **the lowest holder name** ([`taskr_model::Claim::wins_over`]),
//! and a loser backs off: `claim <id>` fails with `claim_lost`, `claim --next` tries its next
//! candidate. Peers that are apart can both hold a task until they sync: at least once, usually
//! once.

use std::time::Duration;

use serde_json::Value;
use taskr_model::{DocUrl, StatusCategory, Task, Timestamp};

use super::task::report;
use crate::cli::ClaimArgs;
use crate::context::{Ctx, ProjectCtx};
use crate::dates;
use crate::error::{CliError, Result};
use crate::output::{Report, Style, paint};
use crate::select;

/// How long a claim waits for connected peers to settle before re-reading, unless
/// `TASKR_CLAIM_SETTLE_MS` says otherwise.
const SETTLE: Duration = Duration::from_secs(3);

pub fn claim(ctx: &Ctx, args: ClaimArgs) -> Result<Report> {
    if args.next {
        return next(ctx, &args.args, &args.duration);
    }
    let [id] = args.args.as_slice() else {
        return Err(CliError::usage(
            "give one task id (or --next with an optional filter)",
        ));
    };
    let lease = parse_duration(&args.duration)?;
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, id)?;
    let task = ctx.task(url)?;
    if args.renew {
        match &task.claim {
            Some(c) if c.by == ctx.actor => {}
            Some(c) if c.until > ctx.now => return Err(claimed_error(&pc, url, &c.by, c.until)),
            _ => {
                return Err(CliError::user(
                    "not_claimed",
                    format!(
                        "{} isn't claimed by {}: nothing to renew",
                        pc.short_id(url),
                        ctx.actor
                    ),
                )
                .with("id", pc.short_id(url)));
            }
        }
    }
    check_open(&pc, url, &task)?;
    let until = until(ctx.now, lease);
    match attempt(ctx, url, until)? {
        Attempt::Won => claimed_report(ctx, &pc, url, until, args.renew),
        Attempt::Taken { by, until } => Err(claimed_error(&pc, url, &by, until)),
        Attempt::Lost { by, until } => Err(CliError::user(
            "claim_lost",
            format!(
                "{} was claimed concurrently by {by}, whose claim wins; backing off",
                pc.short_id(url)
            ),
        )
        .with("id", pc.short_id(url))
        .with("by", by)
        .with("until", dates::rfc3339(until))),
    }
}

/// `claim --next [FILTER]`: the best ready task matching the filter, in [`select::order`].
pub fn next(ctx: &Ctx, words: &[String], duration: &str) -> Result<Report> {
    let lease = parse_duration(duration)?;
    let src = select::join(words);
    let mut filter = select::parse(&src)?;
    filter
        .terms
        .extend(select::parse("ready:true").map(|f| f.terms)?);
    let pc = ctx.project()?;
    let until = until(ctx.now, lease);
    let mut lost = Vec::new();
    for (url, _) in select::select(ctx, &pc, &filter)? {
        match attempt(ctx, url, until)? {
            Attempt::Won => return claimed_report(ctx, &pc, url, until, false),
            Attempt::Taken { by, .. } | Attempt::Lost { by, .. } => {
                lost.push(serde_json::json!({"id": pc.short_id(url), "by": by}));
            }
        }
    }
    let what = if src.trim().is_empty() {
        String::new()
    } else {
        format!(" matching `{src}`")
    };
    Err(
        CliError::user("nothing_ready", format!("no ready task{what} to claim"))
            .with("filter", src)
            .with("lost", Value::Array(lost)),
    )
}

pub fn release(ctx: &Ctx, id: &str) -> Result<Report> {
    let pc = ctx.project()?;
    let url = ctx.resolve(&pc, id)?;
    let released = ctx
        .repo
        .edit::<Task, _>(url, |t| t.release(&ctx.actor))
        .map_err(|e| match CliError::from(e) {
            e if e.kind == "claimed" => {
                let task = ctx.task(url).ok();
                match task.and_then(|t| t.claim) {
                    Some(c) => claimed_error(&pc, url, &c.by, c.until),
                    None => e,
                }
            }
            e => e,
        })?;
    let what = if released { "Released" } else { "Not claimed:" };
    let line = format!("{what} {}", paint(&pc.short_id(url), Style::Id));
    report(ctx, &pc, url, line)
}

enum Attempt {
    /// The claim is ours.
    Won,
    /// Someone else's lease was already running here.
    Taken { by: String, until: Timestamp },
    /// Ours was written, but a concurrent claim from a peer wins.
    Lost { by: String, until: Timestamp },
}

/// Claim `url` for the acting user until `until`, settle with connected peers, re-read.
fn attempt(ctx: &Ctx, url: DocUrl, until: Timestamp) -> Result<Attempt> {
    let (me, now) = (ctx.actor.as_str(), ctx.now);
    match ctx.repo.edit::<Task, _>(url, |t| t.claim(me, until, now)) {
        Ok(()) => {}
        Err(taskr_sync::Error::Model(taskr_model::Error::ClaimedBy { by, until })) => {
            return Ok(Attempt::Taken { by, until });
        }
        Err(e) => return Err(e.into()),
    }
    settle(ctx, url);
    // Loading applies the tie-break, so this is the claim every peer sees.
    match ctx.task(url)?.claim {
        Some(c) if c.by == me => Ok(Attempt::Won),
        Some(c) => Ok(Attempt::Lost {
            by: c.by,
            until: c.until,
        }),
        // A concurrent `done` or `cancel` cleared it.
        None => Ok(Attempt::Lost {
            by: String::new(),
            until: now,
        }),
    }
}

/// Sync the task with the peers within reach (connected to `taskr serve`, else the configured
/// ones but Veilid), so a concurrent claim shows up before we re-read. With no peers there is
/// nothing to wait for: on one store, claims are atomic.
fn settle(ctx: &Ctx, url: DocUrl) {
    let timeout = std::env::var("TASKR_CLAIM_SETTLE_MS")
        .ok()
        .and_then(|ms| ms.trim().parse().ok())
        .map_or(SETTLE, Duration::from_millis);
    super::net::sync_doc_with_peers(ctx, url, timeout);
}

fn check_open(pc: &ProjectCtx, url: DocUrl, task: &Task) -> Result<()> {
    if let Some(c @ (StatusCategory::Done | StatusCategory::Cancelled)) = pc.category(&task.status)
    {
        return Err(CliError::user(
            "task_closed",
            format!(
                "{} is {}: there's nothing to claim",
                pc.short_id(url),
                crate::output::category_str(c)
            ),
        )
        .with("id", pc.short_id(url)));
    }
    Ok(())
}

fn claimed_error(pc: &ProjectCtx, url: DocUrl, by: &str, until: Timestamp) -> CliError {
    CliError::user(
        "claimed",
        format!(
            "{} is claimed by {by} until {}",
            pc.short_id(url),
            dates::human(until)
        ),
    )
    .with("id", pc.short_id(url))
    .with("by", by)
    .with("until", dates::rfc3339(until))
}

fn claimed_report(
    ctx: &Ctx,
    pc: &ProjectCtx,
    url: DocUrl,
    until: Timestamp,
    renewed: bool,
) -> Result<Report> {
    let title = ctx.task(url)?.title;
    let line = format!(
        "{} {} until {}  {title}",
        if renewed { "Renewed" } else { "Claimed" },
        paint(&pc.short_id(url), Style::Id),
        dates::human(until)
    );
    report(ctx, pc, url, line)
}

fn until(now: Timestamp, lease: Duration) -> Timestamp {
    let ms = i64::try_from(lease.as_millis()).unwrap_or(i64::MAX);
    Timestamp(now.as_millis().saturating_add(ms))
}

/// `30m`, `1h`, `1h30m`, `2d`, `90s`, `1w`; a bare number is minutes.
pub fn parse_duration(input: &str) -> Result<Duration> {
    let text = input.trim();
    let invalid = || {
        CliError::user(
            "invalid_duration",
            format!("invalid duration `{text}`: use e.g. 30m, 1h, 1h30m or 2d (units s m h d w)"),
        )
    };
    if let Ok(minutes) = text.parse::<u64>() {
        return (minutes > 0)
            .then(|| Duration::from_secs(minutes.saturating_mul(60)))
            .ok_or_else(invalid);
    }
    let mut total: u64 = 0;
    let mut number = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let unit: u64 = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 604_800,
            _ => return Err(invalid()),
        };
        let n: u64 = number.parse().map_err(|_| invalid())?;
        number.clear();
        total = n
            .checked_mul(unit)
            .and_then(|s| total.checked_add(s))
            .ok_or_else(invalid)?;
    }
    if !number.is_empty() || total == 0 {
        return Err(invalid());
    }
    Ok(Duration::from_secs(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        let secs = |s: &str| parse_duration(s).unwrap().as_secs();
        assert_eq!(secs("30m"), 1800);
        assert_eq!(secs("1h30m"), 5400);
        assert_eq!(secs("2d"), 172_800);
        assert_eq!(secs("90s"), 90);
        assert_eq!(secs("1w"), 604_800);
        assert_eq!(secs("15"), 900);
        for bad in ["", "0", "0m", "m", "1x", "1h30", "-5m", "1.5h"] {
            assert_eq!(
                parse_duration(bad).unwrap_err().kind,
                "invalid_duration",
                "{bad}"
            );
        }
    }
}
