//! Helpers shared by the transport tests.

#![allow(dead_code)]

use std::time::{Duration, Instant};

use taskr_model::{Board, Document, Project, Task, Timestamp};
use taskr_sync::{DocUrl, PeerId, Repo, RepoEvent};

/// Generous: CI machines are slow, and nothing here should take long when it works.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// Polls `done` until it holds or [`TIMEOUT`] passes.
pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits for an event matching `pred`, skipping others.
pub fn wait_event(
    events: &crossbeam_channel::Receiver<RepoEvent>,
    what: &str,
    pred: impl Fn(&RepoEvent) -> bool,
) -> RepoEvent {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(e) if pred(&e) => return e,
            Ok(_) => continue,
            Err(e) => panic!("no event {what}: {e}"),
        }
    }
}

pub fn connected(peer: PeerId) -> impl Fn(&RepoEvent) -> bool {
    move |e| matches!(e, RepoEvent::PeerConnected { peer: p } if *p == peer)
}

pub fn disconnected(peer: PeerId) -> impl Fn(&RepoEvent) -> bool {
    move |e| matches!(e, RepoEvent::PeerDisconnected { peer: p, .. } if *p == peer)
}

pub fn task(project: DocUrl, title: &str) -> Task {
    Task::new(project, title, "todo", Timestamp(1_000))
}

pub fn title(repo: &Repo, url: DocUrl) -> Option<String> {
    repo.get::<Task>(url).unwrap().map(|t| t.title)
}

pub fn heads(repo: &Repo, url: DocUrl) -> Vec<automerge::ChangeHash> {
    repo.load(url).unwrap().unwrap().get_heads()
}

/// With `a` and `b` connected: a task created on A is fetched by B, and edits then flow live
/// both ways; an explicit sync settles.
pub fn edits_flow_both_ways(a: &Repo, b: &Repo) {
    let url = a.create_value(&task(DocUrl::random(), "first")).unwrap();
    let fetched = b.fetch(url, TIMEOUT).unwrap();
    assert_eq!(Task::load(&fetched).unwrap().title, "first");

    a.edit::<Task, _>(url, |t| t.set_title("from a", "alice", Timestamp(2_000)))
        .unwrap();
    wait_for("A's edit on B", || {
        title(b, url).as_deref() == Some("from a")
    });
    b.edit::<Task, _>(url, |t| t.set_title("from b", "bob", Timestamp(3_000)))
        .unwrap();
    wait_for("B's edit on A", || {
        title(a, url).as_deref() == Some("from b")
    });

    a.edit::<Task, _>(url, |t| t.add_tag("synced")).unwrap();
    let report = a.sync_doc(url, TIMEOUT).unwrap();
    assert_eq!(report.heads, heads(a, url));
    wait_for("the same heads", || heads(a, url) == heads(b, url));
}

/// A project on `a` with three tasks and a board; returns it and its links, sorted.
pub fn project_on(a: &Repo) -> (DocUrl, Vec<DocUrl>) {
    let project = a.create_value(&Project::new("taskr", "TSK")).unwrap();
    let mut links = Vec::new();
    for i in 0..3 {
        let t = a
            .create_value(&task(project, &format!("task {i}")))
            .unwrap();
        a.edit::<Project, _>(project, |p| {
            p.add_task(t, Timestamp(1_000));
            Ok(())
        })
        .unwrap();
        links.push(t);
    }
    let board = a.create_value(&Board::new(project, "Sprint")).unwrap();
    a.edit::<Project, _>(project, |p| p.add_board(board, "Sprint"))
        .unwrap();
    links.push(board);
    links.sort();
    (project, links)
}

/// `b` fetches `a`'s project with everything it links to.
pub fn fetch_project_works(a: &Repo, b: &Repo) {
    let (project, links) = project_on(a);
    let fetch = b.fetch_project(project, TIMEOUT).unwrap();
    assert_eq!(fetch.project.name, "taskr");
    assert_eq!(fetch.fetched, links);
    assert!(fetch.missing.is_empty(), "{:?}", fetch.missing);
    for link in &links {
        assert!(b.contains(*link).unwrap());
    }
}
