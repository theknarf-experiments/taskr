//! `taskr`: a Taskwarrior-inspired task and backlog CLI over Automerge documents.

use clap::{CommandFactory, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "taskr", version, about)]
struct Cli {
    /// URL of the project document to work in.
    #[arg(long, global = true, env = "TASKR_PROJECT", value_name = "URL")]
    #[expect(dead_code, reason = "read by the first subcommands, which come next")]
    project: Option<String>,

    /// Print machine-readable JSON instead of human-readable output.
    #[arg(long, global = true)]
    #[expect(dead_code, reason = "read by the first subcommands, which come next")]
    json: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

/// taskr's subcommands. None exist yet; task, project and board subcommands come next.
#[derive(Debug, Subcommand)]
enum Command {}

fn main() -> std::io::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(command) => match command {},
        // No subcommand: show what taskr can do, like `git` does.
        None => Cli::command().print_long_help(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
