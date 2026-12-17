//! Repos in temporary directories, connected in-process over `tokio::io::duplex` streams.

use std::time::{Duration, Instant};

use taskr_model::{Board, Document, Project, Task, Timestamp};
use taskr_sync::{DocUrl, Error, Origin, PeerId, Repo, RepoEvent};
use tempfile::TempDir;

/// Generous: CI machines are slow, and nothing here should take long when it works.
const TIMEOUT: Duration = Duration::from_secs(30);

fn repo() -> (TempDir, Repo) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::open(dir.path()).unwrap();
    (dir, repo)
}

/// `a` dials `b` over an in-memory stream, pinning `b`'s key. Returns the peers' keys as each
/// side saw them.
fn connect(a: &Repo, b: &Repo) -> (PeerId, PeerId) {
    let (a_end, b_end) = tokio::io::duplex(64 * 1024);
    std::thread::scope(|s| {
        let accepted = s.spawn(|| b.accept(b_end));
        let dialled = a.dial(a_end, Some(b.peer_id())).unwrap();
        (dialled, accepted.join().unwrap().unwrap())
    })
}

/// Polls `done` until it holds or [`TIMEOUT`] passes.
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn task(project: DocUrl, title: &str) -> Task {
    Task::new(project, title, "todo", Timestamp(1_000))
}

fn title(repo: &Repo, url: DocUrl) -> Option<String> {
    repo.get::<Task>(url).unwrap().map(|t| t.title)
}

#[test]
fn edits_reach_the_other_side_live_both_ways() {
    let (_da, a) = repo();
    let (_db, b) = repo();
    let url = a.create_value(&task(DocUrl::random(), "first")).unwrap();
    let b_events = b.subscribe();

    let (b_key, a_key) = connect(&a, &b);
    assert_eq!((b_key, a_key), (b.peer_id(), a.peer_id()));
    assert_eq!(a.peers(), vec![b.peer_id()]);
    assert!(matches!(
        b_events.recv_timeout(TIMEOUT).unwrap(),
        RepoEvent::PeerConnected { peer } if peer == a.peer_id()
    ));

    // B fetches the document once; from then on it is open on both sides and stays live.
    let fetched = b.fetch(url, TIMEOUT).unwrap();
    assert_eq!(Task::load(&fetched).unwrap().title, "first");

    a.edit::<Task, _>(url, |t| t.set_title("from a", "alice", Timestamp(2_000)))
        .unwrap();
    wait_for("A's edit on B", || {
        title(&b, url).as_deref() == Some("from a")
    });
    let remote = b_events.try_iter().any(|e| {
        e == RepoEvent::DocChanged {
            url,
            origin: Origin::Remote,
        }
    });
    assert!(remote, "B reported the change as remote");

    b.edit::<Task, _>(url, |t| t.set_title("from b", "bob", Timestamp(3_000)))
        .unwrap();
    wait_for("B's edit on A", || {
        title(&a, url).as_deref() == Some("from b")
    });

    // An explicit sync settles: both hold the same history afterwards.
    a.edit::<Task, _>(url, |t| t.add_tag("synced")).unwrap();
    let report = a.sync_doc(url, TIMEOUT).unwrap();
    assert!(report.rounds >= 1);
    wait_for("the same heads", || {
        let heads = |r: &Repo| r.load(url).unwrap().unwrap().get_heads();
        heads(&a) == heads(&b)
    });
    assert_eq!(heads_of(&a, url), report.heads);

    // Closing one side is reported on the other.
    drop(a);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match b_events.recv_timeout(left) {
            Ok(RepoEvent::PeerDisconnected { peer, .. }) => {
                assert_eq!(peer, a_key);
                break;
            }
            Ok(_) => continue,
            Err(e) => panic!("no disconnect event: {e}"),
        }
    }
}

fn heads_of(repo: &Repo, url: DocUrl) -> Vec<automerge::ChangeHash> {
    repo.load(url).unwrap().unwrap().get_heads()
}

