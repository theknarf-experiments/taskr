//! Documents to facts, one document type at a time.

mod common;

use common::*;
use taskr_model::{Board, ExternalLink, Link, LinkKind, Timestamp};
use taskr_query::facts::facts;
use taskr_query::{Cell, Doc, Fact};

fn f(relation: &'static str, cells: Vec<Cell>) -> Fact {
    Fact { relation, cells }
}

fn s(x: &str) -> Cell {
    Cell::Str(x.to_owned())
}

#[test]
fn project_facts() {
    let p = url(PROJECT).to_string();
    let got: Vec<Fact> = facts(&url(PROJECT), &Doc::Project(project()))
        .into_iter()
        .collect();
    let mut want = vec![
        f("project", vec![s(&p), s("Fixture"), s("FIX")]),
        f(
            "status_def",
            vec![s(&p), s("todo"), s("To do"), s("todo"), Cell::Int(0)],
        ),
        f(
            "status_def",
            vec![s(&p), s("doing"), s("Doing"), s("active"), Cell::Int(1)],
        ),
        f(
            "status_def",
            vec![s(&p), s("review"), s("Review"), s("active"), Cell::Int(2)],
        ),
        f(
            "status_def",
            vec![s(&p), s("done"), s("Done"), s("done"), Cell::Int(3)],
        ),
        f(
            "status_def",
            vec![
                s(&p),
                s("wontfix"),
                s("Won't fix"),
                s("cancelled"),
                Cell::Int(4),
            ],
        ),
    ];
    want.sort();
    assert_eq!(got, want);
}

#[test]
fn minimal_task_facts() {
    let t = task("Plain", "todo", 0);
    let got: Vec<Fact> = facts(&url(A), &Doc::Task(t)).into_iter().collect();
    assert_eq!(
        got,
        [f(
            "task",
            vec![
                s(&url(A).to_string()),
                s(&url(PROJECT).to_string()),
                s("Plain"),
                s("todo"),
                Cell::Int(NOW)
            ]
        )]
    );
}

#[test]
fn full_task_facts() {
    let mut t = task("Full", "doing", 1);
    t.priority = Some(7);
    t.assignee = Some("ada".into());
    t.deadline = Some(Timestamp(NOW + DAY));
    t.set_description("Some text");
    t.add_tag("Backend").unwrap();
    t.add_dependency(url(A), url(B)).unwrap();
    t.claim("carol", Timestamp(NOW + HOUR), Timestamp(NOW))
        .unwrap();
    let link = Link {
        kind: LinkKind::Pr,
        reference: "#12".into(),
        note: None,
    };
    t.add_link(link.clone()).unwrap();
    t.links.push(link); // a duplicate is still one fact
    t.mark_external_pending_create("gh");
    t.mark_external_linked("jira", "ABC-1", "1001", None, Timestamp(NOW));
    t.external
        .insert("old".into(), ExternalLink::pending_create());
    t.set_meta("agent", "x1").unwrap();

    let a = url(A).to_string();
    let got: Vec<Fact> = facts(&url(A), &Doc::Task(t)).into_iter().collect();
    let mut want = vec![
        f(
            "task",
            vec![
                s(&a),
                s(&url(PROJECT).to_string()),
                s("Full"),
                s("doing"),
                Cell::Int(NOW - DAY),
            ],
        ),
        f("priority", vec![s(&a), Cell::Int(7)]),
        f("assignee", vec![s(&a), s("ada")]),
        f("deadline", vec![s(&a), Cell::Int(NOW + DAY)]),
        f("desc", vec![s(&a), s("Some text")]),
        f("tag", vec![s(&a), s("backend")]),
        f("depends_on", vec![s(&a), s(&url(B).to_string())]),
        f("claim", vec![s(&a), s("carol"), Cell::Int(NOW + HOUR)]),
        f("link", vec![s(&a), s("pr"), s("#12")]),
        f("external", vec![s(&a), s("gh"), s(""), s("pending_create")]),
        f("external", vec![s(&a), s("jira"), s("ABC-1"), s("linked")]),
        f(
            "external",
            vec![s(&a), s("old"), s(""), s("pending_create")],
        ),
        f("meta", vec![s(&a), s("agent"), s("x1")]),
    ];
    want.sort();
    assert_eq!(got, want);
}

#[test]
fn board_facts() {
    let b = Board::new(url(PROJECT), "Sprint");
    let got: Vec<Fact> = facts(&url(BOARD), &Doc::Board(b)).into_iter().collect();
    assert_eq!(
        got,
        [f(
            "board",
            vec![
                s(&url(BOARD).to_string()),
                s(&url(PROJECT).to_string()),
                s("Sprint")
            ]
        )]
    );
}

#[test]
fn every_fact_fits_its_relation() {
    for (url, doc) in generated(50, 2, 7).iter().chain(&backlog()) {
        for fact in facts(url, doc) {
            let relation = taskr_filter_datalog::schema::find(fact.relation).unwrap();
            assert_eq!(relation.arity(), fact.cells.len(), "{fact:?}");
            for (cell, (_, ty)) in fact.cells.iter().zip(relation.columns) {
                let ok = matches!(
                    (cell, ty),
                    (
                        Cell::Str(_),
                        taskr_filter_datalog::schema::ColumnType::String
                    ) | (
                        Cell::Int(_),
                        taskr_filter_datalog::schema::ColumnType::Number
                    )
                );
                assert!(ok, "{fact:?}");
            }
        }
    }
}
