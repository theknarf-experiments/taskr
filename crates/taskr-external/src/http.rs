//! A small blocking client for the REST APIs of GitHub and Jira, on ureq (rustls with ring, webpki
//! roots).
//!
//! Blocking on purpose: taskr's commands run on plain threads (the store's own calls block on its
//! runtime and must not be called from inside one), and `taskr serve` runs externals on a thread
//! of its own.
//!
//! It handles what every endpoint shares: the credentials (a bearer token, or Jira's basic
//! `user:token`), GitHub's media type and API version, GitHub's paging through
//! `Link: <…>; rel="next"`, conditional requests (`If-None-Match` → 304), and rate limits:
//! a `Retry-After` up to [`Client::max_retry_wait`] is waited out (a few times), anything longer,
//! and a used-up quota (`x-ratelimit-remaining: 0`), is an [`Error::RateLimited`] saying when to
//! come back.

use std::time::Duration;

use serde::de::DeserializeOwned;

use crate::auth::Token;
use crate::{Error, RateLimit, Result, Service};

/// GitHub's REST API version we speak.
pub const API_VERSION: &str = "2022-11-28";

/// The most pages one listing follows (100 items each).
const MAX_PAGES: usize = 100;

/// How many times a request waits out a `Retry-After`.
const MAX_RETRIES: usize = 3;

/// How requests authenticate.
#[derive(Clone, Debug)]
pub enum Auth {
    /// `Authorization: Bearer <token>` (GitHub; Jira Data Center personal access tokens).
    Bearer(Token),
    /// `Authorization: Basic base64(user:token)` (Jira Cloud: email and API token).
    Basic { user: String, token: Token },
}

impl Auth {
    fn header(&self) -> String {
        match self {
            Self::Bearer(token) => format!("Bearer {}", token.secret()),
            Self::Basic { user, token } => {
                format!(
                    "Basic {}",
                    base64(format!("{user}:{}", token.secret()).as_bytes())
                )
            }
        }
    }
}

/// Standard base64, with padding.
pub fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A configured connection to one GitHub or Jira API.
pub struct Client {
    agent: ureq::Agent,
    base: String,
    service: Service,
    auth: Auth,
    /// The longest `Retry-After` waited out before giving up with [`Error::RateLimited`].
    pub max_retry_wait: Duration,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("service", &self.service)
            .field("base", &self.base)
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

/// An HTTP answer, status and all (4xx/5xx included).
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// The first header named `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The `rel="next"` URL of the `Link` header.
    pub fn next_page(&self) -> Option<String> {
        next_link(self.header("link")?)
    }