#[test]
fn offline_edits_to_the_same_task_converge_once_connected() {
    let (_da, a) = repo();
    let (_db, b) = repo();
    let project = DocUrl::random();
    let mut original = task(project, "shared");
    original.set_description("the quick fox");
    let url = a.create_value(&original).unwrap();
    // B starts from the same history (as if synced earlier), then both go their own way.
    b.create_with(url, a.load(url).unwrap().unwrap()).unwrap();

    a.edit::<Task, _>(url, |t| {
        t.set_description("the quick brown fox");
        t.add_tag("from-a")?;
        t.set_priority(Some(5), "alice", Timestamp(2_000));
        Ok(())
    })
    .unwrap();
    b.edit::<Task, _>(url, |t| {
        t.set_description("the quick fox jumps");
        t.add_tag("from-b")?;
        t.set_assignee(Some("bob"), "bob", Timestamp(2_000))?;
        Ok(())
    })
    .unwrap();

    // Connect over a reader/writer pair each way, as `ssh … taskr serve --stdio` would.
    let (a_read, b_write) = tokio::io::duplex(64 * 1024);
    let (b_read, a_write) = tokio::io::duplex(64 * 1024);
    std::thread::scope(|s| {
        let accepted = s.spawn(|| b.accept_io(b_read, b_write));
        a.dial_io(a_read, a_write, None).unwrap();
        accepted.join().unwrap().unwrap();
    });

    a.sync_doc(url, TIMEOUT).unwrap();
    b.sync_doc(url, TIMEOUT).unwrap();
    wait_for("both sides to converge", || {
        heads_of(&a, url) == heads_of(&b, url)
    });

    let (on_a, on_b) = (
        a.get::<Task>(url).unwrap().unwrap(),
        b.get::<Task>(url).unwrap().unwrap(),
    );
    assert_eq!(on_a, on_b);
    assert_eq!(on_a.description.as_str(), "the quick brown fox jumps");
    assert!(on_a.tags.contains_key("from-a") && on_a.tags.contains_key("from-b"));
    assert_eq!(on_a.priority, Some(5));
    assert_eq!(on_a.assignee.as_deref(), Some("bob"));
}

#[test]
fn fetch_project_brings_every_task_and_board() {
    let (_da, a) = repo();
    let (_db, b) = repo();

    let project_url = a.create_value(&Project::new("taskr", "TSK")).unwrap();
    let mut links = Vec::new();
    for i in 0..3 {
        let t = a
            .create_value(&task(project_url, &format!("task {i}")))
            .unwrap();
        a.edit::<Project, _>(project_url, |p| {
            p.add_task(t, Timestamp(1_000));
            Ok(())
        })
        .unwrap();
        links.push(t);
    }
    let board = a.create_value(&Board::new(project_url, "Sprint")).unwrap();
    a.edit::<Project, _>(project_url, |p| p.add_board(board, "Sprint"))
        .unwrap();
    links.push(board);
    links.sort();

    connect(&b, &a);
    let fetch = b.fetch_project(project_url, TIMEOUT).unwrap();
    assert_eq!(fetch.project.name, "taskr");
    assert_eq!(fetch.fetched, links);
    assert!(fetch.missing.is_empty(), "{:?}", fetch.missing);

    let mut all = links.clone();
    all.push(project_url);
    all.sort();
    assert_eq!(b.list().unwrap(), all);
    for (i, t) in links.iter().filter(|u| **u != board).enumerate() {
        assert!(title(&b, *t).unwrap().starts_with("task "), "task {i}");
    }
    assert_eq!(b.get::<Board>(board).unwrap().unwrap().name, "Sprint");

    // The project is followed: a task linked to it later arrives on its own.
    let late = a.create_value(&task(project_url, "late")).unwrap();
    a.edit::<Project, _>(project_url, |p| {
        p.add_task(late, Timestamp(5_000));
        Ok(())
    })
    .unwrap();
    wait_for("the late task on B", || {
        title(&b, late).as_deref() == Some("late")
    });
}

