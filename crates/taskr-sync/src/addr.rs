//! Peer addresses as written in config and on the command line (design §9.2).
//!
//! | Form | Transport |
//! |---|---|
//! | `iroh:<endpoint-id>` | Iroh, found through n0's address lookup and relays |
//! | `iroh:<endpoint-id>@<ip:port>,<relay-url>,…` | Iroh with known direct addresses and/or relays (LAN, or relays off) |
//! | `veilid:VLD0:<key>:<encryption-key>` | Veilid, by the peer's stable DHT address |
//! | `veilid:<route-blob>` | Veilid, by a raw private route blob (stale after the peer's route changes) |
//! | `ssh://[user@]host[:port]/path` | `ssh host taskr serve --stdio` (dialled elsewhere) |
//! | `unix:/path/to/socket` | a local `taskr serve` (dialled elsewhere) |
//! | `tcp:<ip:port>` | `taskr serve --listen tcp:…`, plain TCP (dialled elsewhere) |
//! | `ws://…`, `wss://…` | WebSocket (dialled elsewhere) |
//!
//! Parsing does not depend on which transports are compiled in, so a config file reads the same
//! in every build; dialling an address whose transport is missing fails with
//! [`crate::Error::Unsupported`].

use std::{fmt, net::SocketAddr, path::PathBuf, str::FromStr};

/// Why an address did not parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid peer address {input:?}: {why}")]
pub struct AddrParseError {
    pub input: String,
    pub why: String,
}

fn invalid(input: &str, why: impl Into<String>) -> AddrParseError {
    AddrParseError {
        input: input.to_owned(),
        why: why.into(),
    }
}

/// Where a peer can be reached.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PeerAddr {
    Iroh(IrohAddr),
    Veilid(VeilidAddr),
    /// `ssh://…`: the whole URL.
    Ssh(String),
    /// `unix:<path>`.
    Unix(PathBuf),
    /// `tcp:<ip:port>`: plain TCP. The Subduction handshake authenticates the peer, but nothing
    /// encrypts the traffic, so it is for loopback, LANs and tunnels.
    Tcp(SocketAddr),
    /// `ws://…` or `wss://…`: the whole URL.
    Ws(String),
}

/// An Iroh endpoint: its id (an Ed25519 public key, 64 hex digits, as iroh displays it), plus
/// optionally direct addresses and relay URLs to try.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IrohAddr {
    pub endpoint_id: [u8; 32],
    pub direct: Vec<SocketAddr>,
    /// Relay URLs (`http://` or `https://`).
    pub relays: Vec<String>,
}

impl IrohAddr {
    /// The address with only the endpoint id (found through address lookup).
    pub fn id_only(&self) -> Self {
        Self {
            endpoint_id: self.endpoint_id,
            direct: Vec::new(),
            relays: Vec::new(),
        }
    }
}

/// A Veilid address, in `subduction_veilid`'s string form: a DHT record (`VLD0:<key>:<enc>`,
/// stable) or a route blob (URL-safe base64, no `:`). Checked only loosely here; the Veilid
/// transport parses it fully when dialling.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VeilidAddr(pub String);

impl VeilidAddr {
    /// Whether this is a stable DHT address rather than a route blob.
    pub fn is_record(&self) -> bool {
        self.0.contains(':')
    }
}

impl FromStr for PeerAddr {
    type Err = AddrParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if let Some(rest) = s.strip_prefix("iroh:") {
            return parse_iroh(s, rest).map(Self::Iroh);
        }
        if let Some(rest) = s.strip_prefix("veilid:") {
            return parse_veilid(s, rest).map(Self::Veilid);
        }
        if let Some(rest) = s.strip_prefix("ssh://") {
            if rest.is_empty() || rest.starts_with('/') {
                return Err(invalid(s, "missing host"));
            }
            return Ok(Self::Ssh(s.to_owned()));
        }
        if let Some(rest) = s.strip_prefix("unix:") {
            if rest.is_empty() {
                return Err(invalid(s, "missing socket path"));
            }
            return Ok(Self::Unix(PathBuf::from(rest)));
        }
        if let Some(rest) = s.strip_prefix("tcp:") {
            let addr = rest
                .parse::<SocketAddr>()
                .map_err(|_| invalid(s, "expected tcp:<ip:port>"))?;
            return Ok(Self::Tcp(addr));
        }
        if let Some(rest) = s.strip_prefix("ws://").or_else(|| s.strip_prefix("wss://")) {
            if rest.is_empty() {
                return Err(invalid(s, "missing host"));
            }
            return Ok(Self::Ws(s.to_owned()));
        }
        Err(invalid(
            s,
            "unknown scheme (expected iroh:, veilid:, ssh://, unix:, tcp:, ws:// or wss://)",
        ))
    }
}

fn parse_iroh(input: &str, rest: &str) -> Result<IrohAddr, AddrParseError> {
    let (id, extra) = match rest.split_once('@') {
        Some((id, extra)) => (id, Some(extra)),
        None => (rest, None),
    };
    let endpoint_id = hex::decode(id)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or_else(|| invalid(input, "the endpoint id must be 64 hex digits"))?;
    let (mut direct, mut relays) = (Vec::new(), Vec::new());
    for part in extra.into_iter().flat_map(|e| e.split(',')) {
        if part.starts_with("https://") || part.starts_with("http://") {
            relays.push(part.to_owned());
        } else {
            let addr = part
                .parse::<SocketAddr>()
                .map_err(|_| invalid(input, format!("{part:?} is not ip:port or a relay URL")))?;
            direct.push(addr);
        }
    }
    if extra.is_some() && direct.is_empty() && relays.is_empty() {
        return Err(invalid(input, "nothing after '@'"));
    }
    Ok(IrohAddr {
        endpoint_id,
        direct,
        relays,
    })
}

