//! Document ids and their `automerge:` URLs.
//!
//! A document's identity is the 16-byte id automerge-repo gives it (random bytes laid out as a
//! UUID v4), written as `automerge:` followed by the id in *bs58check*: base58 (bitcoin alphabet)
//! of the id with a 4-byte checksum appended, the first bytes of the double SHA-256 of the id.
//! Writing URLs exactly as automerge-repo does means a JavaScript automerge-repo client can open
//! taskr's documents. The encoding is ported from speedrun's `doc-url` crate.
//!
//! In documents a URL is stored as its plain string (`automerge:2j9k…`), both as a value and as
//! a map key, so other clients see ordinary automerge-repo URLs.

use std::fmt;
use std::str::FromStr;

use autosurgeon::reconcile::NoKey;
use autosurgeon::{Hydrate, HydrateError, Reconcile, Reconciler};
use sha2::{Digest, Sha256};

/// The scheme every document URL starts with.
pub const SCHEME: &str = "automerge:";

const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// A document's id, shown and parsed as its `automerge:` URL.
///
/// Ordered by its bytes, so maps keyed by `DocUrl` iterate in a stable order on every peer.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DocUrl([u8; 16]);

/// Why a string is not a document URL.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UrlError {
    /// A character outside the base58 alphabet.
    #[error("not base58")]
    Base58,
    /// The checksum does not match the id.
    #[error("wrong checksum")]
    Checksum,
    /// The id is not 16 bytes long.
    #[error("the id is {0} bytes, not 16")]
    Length(usize),
}

impl DocUrl {
    /// A new, random document id, as automerge-repo mints one: a UUID v4 (random bytes with the
    /// version and variant bits set).
    ///
    /// # Panics
    ///
    /// If the operating system's random number generator fails, which `AutoCommit::new` (for
    /// its actor id) treats as fatal too.
    pub fn random() -> Self {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).expect("the OS random number generator failed");
        bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
        bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
        Self(bytes)
    }

    /// The document with id `bytes`.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The 16-byte id.
    pub const fn as_bytes(&self) -> [u8; 16] {
        self.0
    }

    /// The URL without its scheme: the bs58check-encoded id (`2j9knpCseyhnK8izDmLpGP5WMdZQ`).
    /// Short ids are prefixes of this.
    pub fn body(&self) -> String {
        let mut with_sum = self.0.to_vec();
        with_sum.extend(checksum(&self.0));
        base58_encode(&with_sum)
    }
}

impl FromStr for DocUrl {
    type Err = UrlError;

    /// Parses `automerge:<id>` or a bare `<id>`. Heads after a `#` (`automerge:<id>#<heads>`)
    /// pick a version of the document, not a different document, so they are ignored.
    fn from_str(s: &str) -> Result<Self, UrlError> {
        let rest = s.strip_prefix(SCHEME).unwrap_or(s);
        let rest = rest.split_once('#').map_or(rest, |(id, _heads)| id);
        let bytes = base58_decode(rest).ok_or(UrlError::Base58)?;
        if bytes.len() < 4 {
            return Err(UrlError::Checksum);
        }
        let (id, sum) = bytes.split_at(bytes.len() - 4);
        if checksum(id) != sum {
            return Err(UrlError::Checksum);
        }
        let id: [u8; 16] = id.try_into().map_err(|_| UrlError::Length(id.len()))?;
        Ok(Self(id))
    }
}

impl fmt::Display for DocUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{SCHEME}{}", self.body())
    }
}

impl fmt::Debug for DocUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Reconcile for DocUrl {
    type Key<'a> = NoKey;

    fn reconcile<R: Reconciler>(&self, mut reconciler: R) -> Result<(), R::Error> {
        reconciler.str(self.to_string())
    }
}

impl Hydrate for DocUrl {
    fn hydrate_string(s: &'_ str) -> Result<Self, HydrateError> {
        s.parse()
            .map_err(|e| HydrateError::unexpected("an automerge: URL", format!("{s:?} ({e})")))
    }
}

fn checksum(id: &[u8]) -> [u8; 4] {
    let twice = Sha256::digest(Sha256::digest(id));
    [twice[0], twice[1], twice[2], twice[3]]
}

pub(crate) fn is_base58(c: char) -> bool {
    c.is_ascii() && ALPHABET.contains(&(c as u8))
}

fn base58_encode(bytes: &[u8]) -> String {
    let zeros = bytes.iter().take_while(|b| **b == 0).count();
    // Base-58 digits, least significant first.
    let mut digits: Vec<u8> = Vec::with_capacity(bytes.len() * 138 / 100 + 1);
    for &b in &bytes[zeros..] {
        let mut carry = u32::from(b);
        for d in &mut digits {
            carry += u32::from(*d) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    std::iter::repeat_n('1', zeros)
        .chain(
            digits
                .iter()
                .rev()
                .map(|d| char::from(ALPHABET[usize::from(*d)])),
        )
        .collect()
}

fn base58_decode(s: &str) -> Option<Vec<u8>> {
    let zeros = s.bytes().take_while(|c| *c == b'1').count();
    // Bytes, least significant first.
    let mut bytes: Vec<u8> = Vec::with_capacity(s.len());
    for c in s.bytes().skip(zeros) {
        let mut carry = ALPHABET.iter().position(|a| *a == c)? as u32;
        for b in &mut bytes {
            carry += u32::from(*b) * 58;
            *b = carry as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push(carry as u8);
            carry >>= 8;
        }
    }
    Some(
        std::iter::repeat_n(0, zeros)
            .chain(bytes.into_iter().rev())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base58_round_trips_leading_zeros() {
        for bytes in [&[][..], &[0], &[0, 0, 1], &[255; 20], &[0, 255, 0]] {
            assert_eq!(base58_decode(&base58_encode(bytes)).as_deref(), Some(bytes));
        }
    }

    #[test]
    fn random_ids_are_uuid_v4() {
        let id = DocUrl::random().as_bytes();
        assert_eq!(id[6] >> 4, 4);
        assert_eq!(id[8] >> 6, 0b10);
    }
}