    /// The service's error message (GitHub's `message` and `errors`, Jira's `errorMessages` and
    /// `errors`), else the body as text.
    pub fn message(&self) -> String {
        let json = serde_json::from_slice::<serde_json::Value>(&self.body).ok();
        if let Some(jira) = json.as_ref().and_then(jira_message) {
            return jira;
        }
        json.and_then(|v| {
            let message = v.get("message")?.as_str()?.to_owned();
            // Validation failures (422) explain themselves in `errors`.
            let details: Vec<String> = v
                .get("errors")
                .and_then(|e| e.as_array())
                .map(|errors| {
                    errors
                        .iter()
                        .filter_map(|e| {
                            e.get("message")
                                .and_then(|m| m.as_str())
                                .map(str::to_owned)
                                .or_else(|| {
                                    let field = e.get("field")?.as_str()?;
                                    let code = e.get("code")?.as_str()?;
                                    Some(format!("{field}: {code}"))
                                })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(if details.is_empty() {
                message
            } else {
                format!("{message} ({})", details.join("; "))
            })
        })
        .unwrap_or_else(|| String::from_utf8_lossy(&self.body).trim().to_owned())
    }
}

/// Jira's `{"errorMessages": […], "errors": {field: message}}`, if that's what `v` is.
fn jira_message(v: &serde_json::Value) -> Option<String> {
    let messages = v.get("errorMessages").and_then(|m| m.as_array());
    let errors = v.get("errors").and_then(|e| e.as_object());
    if messages.is_none() && errors.is_none() {
        return None;
    }
    let mut parts: Vec<String> = messages
        .into_iter()
        .flatten()
        .filter_map(|m| m.as_str().map(str::to_owned))
        .collect();
    for (field, message) in errors.into_iter().flatten() {
        parts.push(format!(
            "{field}: {}",
            message.as_str().unwrap_or("invalid")
        ));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// The `rel="next"` target of a `Link` header value.
pub fn next_link(link: &str) -> Option<String> {
    link.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        let is_next = params
            .split(';')
            .any(|p| p.trim().eq_ignore_ascii_case("rel=\"next\""));
        is_next.then(|| {
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
    })
}

/// A `GET` that may be answered with 304.
#[derive(Debug)]
pub enum Fetched<T> {
    /// 304: unchanged since the ETag we sent.
    NotModified,
    /// The value, and its ETag (to send next time).
    Fresh { value: T, etag: Option<String> },
}

/// Every page of a listing.
#[derive(Debug)]
pub struct Pages<T> {
    pub items: Vec<T>,
    /// The first page's ETag.
    pub etag: Option<String>,
}

impl Client {
    /// A client for the GitHub API at `base` (e.g. `https://api.github.com`).
    pub fn new(base: &str, token: Token) -> Self {
        Self::with(Service::Github, base, Auth::Bearer(token))
    }

    /// A client for the Jira site at `base` (e.g. `https://acme.atlassian.net`).
    pub fn jira(base: &str, auth: Auth) -> Self {
        Self::with(Service::Jira, base, auth)
    }

    pub fn with(service: Service, base: &str, auth: Auth) -> Self {
        // rustls deprecates its ring provider (no post-quantum key exchange) to steer towards
        // aws-lc-rs, which needs a C toolchain and CMake; ring keeps the build pure Rust and
        // is the provider iroh already uses here.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(std::sync::Arc::new(provider))
            .build();
        let config = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent(concat!("taskr/", env!("CARGO_PKG_VERSION")))
            .build();
        Self {
            agent: config.into(),
            base: base.trim_end_matches('/').to_owned(),
            service,
            auth,
            max_retry_wait: Duration::from_secs(60),
        }
    }

    /// The API base URL.
    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn service(&self) -> Service {
        self.service
    }

    /// `path` (starting with `/`) on this API, or an absolute URL as is.
    pub fn url(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_owned()
        } else {
            format!("{}{path}", self.base)
        }
    }

    /// Sends one request, waiting out short `Retry-After`s, and returns the answer whatever its
    /// status, except rate limits (→ [`Error::RateLimited`]) and transport failures.
    pub fn send(
        &self,
        method: &str,
        url: &str,
        etag: Option<&str>,
        body: Option<&serde_json::Value>,
    ) -> Result<Response> {
        let mut attempt = 0;
        loop {
            let response = self.send_once(method, url, etag, body)?;
            match rate_limit(self.service, &response) {
                None => return Ok(response),
                Some(limit) => {
                    let wait = limit.retry_after.map(Duration::from_secs);
                    match wait {
                        Some(wait) if attempt < MAX_RETRIES && wait <= self.max_retry_wait => {
                            tracing::info!(secs = wait.as_secs(), service = %self.service, "asked to wait");
                            std::thread::sleep(wait);
                            attempt += 1;
                        }
                        _ => return Err(Error::RateLimited(limit)),
                    }
                }
            }
        }
    }

    fn send_once(
        &self,
        method: &str,
        url: &str,
        etag: Option<&str>,
        body: Option<&serde_json::Value>,
    ) -> Result<Response> {
        let mut request = ureq::http::Request::builder()
            .method(method)
            .uri(url)
            .header("authorization", self.auth.header());
        request = match self.service {
            Service::Github => request
                .header("accept", "application/vnd.github+json")
                .header("x-github-api-version", API_VERSION),
            // Without it, Jira may answer a basic-auth failure with a CAPTCHA challenge.
            Service::Jira => request
                .header("accept", "application/json")
                .header("x-atlassian-token", "no-check"),
        };
        if let Some(etag) = etag {
            request = request.header("if-none-match", etag);
        }
        let bytes = match body {
            Some(json) => {
                request = request.header("content-type", "application/json");
                serde_json::to_vec(json).map_err(|e| Error::Invalid(e.to_string()))?
            }
            None => Vec::new(),
        };
        let request = request
            .body(bytes)
            .map_err(|e| Error::Invalid(format!("bad request to {url}: {e}")))?;
        let mut response = self
            .agent
            .run(request)
            .map_err(|e| self.network(method, url, e))?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        let body = response
            .body_mut()
            .with_config()
            .limit(64 << 20)
            .read_to_vec()
            .map_err(|e| self.network(method, url, e))?;
        Ok(Response {
            status,
            headers,
            body,
        })
    }

    fn network(&self, method: &str, url: &str, e: impl std::fmt::Display) -> Error {
        Error::Network {
            service: self.service,
            message: format!("{method} {url}: {e}"),
        }
    }

    /// `GET path` as JSON; 304 when `etag` still matches.
    pub fn get<T: DeserializeOwned>(&self, path: &str, etag: Option<&str>) -> Result<Fetched<T>> {
        let url = self.url(path);
        let response = self.send("GET", &url, etag, None)?;
        if response.status == 304 {
            return Ok(Fetched::NotModified);
        }
        check(self.service, &response, &url)?;
        Ok(Fetched::Fresh {
            etag: response.header("etag").map(str::to_owned),
            value: decode(self.service, &response, &url)?,
        })
    }

    /// `GET path` as JSON, unconditionally.
    pub fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = self.url(path);
        let response = self.send("GET", &url, None, None)?;
        check(self.service, &response, &url)?;
        decode(self.service, &response, &url)
    }

    /// Every page of the listing at `path`, following `rel="next"`. `items` picks the list out
    /// of a page (the page itself for most endpoints, `items` for search). The first page is
    /// conditional on `etag`: a 304 means nothing changed and no page is fetched.
    pub fn get_pages<T: DeserializeOwned>(
        &self,
        path: &str,
        etag: Option<&str>,
        items: impl Fn(serde_json::Value) -> Option<serde_json::Value>,
    ) -> Result<Fetched<Pages<T>>> {
        let mut url = self.url(path);
        let mut all = Vec::new();
        let mut first_etag = None;
        for page in 0..MAX_PAGES {
            let response = self.send("GET", &url, if page == 0 { etag } else { None }, None)?;
            if response.status == 304 && page == 0 {
                return Ok(Fetched::NotModified);
            }
            check(self.service, &response, &url)?;
            if page == 0 {
                first_etag = response.header("etag").map(str::to_owned);
            }
            let value: serde_json::Value = decode(self.service, &response, &url)?;
            let list = items(value).ok_or_else(|| Error::Decode {
                service: self.service,
                what: url.clone(),
                message: "no list of items".into(),
            })?;
            let page_items: Vec<T> = serde_json::from_value(list).map_err(|e| Error::Decode {
                service: self.service,
                what: url.clone(),
                message: e.to_string(),
            })?;
            all.extend(page_items);
            match response.next_page() {
                Some(next) => url = next,
                None => {
                    return Ok(Fetched::Fresh {
                        value: Pages {
                            items: all,
                            etag: first_etag,
                        },
                        etag: None,
                    });
                }
            }
        }
        Err(Error::Decode {
            service: self.service,
            what: path.to_owned(),
            message: format!("more than {MAX_PAGES} pages"),
        })
    }

    /// `method path` with a JSON body; the JSON answer.
    pub fn write<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T> {
        let url = self.url(path);
        let response = self.send(method, &url, None, Some(body))?;
        check(self.service, &response, &url)?;
        decode(self.service, &response, &url)
    }

    /// `method path` with a JSON body, for endpoints that answer with no content (Jira's 204s).
    pub fn write_empty(&self, method: &str, path: &str, body: &serde_json::Value) -> Result<()> {
        let url = self.url(path);
        let response = self.send(method, &url, None, Some(body))?;
        check(self.service, &response, &url)
    }
}

/// The rate limit `response` reports, if it is one: 429, or 403 with a used-up quota, a
/// `Retry-After`, or the secondary limit's message.
fn rate_limit(service: Service, response: &Response) -> Option<RateLimit> {
    if response.status != 403 && response.status != 429 {
        return None;
    }
    let retry_after = response
        .header("retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok());
    let exhausted = response.header("x-ratelimit-remaining") == Some("0");
    let message = response.message().to_ascii_lowercase();
    let secondary = message.contains("secondary rate limit") || message.contains("abuse");
    if response.status == 403 && retry_after.is_none() && !exhausted && !secondary {
        return None; // A plain permission error.
    }
    let reset = response
        .header("x-ratelimit-reset")
        .and_then(|v| v.trim().parse::<i64>().ok());
    Some(RateLimit {
        service,
        secondary: service == Service::Github
            && (secondary || (!exhausted && retry_after.is_some())),
        retry_after,
        reset: if exhausted { reset } else { None },
    })
}

/// Turns an error status into an [`Error`].
pub fn check(service: Service, response: &Response, what: &str) -> Result<()> {
    let hint = match service {
        Service::Github => "check the token: `gh auth status`, or GH_TOKEN",
        Service::Jira => {
            "check the credentials: Jira Cloud takes your email (JIRA_USER) and an API token \
             (JIRA_API_TOKEN), Data Center a personal access token"
        }
    };
    match response.status {
        200..=299 => Ok(()),
        401 | 403 => Err(Error::Auth {
            service,
            status: response.status,
            message: format!("{} ({hint})", response.message()),
        }),
        404 => Err(Error::NotFound {
            service,
            what: what.to_owned(),
        }),
        410 => Err(Error::Gone {
            service,
            what: what.to_owned(),
        }),
        status => Err(Error::Http {
            service,
            status,
            what: what.to_owned(),
            message: response.message(),
        }),
    }
}

fn decode<T: DeserializeOwned>(service: Service, response: &Response, what: &str) -> Result<T> {
    serde_json::from_slice(&response.body).map_err(|e| Error::Decode {
        service,
        what: what.to_owned(),
        message: e.to_string(),
    })
}

/// Percent-encodes a query parameter value.
pub fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_next_link() {
        let link = "<https://api.github.com/repositories/1/issues?page=2>; rel=\"next\", \
                    <https://api.github.com/repositories/1/issues?page=5>; rel=\"last\"";
        assert_eq!(
            next_link(link).as_deref(),
            Some("https://api.github.com/repositories/1/issues?page=2")
        );
        assert_eq!(next_link("<x>; rel=\"prev\""), None);
    }

    #[test]
    fn encodes_base64() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"me@x.io:tok"), "bWVAeC5pbzp0b2s=");
    }

    #[test]
    fn reads_jira_errors() {
        let r = Response {
            status: 400,
            headers: Vec::new(),
            body: br#"{"errorMessages":["Bad JQL"],"errors":{"summary":"required"}}"#.to_vec(),
        };
        assert_eq!(r.message(), "Bad JQL; summary: required");
    }

    #[test]
    fn encodes_queries() {
        assert_eq!(
            encode_query("repo:o/r is:issue"),
            "repo%3Ao%2Fr%20is%3Aissue"
        );
    }
}
