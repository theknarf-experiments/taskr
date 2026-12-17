//! The dep2 engine: standard rules, compiled filters, live updates, boards, and agreement with
//! the direct evaluator.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use common::*;
use taskr_model::{Component, Lane, Source, Timestamp};
use taskr_query::eval::Evaluator;
use taskr_query::{
    ComponentQueries, Doc, Error, LiveEngine, Query, Value, parse_filter, query_once,
};

/// A query copying every standard relation into an output of its own.
const STANDARD: &str = "
.out
.decl r_category_of(t: string, c: string)
.decl r_done(t: string)
.decl r_open(t: string)
.decl r_blocked(t: string)
.decl r_claimed(t: string)
.decl r_ready(t: string)
.decl r_blocks(d: string, t: string)
.decl r_blocked_by(t: string, d: string)
.rule
r_category_of(T, C) :- category_of(T, C).
r_done(T) :- done(T).
r_open(T) :- open(T).
r_blocked(T) :- blocked(T).
r_claimed(T) :- claimed(T).
r_ready(T) :- ready(T).
r_blocks(D, T) :- blocks(D, T).
r_blocked_by(T, D) :- blocked_by(T, D).
";

fn unary(engine: &LiveEngine, relation: &str) -> BTreeSet<String> {
    engine.rows("std", relation).unwrap().strings("t")
}

fn pairs(engine: &LiveEngine, relation: &str) -> BTreeSet<(String, String)> {
    let rows = engine.rows("std", relation).unwrap();
    rows.rows
        .iter()
        .map(|r| (r[0].to_string(), r[1].to_string()))
        .collect()
}

fn pair(a: u8, b: u8) -> (String, String) {
    (url(a).to_string(), url(b).to_string())
}

fn filter_set(engine: &LiveEngine, id: &str) -> BTreeSet<String> {
    engine.tasks(id).unwrap().strings("t")
}

