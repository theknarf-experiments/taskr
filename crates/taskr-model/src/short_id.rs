//! Short, human-friendly task ids: `TSK-4fq2`.
//!
//! Sequence numbers can't work offline (two machines would both hand out `#13`), so a short id
//! is a git-style prefix of the task's URL body ([`DocUrl::body`]): the shortest prefix, at
//! least [`MIN_LEN`] characters, that no other task in the project shares. Adding tasks can make
//! a displayed short id longer later; old, shorter references then become ambiguous rather than
//! wrong.
//!
//! Matching is case-sensitive, because base58 is: `4fq2` and `4FQ2` are different ids. Only the
//! project key in front (`TSK-`) is matched case-insensitively.

use std::collections::BTreeMap;

use crate::url::is_base58;
use crate::{DocUrl, Error, SCHEME};

/// The shortest prefix shown or accepted.
pub const MIN_LEN: usize = 4;

/// Each task's short id, `KEY-<prefix>`, for the tasks of a project with key `key`.
pub fn short_ids(key: &str, tasks: impl IntoIterator<Item = DocUrl>) -> BTreeMap<DocUrl, String> {
    let mut bodies: Vec<(String, DocUrl)> = tasks.into_iter().map(|u| (u.body(), u)).collect();
    bodies.sort();
    bodies.dedup();
    // In sorted order, the prefix that a body shares with any other is longest with a neighbour.
    let shared = |i: usize, j: Option<usize>| {
        j.and_then(|j| bodies.get(j))
            .map_or(0, |(other, _)| common_prefix(&bodies[i].0, other))
    };
    (0..bodies.len())
        .map(|i| {
            let (body, url) = &bodies[i];
            let len = (shared(i, i.checked_sub(1)).max(shared(i, Some(i + 1))) + 1)
                .max(MIN_LEN)
                .min(body.len());
            (*url, format!("{key}-{}", &body[..len]))
        })
        .collect()
}

/// The task `input` names among `tasks`: a short id with or without the key (`TSK-4fq2`,
/// `4fq2`), any longer prefix, or a full `automerge:` URL.
pub fn resolve(
    key: &str,
    tasks: impl IntoIterator<Item = DocUrl>,
    input: &str,
) -> Result<DocUrl, Error> {
    let input = input.trim();
    let mut tasks = tasks.into_iter();
    if input.starts_with(SCHEME) {
        let url: DocUrl = input.parse()?;
        return tasks
            .find(|t| *t == url)
            .ok_or_else(|| Error::NotFound(input.to_owned()));
    }
    let prefix = strip_key(key, input);
    if prefix.len() < MIN_LEN || !prefix.chars().all(is_base58) {
        return Err(Error::InvalidShortId(input.to_owned()));
    }
    let mut candidates: Vec<DocUrl> = tasks.filter(|t| t.body().starts_with(prefix)).collect();
    candidates.sort();
    candidates.dedup();
    match candidates.len() {
        0 => Err(Error::NotFound(input.to_owned())),
        1 => Ok(candidates[0]),
        _ => Err(Error::Ambiguous {
            input: input.to_owned(),
            candidates,
        }),
    }
}

/// `input` without a leading `KEY-`. `-` is not a base58 character, so this can't eat into a
/// prefix.
fn strip_key<'a>(key: &str, input: &'a str) -> &'a str {
    input
        .split_once('-')
        .filter(|(k, _)| k.eq_ignore_ascii_case(key))
        .map_or(input, |(_, rest)| rest)
}

fn common_prefix(a: &str, b: &str) -> usize {
    // Base58 is ASCII, so bytes are characters.
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}
