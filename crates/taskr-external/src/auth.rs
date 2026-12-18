//! Where the GitHub token comes from (design §10.1).
//!
//! In order: `TASKR_GITHUB_TOKEN`, `GH_TOKEN`, `GITHUB_TOKEN`, then, if the GitHub CLI is
//! installed, `gh auth token --hostname <host>`. That one `gh` invocation is the only one taskr
//! ever makes: we borrow its token and nothing else; every API call is our own request.
//!
//! The token lives only in memory. [`Token`]'s `Debug` hides it, nothing logs it, and it is never
//! written to a document, a config file or the cache.

use std::ffi::OsStr;
use std::process::{Command, Stdio};

use crate::{Error, Result};

/// The environment variables searched, in order.
pub const TOKEN_VARS: [&str; 3] = ["TASKR_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"];

/// A GitHub token, and where it came from.
#[derive(Clone)]
pub struct Token {
    secret: String,
    /// Where it came from (an environment variable's name, or `gh`); safe to show.
    pub source: TokenSource,
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Token")
            .field("secret", &"<redacted>")
            .field("source", &self.source)
            .finish()
    }
}

impl Token {
    /// A token given directly (tests, or a caller with its own source).
    pub fn new(secret: impl Into<String>, source: TokenSource) -> Self {
        Self {
            secret: secret.into(),
            source,
        }
    }

    pub(crate) fn secret(&self) -> &str {
        &self.secret
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenSource {
    /// An environment variable.
    Env(&'static str),
    /// `gh auth token`.
    GhCli,
    /// Handed in by the caller.
    Given,
}

impl std::fmt::Display for TokenSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Env(var) => write!(f, "${var}"),
            Self::GhCli => write!(f, "gh auth token"),
            Self::Given => write!(f, "given"),
        }
    }
}

/// The token for `host`: from `env` (a lookup of the variables in [`TOKEN_VARS`], so callers can
/// put a relayed client's environment first), else from `gh` on `PATH`.
pub fn find_token(host: &str, env: impl Fn(&str) -> Option<String>) -> Result<Token> {
    find_token_with(host, env, OsStr::new("gh"))
}

/// [`find_token`] with the GitHub CLI at `gh` (a path or a name looked up on `PATH`).
pub fn find_token_with(
    host: &str,
    env: impl Fn(&str) -> Option<String>,
    gh: &OsStr,
) -> Result<Token> {
    for var in TOKEN_VARS {
        if let Some(value) = env(var) {
            let value = value.trim();
            if !value.is_empty() {
                return Ok(Token::new(value, TokenSource::Env(var)));
            }
        }
    }
    match gh_token(host, gh) {
        Some(secret) => Ok(Token::new(secret, TokenSource::GhCli)),
        None => Err(Error::NoToken {
            host: host.to_owned(),
        }),
    }
}

/// `gh auth token --hostname <host>`'s output, if `gh` is installed and logged in to `host`.
fn gh_token(host: &str, gh: &OsStr) -> Option<String> {
    let output = Command::new(gh)
        .args(["auth", "token", "--hostname", host])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::debug!(error = %e, "running `gh auth token` failed");
            }
            return None;
        }
    };
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8(output.stdout).ok()?;
    let token = token.trim();
    (!token.is_empty() && !token.contains(char::is_whitespace)).then(|| token.to_owned())
}
