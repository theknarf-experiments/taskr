//! Repos syncing over Iroh on loopback, direct only (relays and address lookup off), so the
//! tests need no network beyond 127.0.0.1.

mod common;

use std::net::SocketAddr;

use common::*;
use taskr_model::{Task, Timestamp};
use taskr_sync::{DocUrl, Error, IrohAddr, IrohOptions, IrohRelay, PeerAddr, Repo};
use tempfile::TempDir;

fn loopback(port: u16) -> IrohOptions {
    IrohOptions {
        relay: IrohRelay::Disabled,
        bind: Some(SocketAddr::from(([127, 0, 0, 1], port))),
    }
}

/// A repo with Iroh started on loopback (any port); returns its direct address.
fn iroh_repo() -> (TempDir, Repo, IrohAddr) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::open(dir.path()).unwrap();
    let derived = repo.iroh_id().unwrap();
    let id_only = repo.start_iroh(loopback(0)).unwrap();
    assert_eq!(
        derived, id_only,
        "the id derived from the stored key is the endpoint's"
    );
    let full = repo.iroh_full_address().unwrap();
    assert_eq!(full.id_only(), id_only);
    assert!(!full.direct.is_empty(), "{full}");
    (dir, repo, full)
}

#[test]
fn edits_and_projects_sync_over_iroh() {
    let (_da, a, _) = iroh_repo();
    let (_db, b, b_addr) = iroh_repo();
    let b_events = b.subscribe();

    // The address round-trips through its string form, as it would through config.
    let parsed: PeerAddr = PeerAddr::Iroh(b_addr.clone()).to_string().parse().unwrap();
    assert_eq!(
        a.dial_addr(&parsed, Some(b.peer_id())).unwrap(),
        b.peer_id()
    );
    wait_event(&b_events, "A connecting to B", connected(a.peer_id()));
    assert_eq!(a.peers(), vec![b.peer_id()]);
    assert_eq!(b.peers(), vec![a.peer_id()]);

    edits_flow_both_ways(&a, &b);
    fetch_project_works(&a, &b);
    // And the other way, over the connection B accepted.
    fetch_project_works(&b, &a);
}

#[test]
fn a_dial_expecting_another_peer_is_refused() {
    let (_da, a, _) = iroh_repo();
    let (_db, b, b_addr) = iroh_repo();
    let (_dc, c, _) = iroh_repo();
    let err = a.dial_iroh(&b_addr, Some(c.peer_id())).unwrap_err();
    assert!(
        matches!(err, Error::Transport { .. } | Error::PeerMismatch { .. }),
        "{err}"
    );
    assert!(a.peers().is_empty());
    // Without an expected key, any taskr peer is accepted.
    assert_eq!(a.dial_iroh(&b_addr, None).unwrap(), b.peer_id());
}

#[test]
fn a_kept_peer_is_redialled_after_it_restarts() {
    let (_da, a, _) = iroh_repo();
    let b_dir = tempfile::tempdir().unwrap();
    let (b_id, b_addr) = {
        let b = Repo::open(b_dir.path()).unwrap();
        b.start_iroh(loopback(0)).unwrap();
        (b.peer_id(), b.iroh_full_address().unwrap())
    };
    let port = b_addr.direct[0].port();

    let start_b = || {
        let b = Repo::open(b_dir.path()).unwrap();
        b.start_iroh(loopback(port)).unwrap();
        // The endpoint key is kept in the store: same address after a restart.
        assert_eq!(b.iroh_full_address().unwrap(), b_addr);
        b
    };

    let a_events = a.subscribe();
    let b = start_b();
    a.keep_peer(PeerAddr::Iroh(b_addr.clone()), Some(b_id));
    assert_eq!(a.kept_peers(), vec![PeerAddr::Iroh(b_addr.clone())]);
    wait_event(&a_events, "the first connection", connected(b_id));
    let url = a.create_value(&task(DocUrl::random(), "kept")).unwrap();
    assert_eq!(title(&b, url), None);
    b.fetch(url, TIMEOUT).unwrap();

    // B goes away: A notices, and redials once it is back.
    drop(b);
    wait_event(&a_events, "the disconnect", disconnected(b_id));
    a.edit::<Task, _>(url, |t| {
        t.set_title("while away", "alice", Timestamp(2_000))
    })
    .unwrap();
    let b = start_b();
    wait_event(&a_events, "the redial", connected(b_id));

    // B has the document (stored before), and syncing it brings the edit made meanwhile.
    b.sync_doc(url, TIMEOUT).unwrap();
    assert_eq!(title(&b, url).as_deref(), Some("while away"));

    a.forget_peer(&PeerAddr::Iroh(b_addr));
    assert!(a.kept_peers().is_empty());
}

#[test]
fn iroh_needs_starting_and_other_schemes_are_dialled_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::open(dir.path()).unwrap();
    assert!(repo.iroh_address().is_none());
    let addr: PeerAddr = format!("iroh:{}", "ab".repeat(32)).parse().unwrap();
    assert!(matches!(
        repo.dial_addr(&addr, None),
        Err(Error::NotStarted("iroh"))
    ));
    let ssh: PeerAddr = "ssh://host/path".parse().unwrap();
    assert!(matches!(
        repo.dial_addr(&ssh, None),
        Err(Error::Unsupported(_))
    ));

    // Starting twice is fine; stopping clears the address.
    let first = repo.start_iroh(loopback(0)).unwrap();
    assert_eq!(repo.start_iroh(loopback(0)).unwrap(), first);
    // Without relays it is never "online" through one; asking just must not hang or panic.
    repo.iroh_online(std::time::Duration::from_millis(50))
        .unwrap();
    repo.stop_iroh();
    assert!(matches!(
        repo.iroh_online(std::time::Duration::from_millis(50)),
        Err(Error::NotStarted("iroh"))
    ));
    assert!(repo.iroh_address().is_none());
}
