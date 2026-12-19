//! Where credentials come from (design §10.1): GitHub's token, and Jira's.
//!
//! In order: `TASKR_GITHUB_TOKEN`, `GH_TOKEN`, `GITHUB_TOKEN`, then, if the GitHub CLI is
//! installed, `gh auth token --hostname <host>`. That one `gh` invocation is the only one taskr
//! ever makes: we borrow its token and nothing else; every API call is our own request.
//!
//! The token lives only in memory. [`Token`]'s `Debug` hides it, nothing logs it, and it is never
//! written to a document, a config file or the cache.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::http::Auth;
use crate::{Error, Result, Service};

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
    /// A `~/.netrc` entry.
    Netrc,
    /// Handed in by the caller.
    Given,
}

impl std::fmt::Display for TokenSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Env(var) => write!(f, "${var}"),
            Self::GhCli => write!(f, "gh auth token"),
            Self::Netrc => write!(f, "~/.netrc"),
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
            service: Service::Github,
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

// --- Jira ----------------------------------------------------------------------------------------

/// The environment variables holding a Jira API token (Cloud) or personal access token (Data
/// Center), in order. `JIRA_API_TOKEN` is the one jira-cli reads too.
pub const JIRA_TOKEN_VARS: [&str; 2] = ["TASKR_JIRA_TOKEN", "JIRA_API_TOKEN"];

/// The environment variables holding the Jira user (Cloud: the account's email), in order.
pub const JIRA_USER_VARS: [&str; 3] = ["TASKR_JIRA_USER", "JIRA_USER", "JIRA_EMAIL"];

/// Forces how taskr authenticates to Jira: `basic` (user and token) or `bearer` (token only).
pub const JIRA_AUTH_VAR: &str = "TASKR_JIRA_AUTH";

/// Every variable a relayed command carries to `taskr serve` (memory only).
pub fn relayed_vars() -> impl Iterator<Item = &'static str> {
    TOKEN_VARS
        .into_iter()
        .chain(JIRA_TOKEN_VARS)
        .chain(JIRA_USER_VARS)
        .chain([JIRA_AUTH_VAR])
}

/// Where else Jira credentials may come from: the files [`find_jira_auth`] reads.
#[derive(Debug, Clone, Default)]
pub struct JiraSources {
    /// `~/.netrc` (`machine <host> login <user> password <token>`).
    pub netrc: Option<PathBuf>,
    /// jira-cli's config (`~/.config/.jira/.config.yml`): its `login` and `auth_type`, when its
    /// `server` is this host.
    pub jira_cli: Option<PathBuf>,
}

impl JiraSources {
    /// The usual places under the home directory (`$NETRC` overrides `~/.netrc`, and
    /// `$JIRA_CONFIG_FILE` jira-cli's config, as they do for curl and jira-cli).
    pub fn home(env: impl Fn(&str) -> Option<String>) -> Self {
        let home = env("HOME").map(PathBuf::from);
        Self {
            netrc: env("NETRC")
                .map(PathBuf::from)
                .or_else(|| home.as_ref().map(|h| h.join(".netrc"))),
            jira_cli: env("JIRA_CONFIG_FILE")
                .map(PathBuf::from)
                .or_else(|| home.as_ref().map(|h| h.join(".config/.jira/.config.yml"))),
        }
    }
}

