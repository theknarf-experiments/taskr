//! The filter parser: what good filters parse to, and where and how bad ones are reported.

use taskr_filter::{
    Category, Compare, DAY_MS, Filter, Flag, Op, ParseError, Predicate, Spanned, Term, Time,
    TimeBase, Who, parse, render,
};

fn ok(src: &str) -> Filter {
    parse(src).unwrap_or_else(|e| panic!("{src:?} failed:\n{}", render(src, &e)))
}

fn err(src: &str) -> Vec<ParseError> {
    match parse(src) {
        Ok(f) => panic!("{src:?} parsed: {f:?}"),
        Err(e) => e,
    }
}

/// The single error for `src`, with the text its span covers.
fn one_err(src: &str) -> (ParseError, &str) {
    let errors = err(src);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    let e = errors.into_iter().next().unwrap();
    let covered = &src[e.span.clone()];
    (e, covered)
}

fn sp<T>(value: T, span: std::ops::Range<usize>) -> Spanned<T> {
    Spanned { value, span }
}

#[test]
fn empty_filter_has_no_terms() {
    assert_eq!(ok(""), Filter::default());
    assert_eq!(ok("   \t "), Filter::default());
}

#[test]
fn the_design_example() {
    let src = r#"status:todo,doing tag:backend assignee:me -tag:blocked ready:true "free text""#;
    let f = ok(src);
    assert_eq!(
        f.terms,
        vec![
            Term {
                negated: false,
                predicate: Predicate::Status(vec![
                    sp("todo".to_owned(), 7..11),
                    sp("doing".to_owned(), 12..17)
                ]),
                span: 0..17,
            },
            Term {
                negated: false,
                predicate: Predicate::Tag(vec![sp("backend".to_owned(), 22..29)]),
                span: 18..29,
            },
            Term {
                negated: false,
                predicate: Predicate::Assignee(vec![sp(Who::Me, 39..41)]),
                span: 30..41,
            },
            Term {
                negated: true,
                predicate: Predicate::Tag(vec![sp("blocked".to_owned(), 47..54)]),
                span: 42..54,
            },
            Term {
                negated: false,
                predicate: Predicate::Flag(Flag::Ready, vec![sp(true, 61..65)]),
                span: 55..65,
            },
            Term {
                negated: false,
                predicate: Predicate::Text(sp("free text".to_owned(), 66..77)),
                span: 66..77,
            },
        ]
    );
}

fn only(src: &str) -> Predicate {
    let mut f = ok(src);
    assert_eq!(f.terms.len(), 1, "{f:?}");
    f.terms.remove(0).predicate
}

fn values<T: Clone>(v: &[Spanned<T>]) -> Vec<T> {
    v.iter().map(|s| s.value.clone()).collect()
}

#[test]
fn values_are_normalized() {
    let Predicate::Tag(tags) = only("tag:Backend,UI") else {
        panic!()
    };
    assert_eq!(values(&tags), ["backend", "ui"]);
    let Predicate::Status(s) = only("status:In-Review") else {
        panic!()
    };
    assert_eq!(values(&s), ["in-review"]);
    let Predicate::Category(c) = only("category:active,Done") else {
        panic!()
    };
    assert_eq!(values(&c), [Category::Active, Category::Done]);
    let Predicate::Project(p) = only("project:TSK") else {
        panic!()
    };
    assert_eq!(values(&p), ["TSK"]);
    let Predicate::Assignee(a) = only("assignee:me,none,Ada") else {
        panic!()
    };
    assert_eq!(values(&a), [Who::Me, Who::Nobody, Who::Name("Ada".into())]);
    let Predicate::Flag(Flag::Blocked, b) = only("blocked:no") else {
        panic!()
    };
    assert_eq!(values(&b), [false]);
}

#[test]
fn keys_are_case_insensitive() {
    assert!(matches!(only("TAG:x"), Predicate::Tag(_)));
}

#[test]
fn comparisons() {
    let Predicate::Priority(p) = only("priority:>5,<=-2,7,none") else {
        panic!()
    };
    assert_eq!(
        values(&p),
        [
            Compare::Op(Op::Gt, 5),
            Compare::Op(Op::Le, -2),
            Compare::Op(Op::Eq, 7),
            Compare::Unset
        ]
    );
    let Predicate::Due(d) = only("due:<2027-01-01") else {
        panic!()
    };
    assert_eq!(
        values(&d),
        [Compare::Op(
            Op::Lt,
            Time {
                base: TimeBase::Epoch,
                offset: 1_798_761_600_000,
                width: DAY_MS
            }
        )]
    );
    let Predicate::Due(d) = only("due:<=now+7d") else {
        panic!()
    };
    assert_eq!(
        values(&d),
        [Compare::Op(
            Op::Le,
            Time {
                base: TimeBase::Now,
                offset: 7 * DAY_MS,
                width: 1
            }
        )]
    );
    let Predicate::Created(c) = only("created:>=today-1d") else {
        panic!()
    };
    assert!(matches!(&c[0].value, Compare::Op(Op::Ge, t) if t.base == TimeBase::Today));
}

