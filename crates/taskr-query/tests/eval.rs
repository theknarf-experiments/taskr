//! Filters on the fixture backlog, through the direct evaluator. (The engine gives the same
//! results: see `engine.rs`.)

mod common;

use std::collections::BTreeSet;

use common::*;
use taskr_query::eval::{Evaluator, query};
use taskr_query::{Error, Value, parse_filter};

#[test]
fn fixture_filters() {
    let docs = backlog();
    let eval = Evaluator::new(&docs, now(), Some(ME));
    for (filter, want) in cases() {
        let parsed = parse_filter(filter).unwrap();
        let got: BTreeSet<String> = eval
            .matches(&parsed)
            .iter()
            .map(|u| u.to_string())
            .collect();
        assert_eq!(got, set(&want), "filter {filter:?}");
    }
}

#[test]
fn rows_carry_the_task_columns() {
    let docs = backlog();
    let rows = query(&docs, now(), Some(ME), "assignee:me").unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows.rows[0];
    let col = |name: &str| row[rows.column(name).unwrap()].clone();
    assert_eq!(col("t"), Value::Str(url(B).to_string()));
    assert_eq!(col("title"), Value::from("Fix login bug"));
    assert_eq!(col("status"), Value::from("doing"));
    assert_eq!(col("category"), Value::from("active"));
    assert_eq!(col("priority"), Value::Int(10));
    assert_eq!(col("assignee"), Value::from("bob"));
    assert_eq!(col("deadline"), Value::Int(NOW + 9 * DAY));
    assert_eq!(col("tags"), Value::from("backend,bug"));
}

#[test]
fn bad_filters_are_reported() {
    let docs = backlog();
    let Err(Error::Filter { errors, report }) = query(&docs, now(), None, "stauts:todo") else {
        panic!("expected a filter error");
    };
    assert_eq!(errors[0].span, 0..6);
    assert!(report.contains("did you mean `status`?"), "{report}");
}

#[test]
fn without_me_assignee_me_matches_nothing() {
    let docs = backlog();
    let rows = query(&docs, now(), None, "assignee:me").unwrap();
    assert!(rows.is_empty());
}

#[test]
fn claims_expire_with_the_clock() {
    let docs = backlog();
    let later = taskr_model::Timestamp(NOW + 2 * HOUR);
    let eval = Evaluator::new(&docs, later, None);
    let claimed = eval.matches(&parse_filter("claimed:true").unwrap());
    assert!(claimed.is_empty());
    let ready: BTreeSet<String> = eval
        .matches(&parse_filter("ready:true").unwrap())
        .iter()
        .map(|u| u.to_string())
        .collect();
    assert_eq!(ready, set(&[A, B, F, G]));
}