/// How to authenticate to the Jira at `host`.
///
/// - The token: `TASKR_JIRA_TOKEN`, `JIRA_API_TOKEN`, else the `password` of `~/.netrc`'s entry
///   for `host`.
/// - The user: `TASKR_JIRA_USER`, `JIRA_USER`, `JIRA_EMAIL`, else the netrc entry's `login`,
///   else jira-cli's `login` (when its `server` is `host`).
/// - Basic auth (`user:token`) when there is a user, bearer (a Data Center personal access
///   token) when there isn't; `TASKR_JIRA_AUTH=basic|bearer` (or jira-cli's `auth_type`) decides
///   otherwise. Jira Cloud (`cloud`) only takes basic auth, so it needs a user.
pub fn find_jira_auth(
    host: &str,
    cloud: bool,
    env: impl Fn(&str) -> Option<String>,
    sources: &JiraSources,
) -> Result<Auth> {
    let var = |names: &[&'static str]| -> Option<(String, &'static str)> {
        names.iter().find_map(|&n| {
            let v = env(n)?.trim().to_owned();
            (!v.is_empty()).then_some((v, n))
        })
    };
    let netrc = sources.netrc.as_deref().and_then(|p| netrc_entry(p, host));
    let cli = sources
        .jira_cli
        .as_deref()
        .and_then(|p| jira_cli_config(p, host));
    let token = match var(&JIRA_TOKEN_VARS) {
        Some((secret, name)) => Some(Token::new(secret, TokenSource::Env(name))),
        None => netrc
            .as_ref()
            .and_then(|(_, password)| password.clone())
            .map(|p| Token::new(p, TokenSource::Netrc)),
    };
    let Some(token) = token else {
        return Err(Error::NoToken {
            service: Service::Jira,
            host: host.to_owned(),
        });
    };
    let user = var(&JIRA_USER_VARS)
        .map(|(u, _)| u)
        .or_else(|| netrc.as_ref().and_then(|(login, _)| login.clone()))
        .or_else(|| cli.as_ref().and_then(|c| c.login.clone()));
    let mode = env(JIRA_AUTH_VAR)
        .or_else(|| cli.as_ref().and_then(|c| c.auth_type.clone()))
        .map(|m| m.trim().to_ascii_lowercase());
    match (mode.as_deref(), user) {
        (Some("bearer"), _) if !cloud => Ok(Auth::Bearer(token)),
        (Some("basic") | None, Some(user)) => Ok(Auth::Basic { user, token }),
        (Some("bearer"), _) => Err(Error::Config(
            "Jira Cloud doesn't take bearer tokens: unset TASKR_JIRA_AUTH and set JIRA_USER to \
             your account's email"
                .into(),
        )),
        (_, None) if cloud => Err(Error::Config(format!(
            "Jira Cloud needs your account's email with the API token: set JIRA_USER (or add a \
             `machine {host} login <email> password <token>` line to ~/.netrc)"
        ))),
        (Some("basic"), None) => Err(Error::Config(
            "TASKR_JIRA_AUTH=basic needs a user: set JIRA_USER".into(),
        )),
        (Some(other), _) if other != "basic" && other != "bearer" => Err(Error::Config(format!(
            "invalid {JIRA_AUTH_VAR} `{other}`: use basic or bearer"
        ))),
        _ => Ok(Auth::Bearer(token)),
    }
}

/// The `(login, password)` of the netrc entry for `host` (else of its `default` entry).
fn netrc_entry(path: &Path, host: &str) -> Option<(Option<String>, Option<String>)> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_netrc(&text, host)
}