#[test]
fn time_bounds() {
    let day = Time {
        base: TimeBase::Epoch,
        offset: 10 * DAY_MS,
        width: DAY_MS,
    };
    assert_eq!(
        day.bounds(Op::Eq, 0),
        (Some(10 * DAY_MS), Some(11 * DAY_MS))
    );
    assert_eq!(day.bounds(Op::Lt, 0), (None, Some(10 * DAY_MS)));
    assert_eq!(day.bounds(Op::Le, 0), (None, Some(11 * DAY_MS)));
    assert_eq!(day.bounds(Op::Gt, 0), (Some(11 * DAY_MS), None));
    assert_eq!(day.bounds(Op::Ge, 0), (Some(10 * DAY_MS), None));
    let today = Time {
        base: TimeBase::Today,
        offset: 0,
        width: DAY_MS,
    };
    assert_eq!(today.start(3 * DAY_MS + 5), 3 * DAY_MS);
}

#[test]
fn words_and_quotes() {
    let f = ok(r#"login -"wip" 12:30 "say \"hi\"" a,b"#);
    let texts: Vec<(bool, String)> = f
        .terms
        .iter()
        .map(|t| match &t.predicate {
            Predicate::Text(s) => (t.negated, s.value.clone()),
            p => panic!("{p:?}"),
        })
        .collect();
    assert_eq!(
        texts,
        [
            (false, "login".to_owned()),
            (true, "wip".to_owned()),
            (false, "12:30".to_owned()),
            (false, "say \"hi\"".to_owned()),
            (false, "a,b".to_owned()),
        ]
    );
}

#[test]
fn quoted_values() {
    let Predicate::Assignee(a) = only(r#"assignee:"Ada Lovelace",bob"#) else {
        panic!()
    };
    assert_eq!(
        values(&a),
        [Who::Name("Ada Lovelace".into()), Who::Name("bob".into())]
    );
    assert_eq!(a[0].span, 9..23);
}

#[test]
fn unknown_key_suggests_the_closest() {
    let (e, at) = one_err("status:todo stauts:doing");
    assert_eq!(at, "stauts");
    assert_eq!(e.message, "unknown filter key `stauts`");
    assert!(
        e.help
            .as_deref()
            .unwrap()
            .starts_with("did you mean `status`?")
    );

    let (e, at) = one_err("http://example.com");
    assert_eq!(at, "http");
    assert!(e.help.unwrap().contains("quote it"));
}

#[test]
fn missing_values_point_at_the_gap() {
    let (e, _) = one_err("tag:");
    assert_eq!(e.span, 4..4);
    assert_eq!(e.message, "missing value for `tag`");
    let (e, _) = one_err("tag:a,,b");
    assert_eq!(e.span, 6..6);
    let (e, _) = one_err("tag:a, b");
    assert_eq!(e.span, 6..6);
}

#[test]
fn bad_values_point_at_the_value() {
    let (e, at) = one_err("category:todo,doing");
    assert_eq!(at, "doing");
    assert_eq!(e.message, "`doing` is not a status category");

    let (e, at) = one_err("priority:>high");
    assert_eq!(at, ">high");
    assert_eq!(e.message, "`high` is not a whole number");

    let (e, at) = one_err("due:<2027-02-30");
    assert_eq!(at, "<2027-02-30");
    assert!(e.message.contains("not a calendar date"));

    let (e, at) = one_err("ready:maybe");
    assert_eq!(at, "maybe");
    assert_eq!(e.help.as_deref(), Some("`ready:true` or `ready:false`"));

    let (e, _) = one_err("created:none");
    assert!(e.message.contains("always set"));
    let (e, _) = one_err("claimed_by:none");
    assert!(e.message.contains("claimed:false"));
}

#[test]
fn every_error_is_reported() {
    let errors = err("stauts:x category:nope priority:x");
    let spans: Vec<_> = errors.iter().map(|e| e.span.clone()).collect();
    assert_eq!(spans, [0..6, 18..22, 32..33]);
}

#[test]
fn syntax_errors() {
    let (e, _) = one_err(r#"tag:a "unterminated"#);
    assert_eq!(e.message, "unterminated quote");
    assert_eq!(e.span, 6..7);

    let (e, _) = one_err("tag:a -");
    assert_eq!(e.message, "expected a term after `-`");
    assert_eq!(e.span, 7..7);

    let (e, _) = one_err(r#"tag:a"b""#);
    assert_eq!(e.message, "unexpected `\"` inside a word");
    assert_eq!(e.span, 5..6);

    let (e, _) = one_err(r#""""#);
    assert_eq!(e.message, "empty text search");
}

#[test]
fn reports_render_with_position_and_help() {
    let src = "status:todo stauts:doing";
    let report = render(src, &err(src));
    assert!(report.contains("unknown filter key `stauts`"), "{report}");
    assert!(report.contains("filter:1:13"), "{report}");
    assert!(report.contains("did you mean `status`?"), "{report}");
    assert!(report.contains("^^^|^^"), "{report}");
}