#[test]
fn documents_and_identity_survive_a_reopen_and_the_store_is_locked_while_open() {
    let dir = tempfile::tempdir().unwrap();
    let (url, key) = {
        let repo = Repo::open(dir.path()).unwrap();
        assert!(matches!(Repo::open(dir.path()), Err(Error::Locked(_))));
        assert!(matches!(
            Repo::open_wait(dir.path(), Duration::from_millis(100)),
            Err(Error::Locked(_))
        ));
        let url = repo.create_value(&task(DocUrl::random(), "kept")).unwrap();
        repo.edit::<Task, _>(url, |t| t.add_tag("also-kept"))
            .unwrap();
        (url, repo.peer_id())
    };

    let repo = Repo::open(dir.path()).unwrap();
    assert_eq!(repo.peer_id(), key);
    assert_eq!(repo.list().unwrap(), vec![url]);
    assert!(repo.contains(url).unwrap());
    let kept = repo.get::<Task>(url).unwrap().unwrap();
    assert_eq!(kept.title, "kept");
    assert!(kept.tags.contains_key("also-kept"));

    // A waiting open gets the store once the holder lets go.
    std::thread::scope(|s| {
        let waiter = s.spawn(|| Repo::open_wait(dir.path(), TIMEOUT));
        std::thread::sleep(Duration::from_millis(100));
        drop(repo);
        let reopened = waiter.join().unwrap().unwrap();
        assert_eq!(reopened.peer_id(), key);
    });
}

#[test]
fn documents_are_created_once_and_edited_only_when_present() {
    let (_d, repo) = repo();
    let missing = DocUrl::random();
    assert!(repo.load(missing).unwrap().is_none());
    assert!(!repo.contains(missing).unwrap());
    assert!(matches!(
        repo.edit::<Task, _>(missing, |t| t.add_tag("x")),
        Err(Error::NotFound(u)) if u == missing
    ));

    let events = repo.subscribe();
    let doc = task(DocUrl::random(), "once").new_doc().unwrap();
    let url = repo.create(doc.clone()).unwrap();
    assert_eq!(
        events.try_recv().unwrap(),
        RepoEvent::DocChanged {
            url,
            origin: Origin::Local
        }
    );
    assert!(matches!(repo.create_with(url, doc.clone()), Err(Error::Exists(u)) if u == url));
    // Saving what is already stored writes and reports nothing.
    repo.save(url, &doc).unwrap();
    assert!(events.try_recv().is_err());
    // Without peers, syncing is refused rather than pretending.
    assert!(matches!(
        repo.sync_doc(url, TIMEOUT),
        Err(Error::NotConnected)
    ));
}

#[test]
fn a_peer_with_another_key_than_expected_is_refused() {
    let (_da, a) = repo();
    let (_db, b) = repo();
    let (_dc, c) = repo();
    let (a_end, b_end) = tokio::io::duplex(64 * 1024);
    std::thread::scope(|s| {
        let accepted = s.spawn(|| b.accept(b_end));
        // A expects C but reaches B.
        let dialled = a.dial(a_end, Some(c.peer_id()));
        assert!(
            matches!(
                dialled,
                Err(Error::Handshake(_) | Error::PeerMismatch { .. })
            ),
            "{dialled:?}"
        );
        assert!(accepted.join().unwrap().is_err());
    });
    assert!(a.peers().is_empty() && b.peers().is_empty());
}

#[test]
fn an_oversized_frame_ends_the_connection_before_the_handshake() {
    use tokio::io::AsyncWriteExt;

    let (_d, repo) = repo();
    let (ours, raw) = tokio::io::duplex(64 * 1024);
    let (_raw_read, mut raw_write) = tokio::io::split(raw);
    std::thread::scope(|s| {
        let accepted = s.spawn(|| repo.accept(ours));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let too_big = u32::try_from(taskr_sync::MAX_FRAME_BYTES + 1).unwrap();
            raw_write.write_all(&too_big.to_be_bytes()).await.unwrap();
            raw_write.flush().await.unwrap();
        });
        let err = accepted.join().unwrap().unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
    });
}