pub fn parse_netrc(text: &str, host: &str) -> Option<(Option<String>, Option<String>)> {
    #[derive(PartialEq)]
    enum Kind {
        Host,
        Default,
        Other,
    }
    let mut entries: Vec<(Kind, Option<String>, Option<String>)> = Vec::new();
    let mut words = text
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .flat_map(str::split_whitespace);
    while let Some(word) = words.next() {
        match word {
            "machine" => {
                let name = words.next().unwrap_or("");
                let kind = if name.eq_ignore_ascii_case(host) {
                    Kind::Host
                } else {
                    Kind::Other
                };
                entries.push((kind, None, None));
            }
            "default" => entries.push((Kind::Default, None, None)),
            "login" | "password" | "account" => {
                let value = words.next().map(str::to_owned);
                if let Some(entry) = entries.last_mut() {
                    match word {
                        "login" => entry.1 = value,
                        "password" => entry.2 = value,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let pick = |kind: Kind| {
        entries
            .iter()
            .find(|e| e.0 == kind)
            .map(|e| (e.1.clone(), e.2.clone()))
    };
    pick(Kind::Host).or_else(|| pick(Kind::Default))
}

/// What taskr reads from jira-cli's config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JiraCliConfig {
    pub login: Option<String>,
    pub auth_type: Option<String>,
}

/// jira-cli's `login` and `auth_type`, if its `server` is `host`.
fn jira_cli_config(path: &Path, host: &str) -> Option<JiraCliConfig> {
    parse_jira_cli_config(&std::fs::read_to_string(path).ok()?, host)
}

/// Reads the top-level `server`, `login` and `auth_type` keys of jira-cli's YAML config (plain
/// `key: value` lines; nothing else of it is needed).
pub fn parse_jira_cli_config(text: &str, host: &str) -> Option<JiraCliConfig> {
    let mut server = None;
    let mut config = JiraCliConfig::default();
    for line in text.lines() {
        if line.starts_with([' ', '\t', '-', '#']) {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']).trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "server" => server = Some(value.to_owned()),
            "login" => config.login = Some(value.to_owned()),
            "auth_type" => config.auth_type = Some(value.to_owned()),
            _ => {}
        }
    }
    let server = server?;
    let server_host = server
        .split_once("://")
        .map_or(server.as_str(), |(_, rest)| rest)
        .split(['/', ':'])
        .next()
        .unwrap_or("");
    server_host.eq_ignore_ascii_case(host).then_some(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn reads_netrc() {
        let text = "machine other.io login a password b\n\
                    # comment\n\
                    machine acme.atlassian.net\n  login me@acme.io\n  password tok\n\
                    default login anon password x\n";
        assert_eq!(
            parse_netrc(text, "acme.atlassian.net"),
            Some((Some("me@acme.io".into()), Some("tok".into())))
        );
        assert_eq!(
            parse_netrc(text, "nope.io"),
            Some((Some("anon".into()), Some("x".into())))
        );
        assert_eq!(parse_netrc("machine a login b", "c"), None);
    }

    #[test]
    fn reads_jira_cli_config() {
        let text = "installation: Cloud\nserver: https://acme.atlassian.net\nlogin: me@acme.io\n\
                    auth_type: basic\nproject:\n  key: ABC\n";
        assert_eq!(
            parse_jira_cli_config(text, "acme.atlassian.net"),
            Some(JiraCliConfig {
                login: Some("me@acme.io".into()),
                auth_type: Some("basic".into()),
            })
        );
        assert_eq!(parse_jira_cli_config(text, "other.io"), None);
    }

    #[test]
    fn jira_auth_modes() {
        let none = JiraSources::default();
        let basic = find_jira_auth(
            "acme.atlassian.net",
            true,
            env(&[("JIRA_API_TOKEN", "t"), ("JIRA_USER", "me@acme.io")]),
            &none,
        )
        .unwrap();
        assert!(matches!(basic, Auth::Basic { ref user, .. } if user == "me@acme.io"));
        // Cloud without a user: an error saying so.
        let e = find_jira_auth(
            "acme.atlassian.net",
            true,
            env(&[("JIRA_API_TOKEN", "t")]),
            &none,
        )
        .unwrap_err();
        assert!(e.to_string().contains("JIRA_USER"), "{e}");
        // Data Center without a user: a personal access token.
        let pat = find_jira_auth("jira.corp", false, env(&[("TASKR_JIRA_TOKEN", "t")]), &none);
        assert!(matches!(pat, Ok(Auth::Bearer(_))));
        // Forced bearer even with a user.
        let forced = find_jira_auth(
            "jira.corp",
            false,
            env(&[
                ("JIRA_API_TOKEN", "t"),
                ("JIRA_USER", "u"),
                (JIRA_AUTH_VAR, "bearer"),
            ]),
            &none,
        );
        assert!(matches!(forced, Ok(Auth::Bearer(_))));
        // Nothing at all.
        let e = find_jira_auth("jira.corp", false, env(&[]), &none).unwrap_err();
        assert_eq!(e.kind(), "no_token");
    }

    #[test]
    fn jira_auth_from_netrc() {
        let dir = tempfile::tempdir().unwrap();
        let netrc = dir.path().join("netrc");
        std::fs::write(
            &netrc,
            "machine acme.atlassian.net login me@acme.io password tok\n",
        )
        .unwrap();
        let sources = JiraSources {
            netrc: Some(netrc),
            jira_cli: None,
        };
        let auth = find_jira_auth("acme.atlassian.net", true, env(&[]), &sources).unwrap();
        match auth {
            Auth::Basic { user, token } => {
                assert_eq!(user, "me@acme.io");
                assert_eq!(token.source, TokenSource::Netrc);
            }
            other => panic!("{other:?}"),
        }
    }
}
