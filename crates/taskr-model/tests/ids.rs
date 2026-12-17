//! `automerge:` URLs and short ids.

use std::collections::BTreeSet;

use taskr_model::short_id::{MIN_LEN, resolve, short_ids};
use taskr_model::{DocUrl, Error, UrlError};

// --- DocUrl ----------------------------------------------------------------------------------

/// Vectors computed with the reference algorithm (base58 of id + first 4 bytes of double
/// SHA-256), independently of this crate. The first is from Patchwork's own tests.
const VECTORS: [(&str, [u8; 16]); 3] = [
    (
        "automerge:2j9knpCseyhnK8izDmLpGP5WMdZQ",
        [
            0x7b, 0xf1, 0x85, 0x80, 0x94, 0x4c, 0x45, 0x0e, 0xa7, 0x40, 0xc1, 0xf2, 0x3b, 0xe0,
            0x47, 0xca,
        ],
    ),
    (
        "automerge:1Bhh3pU9gLXZiNDL6PEa1Gs9fh",
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    ),
    ("automerge:11111111111111114Ki9Gx", [0; 16]),
];

#[test]
fn reads_and_writes_automerge_repo_urls() {
    for (url, bytes) in VECTORS {
        let parsed: DocUrl = url.parse().unwrap();
        assert_eq!(parsed.as_bytes(), bytes);
        assert_eq!(parsed, DocUrl::from_bytes(bytes));
        assert_eq!(parsed.to_string(), url);
        assert_eq!(format!("{parsed:?}"), url);
        assert_eq!(parsed.body(), url.strip_prefix("automerge:").unwrap());
    }
}

#[test]
fn parses_without_scheme_and_ignores_heads() {
    let url: DocUrl = VECTORS[0].0.parse().unwrap();
    assert_eq!("2j9knpCseyhnK8izDmLpGP5WMdZQ".parse::<DocUrl>(), Ok(url));
    assert_eq!(
        "automerge:2j9knpCseyhnK8izDmLpGP5WMdZQ#3ZmCxYK|8aBc".parse::<DocUrl>(),
        Ok(url)
    );
}

#[test]
fn rejects_malformed_urls() {
    let parse = |s: &str| s.parse::<DocUrl>();
    assert_eq!(
        parse("automerge:2j9knpCseyhnK8izDmLpGP5WMdZR"),
        Err(UrlError::Checksum)
    );
    assert_eq!(parse("automerge:0OIl"), Err(UrlError::Base58));
    assert_eq!(parse("automerge:"), Err(UrlError::Checksum));
    assert_eq!(parse("https://example.com"), Err(UrlError::Base58));
    // A valid bs58check string whose payload isn't 16 bytes: an empty payload's checksum.
    assert_eq!(parse("3QJmnh"), Err(UrlError::Length(0)));
}

#[test]
fn random_urls_round_trip_and_differ() {
    let a = DocUrl::random();
    let b = DocUrl::random();
    assert_ne!(a, b);
    assert_eq!(a.to_string().parse::<DocUrl>(), Ok(a));
}

// --- Short ids -------------------------------------------------------------------------------

/// Ids that differ only in their last byte: their bodies share a long prefix.
fn siblings() -> Vec<DocUrl> {
    (0..4)
        .map(|n| {
            let mut bytes = [0x7b; 16];
            bytes[15] = n;
            DocUrl::from_bytes(bytes)
        })
        .collect()
}

fn far_apart() -> Vec<DocUrl> {
    [0x10, 0x80, 0xf0]
        .map(|b| DocUrl::from_bytes([b; 16]))
        .to_vec()
}

fn all() -> Vec<DocUrl> {
    siblings().into_iter().chain(far_apart()).collect()
}

#[test]
fn short_ids_are_shortest_unique_prefixes() {
    let tasks = all();
    let ids = short_ids("TSK", tasks.iter().copied());
    assert_eq!(ids.len(), tasks.len());

    let prefixes: BTreeSet<&str> = ids
        .values()
        .map(|id| id.strip_prefix("TSK-").unwrap())
        .collect();
    assert_eq!(prefixes.len(), tasks.len(), "all distinct");

    for (url, id) in &ids {
        let prefix = id.strip_prefix("TSK-").unwrap();
        assert!(url.body().starts_with(prefix));
        assert!(prefix.len() >= MIN_LEN);
        let others = tasks.iter().filter(|t| *t != url);
        // Unique...
        assert!(others.clone().all(|t| !t.body().starts_with(prefix)));
        // ...and minimal: one character less is shared (or would be below the minimum).
        let shorter = &prefix[..prefix.len() - 1];
        assert!(
            shorter.len() < MIN_LEN || others.clone().any(|t| t.body().starts_with(shorter)),
            "{id} could be shorter"
        );
    }

    // Tasks that differ early get the minimum length; siblings need much more.
    for url in far_apart() {
        assert_eq!(ids[&url].len(), "TSK-".len() + MIN_LEN);
    }
    for url in siblings() {
        assert!(ids[&url].len() > "TSK-".len() + 10, "{}", ids[&url]);
    }
}

#[test]
fn a_lone_task_gets_the_minimum_length() {
    let url = DocUrl::from_bytes([0x42; 16]);
    let ids = short_ids("TSK", [url]);
    assert_eq!(ids[&url], format!("TSK-{}", &url.body()[..MIN_LEN]));
}

#[test]
fn resolves_short_ids_prefixes_and_urls() {
    let tasks = all();
    let ids = short_ids("TSK", tasks.iter().copied());
    for (url, id) in &ids {
        let bare = id.strip_prefix("TSK-").unwrap();
        assert_eq!(resolve("TSK", tasks.iter().copied(), id).unwrap(), *url);
        assert_eq!(resolve("TSK", tasks.iter().copied(), bare).unwrap(), *url);
        let lower_key = format!("tsk-{bare}");
        assert_eq!(
            resolve("TSK", tasks.iter().copied(), &lower_key).unwrap(),
            *url
        );
        assert_eq!(
            resolve("TSK", tasks.iter().copied(), &url.to_string()).unwrap(),
            *url
        );
        assert_eq!(
            resolve("TSK", tasks.iter().copied(), &url.body()).unwrap(),
            *url
        );
    }
}

#[test]
fn resolve_reports_ambiguity_and_misses() {
    let tasks = all();
    let shared = &siblings()[0].body()[..8];
    match resolve("TSK", tasks.iter().copied(), shared) {
        Err(Error::Ambiguous { input, candidates }) => {
            assert_eq!(input, shared);
            assert_eq!(candidates, siblings());
        }
        other => panic!("{other:?}"),
    }

    let missing = DocUrl::from_bytes([0x55; 16]);
    assert!(matches!(
        resolve("TSK", tasks.iter().copied(), &missing.to_string()),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        resolve("TSK", tasks.iter().copied(), "zzzzzzzz"),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        resolve("TSK", tasks.iter().copied(), "automerge:nope"),
        Err(Error::Url(_))
    ));
    for invalid in ["", "abc", "TSK-abc", "OTHER-abcd", "0Oil"] {
        assert!(
            matches!(
                resolve("TSK", tasks.iter().copied(), invalid),
                Err(Error::InvalidShortId(_))
            ),
            "{invalid:?}"
        );
    }
}

#[test]
fn short_ids_are_case_sensitive() {
    let url = DocUrl::from_bytes([0x80; 16]);
    assert!(url.body().starts_with("2nqP"));
    assert_eq!(resolve("TSK", [url], "2nqP").unwrap(), url);
    assert!(matches!(
        resolve("TSK", [url], "2NQp"),
        Err(Error::NotFound(_))
    ));
}
