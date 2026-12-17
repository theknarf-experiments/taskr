//! Small text-level helpers for Datalog programs written against taskr's relations.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use taskr_filter_datalog::schema;

/// The prelude: base relations, standard rules and the sync barrier.
pub const PRELUDE: &str = include_str!("prelude.dl");

/// Identifiers in `src` outside comments and string literals, each with whether a `(`
/// follows it.
fn identifiers(src: &str) -> Vec<(&str, bool)> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
        } else if c == b'#' || (c == b'/' && bytes.get(i + 1) == Some(&b'/')) {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let rest = src[i..].trim_start();
            out.push((&src[start..i], rest.starts_with('(')));
        } else {
            i += 1;
        }
    }
    out
}

/// The relations `src` declares (`.decl NAME(`).
fn declared(src: &str) -> BTreeSet<&str> {
    let mut out = BTreeSet::new();
    let mut rest = src;
    while let Some(at) = rest.find(".decl") {
        rest = &rest[at + ".decl".len()..];
        let name: &str = rest.trim_start();
        let end = name
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(name.len());
        if end > 0 {
            out.insert(&name[..end]);
        }
    }
    out
}

/// `src` with `.in` declarations added for the taskr relations ([`schema`]) it uses but
/// doesn't declare, so queries and board rules can use `task(…)`, `ready(…)` etc. directly.
pub fn with_inputs(src: &str) -> String {
    let declared = declared(src);
    let used: BTreeSet<&str> = identifiers(src)
        .into_iter()
        .filter(|(_, call)| *call)
        .map(|(name, _)| name)
        .filter(|name| !declared.contains(name))
        .collect();
    let decls: Vec<String> = used
        .into_iter()
        .filter_map(schema::find)
        .map(|r| r.decl())
        .collect();
    if decls.is_empty() {
        return src.to_owned();
    }
    let mut out = String::from(".in\n");
    for decl in decls {
        let _ = writeln!(out, "{decl}");
    }
    out.push_str(src);
    out
}

/// The column names `src` declares for `relation`.
pub fn columns(src: &str, relation: &str) -> Option<Vec<String>> {
    let mut rest = src;
    while let Some(at) = rest.find(".decl") {
        rest = &rest[at + ".decl".len()..];
        let after = rest.trim_start();
        let Some(args) = after.strip_prefix(relation) else {
            continue;
        };
        let Some(args) = args.trim_start().strip_prefix('(') else {
            continue;
        };
        let close = args.find(')')?;
        return Some(
            args[..close]
                .split(',')
                .filter_map(|col| col.split(':').next())
                .map(|c| c.trim().to_owned())
                .filter(|c| !c.is_empty())
                .collect(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_missing_inputs_only() {
        let src = "// ready( in a comment\n.out\n.decl mine(t: string)\n.decl tag(t: string, x: string)\n.rule\nmine(T) :- ready(T), assignee(T, \"open(\").\n";
        let out = with_inputs(src);
        assert!(
            out.starts_with(
                ".in\n.decl assignee(t: string, who: string)\n.decl ready(t: string)\n// ready("
            ),
            "{out}"
        );
    }

    #[test]
    fn reads_columns() {
        let src = ".out\n.decl mine(t: string, n: number) order_by(n desc)\n";
        assert_eq!(columns(src, "mine"), Some(vec!["t".into(), "n".into()]));
        assert_eq!(columns(src, "min"), None);
    }

    #[test]
    fn prelude_declares_the_schema() {
        for relation in schema::all() {
            assert!(
                PRELUDE.contains(&relation.decl()),
                "the prelude lacks `{}`",
                relation.decl()
            );
        }
    }
}