#[test]
fn standard_rules_filters_and_live_updates() {
    let engine = LiveEngine::start(backlog(), now(), Some(ME)).unwrap();
    let updates = engine.subscribe();
    engine.add_query("std", STANDARD).unwrap();
    let cases = cases();
    for (i, (filter, _)) in cases.iter().enumerate() {
        engine.add_filter(&format!("f{i}"), filter).unwrap();
    }
    engine.sync().unwrap();

    // The standard rules.
    assert_eq!(unary(&engine, "r_done"), set(&[D, E]));
    assert_eq!(unary(&engine, "r_open"), set(&[A, B, C, F, G, H, I]));
    assert_eq!(unary(&engine, "r_blocked"), set(&[C, H, I]));
    assert_eq!(unary(&engine, "r_claimed"), set(&[G]));
    assert_eq!(unary(&engine, "r_ready"), set(&[A, B, F]));
    assert_eq!(
        pairs(&engine, "r_blocks"),
        [pair(A, C), pair(C, H), pair(UNKNOWN, I)].into()
    );
    assert_eq!(
        pairs(&engine, "r_blocked_by"),
        [pair(C, A), pair(H, C), pair(H, A), pair(I, UNKNOWN)].into()
    );
    let categories = pairs(&engine, "r_category_of");
    assert!(categories.contains(&(url(B).to_string(), "active".to_owned())));
    assert!(categories.contains(&(url(E).to_string(), "cancelled".to_owned())));
    assert_eq!(categories.len(), 9);

    // Every compiled filter.
    for (i, (filter, want)) in cases.iter().enumerate() {
        assert_eq!(
            filter_set(&engine, &format!("f{i}")),
            set(want),
            "filter {filter:?}"
        );
    }
    // Filter rows carry the task's columns.
    let mine = engine
        .tasks(&format!("f{}", index_of(&cases, "assignee:me")))
        .unwrap();
    assert_eq!(
        mine.values("title").collect::<Vec<_>>(),
        [&Value::from("Fix login bug")]
    );
    assert_eq!(
        mine.values("category").collect::<Vec<_>>(),
        [&Value::from("active")]
    );

    // The clock moves past G's lease: the claim expires and G becomes ready.
    engine.set_now(Timestamp(NOW + 2 * HOUR));
    engine.sync().unwrap();
    assert!(unary(&engine, "r_claimed").is_empty());
    assert_eq!(unary(&engine, "r_ready"), set(&[A, B, F, G]));

    // A is done: C unblocks; H stays blocked by C only.
    let mut docs: BTreeMap<_, _> = backlog().into_iter().collect();
    let Some(Doc::Task(a)) = docs.get_mut(&url(A)) else {
        panic!()
    };
    a.status = "done".into();
    engine.upsert(url(A), a.clone());
    engine.sync().unwrap();
    assert_eq!(unary(&engine, "r_blocked"), set(&[H, I]));
    assert_eq!(unary(&engine, "r_ready"), set(&[B, C, F, G]));
    assert_eq!(
        pairs(&engine, "r_blocked_by"),
        [pair(H, C), pair(I, UNKNOWN)].into()
    );
    let ready_filter = format!("f{}", index_of(&cases, "ready:true"));
    assert_eq!(filter_set(&engine, &ready_filter), set(&[B, C, F, G]));

    // Removing a document retracts its facts.
    engine.remove(&url(B));
    engine.sync().unwrap();
    assert_eq!(unary(&engine, "r_ready"), set(&[C, F, G]));
    assert_eq!(filter_set(&engine, &ready_filter), set(&[C, F, G]));
    let login = format!("f{}", index_of(&cases, "login"));
    assert!(filter_set(&engine, &login).is_empty());

    // The missing dependency arrives (done): I unblocks.
    let mut unknown = task("Late arrival", "done", 0);
    unknown.add_tag("x").unwrap();
    engine.upsert(url(UNKNOWN), unknown);
    engine.sync().unwrap();
    assert_eq!(unary(&engine, "r_blocked"), set(&[H]));

    // Notifications came, naming changed queries, with growing versions.
    let got: Vec<_> = updates.try_iter().collect();
    assert!(got.len() >= 2, "{got:?}");
    assert!(got.windows(2).all(|w| w[0].version <= w[1].version));
    assert!(
        got.iter().any(|u| u.changed.contains(&ready_filter)),
        "{got:?}"
    );
    assert!(got.last().unwrap().version <= engine.version());

    // A removed query is gone.
    assert!(engine.remove_query("std"));
    assert!(matches!(
        engine.rows("std", "r_ready"),
        Err(Error::UnknownQuery(_))
    ));
    engine.shutdown().unwrap();
}

fn index_of(cases: &[(&str, Vec<u8>)], filter: &str) -> usize {
    cases.iter().position(|(f, _)| *f == filter).unwrap()
}