fn parse_veilid(input: &str, rest: &str) -> Result<VeilidAddr, AddrParseError> {
    let ok_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_');
    if rest.is_empty() || !rest.chars().all(ok_char) {
        return Err(invalid(
            input,
            "expected VLD0:<key>:<encryption-key> or a route blob",
        ));
    }
    if rest.contains(':') && rest.split(':').any(str::is_empty) {
        return Err(invalid(input, "empty part in a DHT address"));
    }
    Ok(VeilidAddr(rest.to_owned()))
}

impl fmt::Display for PeerAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Iroh(a) => write!(f, "{a}"),
            Self::Veilid(a) => write!(f, "{a}"),
            Self::Ssh(url) | Self::Ws(url) => f.write_str(url),
            Self::Unix(path) => write!(f, "unix:{}", path.display()),
            Self::Tcp(addr) => write!(f, "tcp:{addr}"),
        }
    }
}

impl fmt::Display for IrohAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "iroh:{}", hex::encode(self.endpoint_id))?;
        let parts = self
            .direct
            .iter()
            .map(ToString::to_string)
            .chain(self.relays.iter().cloned());
        for (i, part) in parts.enumerate() {
            f.write_str(if i == 0 { "@" } else { "," })?;
            f.write_str(&part)?;
        }
        Ok(())
    }
}

impl fmt::Display for VeilidAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "veilid:{}", self.0)
    }
}

impl From<IrohAddr> for PeerAddr {
    fn from(a: IrohAddr) -> Self {
        Self::Iroh(a)
    }
}

impl From<VeilidAddr> for PeerAddr {
    fn from(a: VeilidAddr) -> Self {
        Self::Veilid(a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";

    fn round_trip(s: &str) -> PeerAddr {
        let addr: PeerAddr = s.parse().unwrap();
        assert_eq!(addr.to_string(), s, "display of {addr:?}");
        assert_eq!(addr.to_string().parse::<PeerAddr>().unwrap(), addr);
        addr
    }

    #[test]
    fn iroh_addresses_parse_and_display() {
        let PeerAddr::Iroh(a) = round_trip(&format!("iroh:{ID}")) else {
            panic!("not iroh");
        };
        assert_eq!(hex::encode(a.endpoint_id), ID);
        assert!(a.direct.is_empty() && a.relays.is_empty());

        let full = format!("iroh:{ID}@192.168.1.4:4433,[::1]:9,https://relay.example/");
        let PeerAddr::Iroh(a) = round_trip(&full) else {
            panic!("not iroh");
        };
        assert_eq!(a.direct.len(), 2);
        assert_eq!(a.relays, vec!["https://relay.example/".to_owned()]);
        assert_eq!(a.id_only().to_string(), format!("iroh:{ID}"));

        // Whitespace around is ignored; the id must be whole hex.
        assert!(format!("  iroh:{ID} ").parse::<PeerAddr>().is_ok());
        for bad in [
            "iroh:".to_owned(),
            "iroh:abcd".to_owned(),
            format!("iroh:{}", &ID[..63]),
            format!("iroh:{ID}@"),
            format!("iroh:{ID}@not-an-addr"),
            format!("iroh:{ID}@1.2.3.4"),
        ] {
            assert!(bad.parse::<PeerAddr>().is_err(), "{bad}");
        }
    }

    #[test]
    fn veilid_addresses_parse_and_display() {
        let record = "veilid:VLD0:rQ9_aBc-Def:Xy-z_0123";
        let PeerAddr::Veilid(a) = round_trip(record) else {
            panic!("not veilid");
        };
        assert!(a.is_record());
        let PeerAddr::Veilid(blob) = round_trip("veilid:QUJDREVGR0g") else {
            panic!("not veilid");
        };
        assert!(!blob.is_record());
        for bad in [
            "veilid:",
            "veilid:VLD0::x",
            "veilid:has space",
            "veilid:a/b",
        ] {
            assert!(bad.parse::<PeerAddr>().is_err(), "{bad}");
        }
    }

    #[test]
    fn other_schemes_are_kept_for_their_dialers() {
        assert!(matches!(
            round_trip("ssh://me@host:2222/home/me/.taskr"),
            PeerAddr::Ssh(_)
        ));
        assert_eq!(
            round_trip("unix:/run/user/1000/taskr.sock"),
            PeerAddr::Unix("/run/user/1000/taskr.sock".into())
        );
        assert!(matches!(round_trip("ws://localhost:8080"), PeerAddr::Ws(_)));
        assert!(matches!(round_trip("tcp:127.0.0.1:4000"), PeerAddr::Tcp(_)));
        assert!(matches!(round_trip("tcp:[::1]:4000"), PeerAddr::Tcp(_)));
        assert!(matches!(
            round_trip("wss://hub.example/sync"),
            PeerAddr::Ws(_)
        ));
        for bad in [
            "",
            "http://x",
            "ssh://",
            "ssh:///path",
            "unix:",
            "ws://",
            "tcp:1.2.3.4",
            "tcp:localhost:5",
        ] {
            let err = bad.parse::<PeerAddr>().unwrap_err();
            assert!(err.to_string().contains("invalid peer address"), "{err}");
        }
    }
}
