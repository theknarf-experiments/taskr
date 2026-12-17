//! Timings for the batch paths (design §6.3: "measure the startup cost"). Ignored by default
//! because it takes a few seconds and only prints numbers; run it with
//! `cargo nextest run -p taskr-query --run-ignored only --no-capture batch_timings`.

mod common;

use std::time::Instant;

use common::*;
use taskr_model::Timestamp;
use taskr_query::eval;
use taskr_query::{LiveEngine, Query, query_once};

const FILTER: &str = "ready:true -tag:blocked priority:>2";

#[test]
#[ignore = "prints timings; takes a few seconds"]
fn batch_timings() {
    for n in [100, 1000] {
        let docs = generated(n, 1, 1);

        // Engine: start, load, run one filter, shut down.
        let mut engine_ms = Vec::new();
        let mut hits = 0;
        for _ in 0..3 {
            let started = Instant::now();
            let rows = query_once(docs.clone(), now(), Some(ME), Query::Filter(FILTER)).unwrap();
            engine_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            hits = rows.len();
        }

        // Direct evaluator, same filter.
        let started = Instant::now();
        let rows = eval::query(&docs, now(), Some(ME), FILTER).unwrap();
        let eval_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(rows.len(), hits);

        // Live engine: a running engine answering a new query, and an edit.
        let live = LiveEngine::start(docs.clone(), now(), Some(ME)).unwrap();
        live.sync().unwrap();
        let started = Instant::now();
        live.add_filter("q", FILTER).unwrap();
        live.sync().unwrap();
        let add_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        live.set_now(Timestamp(NOW + HOUR));
        live.sync().unwrap();
        let edit_ms = started.elapsed().as_secs_f64() * 1000.0;
        live.shutdown().unwrap();

        eprintln!(
            "{n:>5} tasks ({hits} hits): query_once {engine_ms:.0?} ms | direct eval {eval_ms:.2} ms \
             | live: add query + sync {add_ms:.0} ms, clock edit + sync {edit_ms:.0} ms"
        );
    }
}