#[test]
fn boards_and_bad_queries() {
    let engine = LiveEngine::start(backlog(), now(), Some(ME)).unwrap();

    let mut board = empty_board();
    board.rules = "
.out
.decl hot(t: string, title: string, n: number)
.rule
hot(T, Title, N) :- ready(T), task(T, _, Title, _, _), priority(T, N), N >= 5.
"
    .into();
    board.components = vec![
        Component::Kanban {
            lanes: vec![
                lane("To do", Source::Filter("category:todo".into())),
                lane("Doing", Source::Filter("category:active".into())),
                lane("Hot", Source::Relation("hot".into())),
            ],
            card_fields: vec!["title".into()],
        },
        Component::Table {
            source: Source::Filter("ready:true".into()),
            columns: vec!["title".into()],
            sort: vec!["-priority".into()],
            limit: None,
        },
    ];
    let queries = engine.add_board(&url(BOARD), &board).unwrap();
    engine.sync().unwrap();
    let rules = queries.rules.clone().unwrap();
    let ComponentQueries::Kanban(lanes) = &queries.components[0] else {
        panic!()
    };
    let ComponentQueries::Table(table) = &queries.components[1] else {
        panic!()
    };
    assert_eq!(
        engine.tasks(&lanes[0].query).unwrap().strings("t"),
        set(&[A, C, F, G, H, I])
    );
    assert_eq!(
        engine.tasks(&lanes[1].query).unwrap().strings("t"),
        set(&[B])
    );
    assert_eq!(
        (lanes[2].query.as_str(), lanes[2].relation.as_str()),
        (rules.as_str(), "hot")
    );
    let hot = engine.rows(&rules, "hot").unwrap();
    assert_eq!(hot.columns, ["t", "title", "n"]);
    let mut hot_rows = hot.rows.clone();
    hot_rows.sort_by_key(|r| r[2].as_int());
    assert_eq!(
        hot_rows,
        [
            vec![
                Value::Str(url(A).to_string()),
                Value::from("Set up CI"),
                Value::Int(5)
            ],
            vec![
                Value::Str(url(B).to_string()),
                Value::from("Fix login bug"),
                Value::Int(10)
            ],
        ]
    );
    assert_eq!(
        engine.tasks(&table.query).unwrap().strings("t"),
        set(&[A, B, F])
    );
    assert_eq!(engine.query_ids().len(), 4);

    // A board naming a relation its rules don't define is rejected, leaving nothing behind.
    let mut bad = board.clone();
    bad.components[1] = Component::Table {
        source: Source::Relation("nope".into()),
        columns: vec![],
        sort: vec![],
        limit: None,
    };
    assert!(matches!(
        engine.add_board(&url(BOARD), &bad),
        Err(Error::Board(_))
    ));
    assert!(engine.query_ids().is_empty());
    assert!(!engine.remove_board(&url(BOARD)));

    // Bad Datalog and bad filters are reported, not run.
    let err = engine.add_query("bad", ".out\n.decl x(t: string)\n.rule\nx(T) :- nope(T).\n");
    assert!(matches!(err, Err(Error::Program(_))), "{err:?}");
    let err = engine.add_filter("bad", "tag:");
    assert!(matches!(err, Err(Error::Filter { .. })), "{err:?}");
    assert!(matches!(engine.tasks("nope"), Err(Error::UnknownQuery(_))));
    engine.add_filter("ok", "tag:x").unwrap();
    assert!(matches!(
        engine.rows("ok", "nope"),
        Err(Error::UnknownRelation { .. })
    ));
    engine.shutdown().unwrap();
}

fn lane(title: &str, source: Source) -> Lane {
    Lane {
        title: title.into(),
        source,
        on_drop: BTreeMap::new(),
    }
}

#[test]
fn query_once_runs_programs_and_filters() {
    let rows = query_once(
        backlog(),
        now(),
        Some(ME),
        Query::Program {
            source: ".out\n.decl n(c: number)\n.rule\nn(count(T)) :- ready(T).\n",
            relation: "n",
        },
    )
    .unwrap();
    assert_eq!(rows.columns, ["c"]);
    assert_eq!(rows.rows, [vec![Value::Int(3)]]);

    let rows = query_once(backlog(), now(), Some(ME), Query::Filter("tag:backend")).unwrap();
    assert_eq!(rows.strings("t"), set(&[B, G]));
}

