//! Parsing in two steps: a chumsky grammar reads the structure (terms, keys, value lists,
//! quotes) and keeps every span, then a typing pass checks keys and values and builds the
//! [`Filter`]. Both steps report all the errors they find, not just the first.

use chumsky::error::{Rich, RichPattern, RichReason};
use chumsky::prelude::*;

use crate::time::parse_time;
use crate::{
    Category, Compare, Filter, Key, Op, ParseError, Predicate, Span, Spanned, Term, Time, Who,
};

/// A value as written: unquoted text or the contents of a quoted string.
#[derive(Debug, Clone)]
struct RawValue {
    text: String,
    span: Span,
}

/// A term before typing.
#[derive(Debug, Clone)]
struct RawTerm {
    negated: bool,
    body: RawBody,
    span: Span,
}

#[derive(Debug, Clone)]
enum RawBody {
    /// `key:values`. An empty slot in the list (`tag:a,,b`, `tag:`) is `Err(position)`.
    Keyed {
        key: String,
        key_span: Span,
        values: Vec<Result<RawValue, Span>>,
    },
    Text(RawValue),
}

type Extra<'a> = extra::Err<Rich<'a, char>>;

fn range(span: SimpleSpan) -> Span {
    span.into_range()
}

const SPACE: &str = " \t\r\n";

