//! `taskr`: a Taskwarrior-inspired task and backlog CLI over Automerge documents.
//!
//! Exit codes: 0 ok, 1 user error, 2 usage error, 3 store locked or unreadable. With `--json`,
//! every invocation prints exactly one JSON value, errors included (`taskr serve` prints one
//! JSON value per line, as things happen).
//!
//! While `taskr serve` runs it owns the store, and every other invocation runs its command in
//! the server through the store's socket ([`relay`]). Logs go to stderr, filtered by
//! `TASKR_LOG` (`warn` by default for `serve`, off otherwise).

mod cli;
mod commands;
mod config;
mod context;
mod dates;
mod error;
mod net;
mod output;
mod relay;
mod select;
mod serve;
mod tui;

use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use crate::cli::{Cli, Command};
use crate::context::Ctx;
use crate::error::{CliError, Result};
use crate::output::{Report, Style, paint};
use crate::relay::{CommandRequest, Outcome};

fn main() -> ExitCode {
    output::init_color();
    let cli = match Cli::try_parse_from(cli::protect_negated_terms(std::env::args_os())) {
        Ok(cli) => cli,
        Err(e) => return usage_error(e),
    };
    ExitCode::from(run(cli))
}

fn run(cli: Cli) -> u8 {
    let json = cli.json;
    match cli.command {
        None => {
            // No subcommand: show what taskr can do, like `git` does.
            let _ = Cli::command().print_long_help();
            0
        }
        Some(Command::Serve(_)) => serve::main(cli),
        // Peers live in the config, not the store: no need to open it (or relay).
        Some(Command::Peer(cmd)) => render(commands::net::peer(cmd).map(Some), json).print(),
        // The board TUI opens the store itself, or joins a running `taskr serve` as a peer.
        Some(Command::Board(cli::BoardArgs { command: None, .. })) => {
            serve::init_tracing("off");
            tui::main(cli)
        }
        Some(_) => {
            serve::init_tracing("off");
            with_store(cli).print()
        }
    }
}

/// Runs a command that needs the store: in the running `taskr serve` if there is one, else
/// with the store opened here.
fn with_store(cli: Cli) -> Outcome {
    let json = cli.json;
    let data_dir = match config::data_dir() {
        Ok(dir) => dir,
        Err(e) => return render(Err(e), json),
    };
    if let Some(stream) = relay::connect(&data_dir) {
        return relay_to(stream, &cli);
    }
    match Ctx::open(cli.project.clone(), cli.actor.as_deref()) {
        Ok(ctx) => {
            let command = cli.command.expect("a command");
            render(commands::run(&ctx, command).map(Some), json)
        }
        // A server may have started meanwhile.
        Err(e) if e.kind == "store_locked" => match relay::connect(&data_dir) {
            Some(stream) => relay_to(stream, &cli),
            None => render(Err(e), json),
        },
        Err(e) => render(Err(e), json),
    }
}

fn relay_to(stream: std::os::unix::net::UnixStream, cli: &Cli) -> Outcome {
    let json = cli.json;
    let request = config::Config::load().map(|config| CommandRequest {
        version: relay::VERSION,
        argv: std::env::args_os()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        project: cli.project.clone(),
        actor: config::actor(cli.actor.as_deref(), &config),
        cwd: std::env::current_dir().ok(),
        color: output::color_enabled(),
        token_env: taskr_external::auth::TOKEN_VARS
            .iter()
            .filter_map(|&var| {
                let value = std::env::var(var).ok().filter(|v| !v.trim().is_empty())?;
                Some((var.to_owned(), value))
            })
            .collect(),
    });
    match request.and_then(|r| relay::forward(stream, r)) {
        Ok(outcome) => outcome,
        Err(e) => render(Err(e), json),
    }
}

/// What a command prints: its report, or its error (as JSON on stdout with `--json`).
pub(crate) fn render(result: Result<Option<Report>>, json: bool) -> Outcome {
    match result {
        Ok(None) => Outcome::default(),
        Ok(Some(report)) => {
            let text = if json {
                report.json.to_string()
            } else {
                report.human
            };
            Outcome {
                stdout: format!("{text}\n"),
                ..Outcome::default()
            }
        }
        Err(e) => {
            let mut outcome = Outcome {
                exit: e.exit,
                ..Outcome::default()
            };
            if json {
                outcome.stdout = format!("{}\n", e.to_json());
            } else {
                let message = e.human.as_deref().unwrap_or(&e.message);
                outcome.stderr = format!("{} {message}\n", paint("error:", Style::Category(None)));
            }
            outcome
        }
    }
}

/// Clap's error, as JSON when `--json` is on the command line; help and version print as usual.
fn usage_error(e: clap::Error) -> ExitCode {
    use clap::error::ErrorKind;
    let wants_json = std::env::args_os().any(|a| a == "--json");
    if !wants_json
        || matches!(
            e.kind(),
            ErrorKind::DisplayHelp
                | ErrorKind::DisplayVersion
                | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        )
    {
        e.exit();
    }
    let message = e.render().to_string();
    let message = message
        .trim()
        .strip_prefix("error: ")
        .unwrap_or(message.trim())
        .to_owned();
    let err = CliError::usage(message);
    println!("{}", err.to_json());
    ExitCode::from(err.exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