/// The direct evaluator and the engine agree on generated backlogs, before and after edits.
#[test]
fn evaluator_matches_engine() {
    const FILTERS: &[&str] = &[
        "",
        "open:true",
        "ready:true",
        "-ready:true",
        "blocked:true",
        "claimed:true",
        "done:true category:cancelled",
        "status:todo,review",
        "status:gone",
        "category:todo,active -tag:blocked",
        "tag:backend,bug",
        "-tag:backend -tag:frontend",
        "assignee:me",
        "assignee:none",
        "-assignee:ada,carol",
        "claimed_by:me",
        "claimed_by:ada,carol",
        "priority:>5",
        "priority:<=0,none",
        "-priority:3",
        "due:<now",
        "due:<=today",
        "due:>now+2d",
        "due:2027-01-03",
        "due:none ready:true",
        "created:>=now-7d",
        "created:<2026-12-20",
        "project:P1",
        "login",
        "café",
        "-\"auth\"",
        "deploy ready:true",
        "ready:false open:true",
        "blocked:false,true",
    ];
    let mut docs: BTreeMap<_, _> = generated(300, 2, 42).into_iter().collect();
    let engine = LiveEngine::start(docs.clone(), now(), Some("bob")).unwrap();
    for (i, filter) in FILTERS.iter().enumerate() {
        engine.add_filter(&format!("f{i}"), filter).unwrap();
    }
    let check = |docs: &BTreeMap<_, Doc>, at: Timestamp, round: &str| {
        engine.sync().unwrap();
        let docs: Vec<_> = docs.iter().map(|(u, d)| (*u, d.clone())).collect();
        let eval = Evaluator::new(&docs, at, Some("bob"));
        for (i, filter) in FILTERS.iter().enumerate() {
            let want: BTreeSet<String> = eval
                .matches(&parse_filter(filter).unwrap())
                .iter()
                .map(|u| u.to_string())
                .collect();
            let got = filter_set(&engine, &format!("f{i}"));
            assert_eq!(got, want, "{round}: filter {filter:?}");
            // Same rows, columns included.
            assert_eq!(
                engine.tasks(&format!("f{i}")).unwrap(),
                eval.rows(&parse_filter(filter).unwrap()),
                "{round}: rows of {filter:?}"
            );
        }
    };
    check(&docs, now(), "initial");

    // Edit a batch of tasks (status, tags, deps), remove some, move the clock.
    let mut rng = Rng::new(9);
    let urls: Vec<_> = docs.keys().copied().collect();
    for _ in 0..40 {
        let u = *rng.pick(&urls);
        if let Some(Doc::Task(t)) = docs.get_mut(&u) {
            t.status = (*rng.pick(&["todo", "doing", "done", "wontfix"])).to_owned();
            if rng.chance(50) {
                t.add_tag("bug").unwrap();
            }
            t.priority = if rng.chance(50) {
                Some(rng.below(10) as i64)
            } else {
                None
            };
            let doc = Doc::Task(t.clone());
            engine.upsert(u, doc);
        }
    }
    for _ in 0..10 {
        let u = *rng.pick(&urls);
        if matches!(docs.get(&u), Some(Doc::Task(_))) {
            docs.remove(&u);
            engine.remove(&u);
        }
    }
    let later = Timestamp(NOW + 90 * 60 * 1000);
    engine.set_now(later);
    check(&docs, later, "after edits");
    engine.shutdown().unwrap();
}

#[test]
fn engine_starts_syncs_and_shuts_down() {
    let engine = LiveEngine::start(backlog(), now(), None).unwrap();
    engine.sync_timeout(Duration::from_secs(30)).unwrap();
    engine.shutdown().unwrap();
}

/// Edits racing with syncs: every sync returns (a barrier must never wait for a change its own
/// thread hasn't polled yet) and reflects the edits made before it.
#[test]
fn syncs_keep_up_with_concurrent_edits() {
    let engine = LiveEngine::start(backlog(), now(), Some(ME)).unwrap();
    engine.add_filter("bugs", "tag:bug").unwrap();
    let docs = generated(200, 1, 5);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for (u, d) in &docs {
                engine.upsert(*u, d.clone());
            }
        });
        for _ in 0..20 {
            engine.sync_timeout(Duration::from_secs(20)).unwrap();
        }
    });
    engine.sync_timeout(Duration::from_secs(20)).unwrap();
    let mut all = backlog();
    all.extend(docs);
    let want = Evaluator::new(&all, now(), Some(ME))
        .matches(&parse_filter("tag:bug").unwrap())
        .iter()
        .map(|u| u.to_string())
        .collect::<BTreeSet<_>>();
    assert_eq!(filter_set(&engine, "bugs"), want);
    engine.shutdown().unwrap();
}
