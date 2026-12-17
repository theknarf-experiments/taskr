//! `taskr`: a Taskwarrior-inspired task and backlog CLI over Automerge documents.
//!
//! Exit codes: 0 ok, 1 user error, 2 usage error, 3 store locked or unreadable. With `--json`,
//! every invocation prints exactly one JSON value, errors included.

mod cli;
mod commands;
mod config;
mod context;
mod dates;
mod error;
mod output;
mod select;

use std::io::Write;
use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use crate::cli::Cli;
use crate::context::Ctx;
use crate::error::{CliError, Result};
use crate::output::{Report, Style, paint};

fn main() -> ExitCode {
    output::init_color();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => return usage_error(e),
    };
    let json = cli.json;
    match run(cli) {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(report)) => {
            print_report(&report, json);
            ExitCode::SUCCESS
        }
        Err(e) => {
            if json {
                println!("{}", e.to_json());
            } else {
                eprintln!("{} {}", paint("error:", Style::Category(None)), e.message);
            }
            ExitCode::from(e.exit)
        }
    }
}

fn run(cli: Cli) -> Result<Option<Report>> {
    let Some(command) = cli.command else {
        // No subcommand: show what taskr can do, like `git` does.
        Cli::command().print_long_help()?;
        return Ok(None);
    };
    let ctx = Ctx::open(cli.project, cli.actor.as_deref())?;
    commands::run(&ctx, command).map(Some)
}

fn print_report(report: &Report, json: bool) {
    let mut out = std::io::stdout().lock();
    let text = if json {
        report.json.to_string()
    } else {
        report.human.clone()
    };
    // A closed pipe (`taskr list | head`) is not an error worth reporting.
    let _ = writeln!(out, "{text}");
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