fn grammar<'a>() -> impl Parser<'a, &'a str, Vec<RawTerm>, Extra<'a>> {
    let escape = just('\\').ignore_then(choice((
        just('"'),
        just('\\'),
        just('n').to('\n'),
        just('t').to('\t'),
    )));
    let quoted = just('"')
        .ignore_then(none_of("\"\\").or(escape).repeated().collect::<String>())
        .then_ignore(just('"').labelled("a closing `\"`"))
        .map_with(|text: String, e| RawValue {
            text,
            span: range(e.span()),
        });

    let bare_value = none_of(" \t\r\n,\"")
        .repeated()
        .at_least(1)
        .to_slice()
        .map_with(|s: &str, e| RawValue {
            text: s.to_owned(),
            span: range(e.span()),
        });
    // An empty slot is recorded (with its position) so typing can say what's missing.
    let slot = quoted
        .or(bare_value)
        .map(Ok)
        .or(empty().map_with(|(), e| Err(range(e.span()))));
    let values = slot.separated_by(just(',')).collect::<Vec<_>>();

    let key = any()
        .filter(|c: &char| c.is_ascii_alphabetic() || *c == '_')
        .then(
            any()
                .filter(|c: &char| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .repeated(),
        )
        .to_slice()
        .map_with(|s: &str, e| (s.to_owned(), range(e.span())));
    let keyed = key
        .then_ignore(just(':'))
        .then(values)
        .map(|((key, key_span), values)| RawBody::Keyed {
            key,
            key_span,
            values,
        });

    let word = none_of(" \t\r\n\"")
        .repeated()
        .at_least(1)
        .to_slice()
        .map_with(|s: &str, e| RawValue {
            text: s.to_owned(),
            span: range(e.span()),
        });
    let text = quoted.or(word).map(RawBody::Text);

    let term = just('-')
        .or_not()
        .then(keyed.or(text).labelled("a term"))
        .map_with(|(minus, body), e| RawTerm {
            negated: minus.is_some(),
            body,
            span: range(e.span()),
        });

    let space = one_of(SPACE).repeated();
    term.separated_by(one_of(SPACE).repeated().at_least(1))
        .collect::<Vec<_>>()
        .padded_by(space)
        .then_ignore(end())
}

/// Parse a filter. On failure, every error found, in source order.
pub fn parse(src: &str) -> Result<Filter, Vec<ParseError>> {
    let (raw, errors) = grammar().parse(src).into_output_errors();
    if !errors.is_empty() {
        return Err(errors.iter().map(|e| syntax_error(src, e)).collect());
    }
    let mut errors = Vec::new();
    let terms = raw
        .unwrap_or_default()
        .into_iter()
        .filter_map(|t| type_term(t, &mut errors))
        .collect();
    if errors.is_empty() {
        Ok(Filter { terms })
    } else {
        errors.sort_by_key(|e| e.span.start);
        Err(errors)
    }
}

/// Turn a chumsky error into a plain-language one.
fn syntax_error(src: &str, e: &Rich<'_, char>) -> ParseError {
    let span = range(*e.span());
    let expects = |label: &str| {
        e.expected()
            .any(|p| matches!(p, RichPattern::Label(l) if l.as_ref() == label))
    };
    match e.reason() {
        RichReason::Custom(msg) => ParseError::new(span, msg.clone(), "here"),
        RichReason::ExpectedFound { .. } => {
            let found = e.found();
            let found_text = match found {
                Some(c) => format!("`{c}`"),
                None => "the end of the filter".to_owned(),
            };
            if expects("a closing `\"`") && found.is_none() {
                // Point at the opening quote, which is the thing to fix.
                let open = src[..span.start].rfind('"').unwrap_or(span.start);
                return ParseError::new(
                    open..open + 1,
                    "unterminated quote",
                    "this quote is never closed",
                )
                .with_help("close it with `\"`, or write `\\\"` for a quote inside the text");
            }
            if expects("a term") {
                let message = if found.is_none() {
                    "expected a term after `-`".to_owned()
                } else {
                    format!("expected a term, found {found_text}")
                };
                return ParseError::new(span, message, "a term goes here")
                    .with_help("write `-key:value` or `-word` to exclude matches");
            }
            if found == Some(&'"') {
                return ParseError::new(span, "unexpected `\"` inside a word", "here")
                    .with_help("put a space before the quote, or quote the whole value");
            }
            ParseError::new(span, format!("unexpected {found_text}"), "here")
        }
    }
}

fn type_term(raw: RawTerm, errors: &mut Vec<ParseError>) -> Option<Term> {
    let predicate = match raw.body {
        RawBody::Text(value) => {
            if value.text.trim().is_empty() {
                errors.push(ParseError::new(
                    value.span,
                    "empty text search",
                    "matches everything",
                ));
                return None;
            }
            Predicate::Text(Spanned {
                value: value.text,
                span: value.span,
            })
        }
        RawBody::Keyed {
            key,
            key_span,
            values,
        } => {
            let Some(k) = Key::from_name(&key.to_ascii_lowercase()) else {
                errors.push(unknown_key(&key, key_span));
                return None;
            };
            let before = errors.len();
            let mut present = Vec::new();
            for slot in values {
                match slot {
                    Ok(v) => present.push(v),
                    Err(at) => errors.push(
                        ParseError::new(
                            at.clone(),
                            format!("missing value for `{}`", k.as_str()),
                            "a value goes here",
                        )
                        .with_help(value_help(k)),
                    ),
                }
            }
            let predicate = type_values(k, present, errors);
            if errors.len() > before {
                return None;
            }
            predicate
        }
    };
    Some(Term {
        negated: raw.negated,
        predicate,
        span: raw.span,
    })
}

fn type_values(key: Key, values: Vec<RawValue>, errors: &mut Vec<ParseError>) -> Predicate {
    fn each<T>(
        values: Vec<RawValue>,
        errors: &mut Vec<ParseError>,
        key: Key,
        f: impl Fn(&str) -> Result<T, String>,
    ) -> Vec<Spanned<T>> {
        values
            .into_iter()
            .filter_map(|v| match f(&v.text) {
                Ok(value) => Some(Spanned {
                    value,
                    span: v.span,
                }),
                Err(message) => {
                    errors.push(
                        ParseError::new(v.span, message, format!("not a valid `{}`", key.as_str()))
                            .with_help(value_help(key)),
                    );
                    None
                }
            })
            .collect()
    }
    let lower = |s: &str| -> Result<String, String> {
        let s = s.trim();
        if s.is_empty() {
            Err("empty value".to_owned())
        } else {
            Ok(s.to_lowercase())
        }
    };
    match key {
        Key::Status => Predicate::Status(each(values, errors, key, lower)),
        Key::Tag => Predicate::Tag(each(values, errors, key, lower)),
        Key::Project => Predicate::Project(each(values, errors, key, |s| {
            if s.trim().is_empty() {
                Err("empty value".to_owned())
            } else {
                Ok(s.trim().to_owned())
            }
        })),
        Key::Category => Predicate::Category(each(values, errors, key, |s| {
            let s = s.to_lowercase();
            Category::ALL
                .into_iter()
                .find(|c| c.as_str() == s)
                .ok_or_else(|| format!("`{s}` is not a status category"))
        })),
        Key::Assignee => Predicate::Assignee(each(values, errors, key, |s| Ok(who(s)))),
        Key::ClaimedBy => Predicate::ClaimedBy(each(values, errors, key, |s| match who(s) {
            Who::Nobody => Err("`claimed_by:none` can't match; use `claimed:false`".to_owned()),
            w => Ok(w),
        })),
        Key::Priority => Predicate::Priority(each(values, errors, key, |s| {
            compare(s, true, |n| {
                n.parse::<i64>()
                    .map_err(|_| format!("`{n}` is not a whole number"))
            })
        })),
        Key::Due => Predicate::Due(each(values, errors, key, |s| compare(s, true, parse_time))),
        Key::Created => Predicate::Created(each(values, errors, key, |s| {
            compare::<Time>(s, false, parse_time)
        })),
        Key::Flag(flag) => Predicate::Flag(
            flag,
            each(values, errors, key, |s| match s.to_lowercase().as_str() {
                "true" | "yes" => Ok(true),
                "false" | "no" => Ok(false),
                other => Err(format!("`{other}` is not true or false")),
            }),
        ),
    }
}

fn who(s: &str) -> Who {
    match s.trim() {
        "me" => Who::Me,
        "none" => Who::Nobody,
        name => Who::Name(name.to_owned()),
    }
}

/// `[op]value`, or `none` when `unset_ok`.
fn compare<T>(
    s: &str,
    unset_ok: bool,
    value: impl Fn(&str) -> Result<T, String>,
) -> Result<Compare<T>, String> {
    let s = s.trim();
    if s == "none" {
        return if unset_ok {
            Ok(Compare::Unset)
        } else {
            Err("this field is always set, so `none` can't match".to_owned())
        };
    }
    let (op, rest) = [
        (">=", Op::Ge),
        ("<=", Op::Le),
        (">", Op::Gt),
        ("<", Op::Lt),
        ("=", Op::Eq),
    ]
    .into_iter()
    .find_map(|(text, op)| s.strip_prefix(text).map(|rest| (op, rest)))
    .unwrap_or((Op::Eq, s));
    Ok(Compare::Op(op, value(rest)?))
}

fn value_help(key: Key) -> String {
    match key {
        Key::Status => "statuses are workflow ids, like `status:todo,doing`".to_owned(),
        Key::Category => "categories are todo, active, done and cancelled".to_owned(),
        Key::Tag => "like `tag:backend` or `tag:a,b` (either)".to_owned(),
        Key::Assignee => "`assignee:me`, `assignee:none` or `assignee:<name>`".to_owned(),
        Key::ClaimedBy => "`claimed_by:me` or `claimed_by:<name>`".to_owned(),
        Key::Project => "a project key, like `project:TSK`".to_owned(),
        Key::Priority => "like `priority:5`, `priority:>=10` or `priority:none`".to_owned(),
        Key::Due => "like `due:2027-01-15`, `due:<now+7d`, `due:<=today` or `due:none`".to_owned(),
        Key::Created => "like `created:>=2027-01-01` or `created:>now-7d`".to_owned(),
        Key::Flag(flag) => format!("`{}:true` or `{}:false`", flag.as_str(), flag.as_str()),
    }
}

fn unknown_key(key: &str, span: Span) -> ParseError {
    let names: Vec<&str> = Key::ALL.iter().map(|k| k.as_str()).collect();
    let error = ParseError::new(span, format!("unknown filter key `{key}`"), "unknown key");
    let close = names
        .iter()
        .map(|n| (edit_distance(&key.to_ascii_lowercase(), n), *n))
        .filter(|(d, n)| *d <= 2.max(n.len() / 3))
        .min();
    let known = format!("the keys are {}", names.join(", "));
    match close {
        Some((_, name)) => error.with_help(format!(
            "did you mean `{name}`? ({known}; quote the term to search for it as text)"
        )),
        None => error.with_help(format!(
            "{known}; to search for text containing `:`, quote it"
        )),
    }
}

/// Levenshtein distance.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}
