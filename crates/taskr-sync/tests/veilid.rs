//! Repos syncing over Veilid on veilid-core's in-process mock network (feature `veilid-mock`,
//! which this test requires: `cargo test -p taskr-sync --features veilid-mock`).

mod common;

use std::time::Duration;

use common::*;
use taskr_sync::{
    DocUrl, Error, PeerAddr, Repo, VeilidEndpointConfig, VeilidOptions, VeilidStatus,
};
use tempfile::TempDir;

/// Short timeouts so failures show quickly (after the fork's own tests).
fn options() -> VeilidOptions {
    let mut endpoint = VeilidEndpointConfig::default();
    endpoint.call_timeout = Duration::from_secs(5);
    endpoint.handshake_timeout = Duration::from_secs(10);
    endpoint.route_allocation_timeout = Duration::from_secs(10);
    endpoint.close_timeout = Duration::from_secs(2);
    VeilidOptions {
        endpoint,
        allow_mock_network: true,
        ..VeilidOptions::default()
    }
}

fn start(repo: &Repo) -> PeerAddr {
    assert_eq!(repo.veilid_status(), VeilidStatus::Stopped);
    repo.start_veilid(options()).unwrap();
    let status = repo.wait_veilid(TIMEOUT).unwrap();
    assert!(matches!(status, VeilidStatus::Ready { .. }), "{status:?}");
    let addr = repo.wait_veilid_address(TIMEOUT).unwrap();
    assert!(addr.is_record(), "a stable DHT address: {addr}");
    assert_eq!(repo.veilid_address(), Some(addr.clone()));
    PeerAddr::Veilid(addr)
}

fn veilid_repo() -> (TempDir, Repo, PeerAddr) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::open(dir.path()).unwrap();
    let addr = start(&repo);
    (dir, repo, addr)
}

#[test]
fn edits_and_projects_sync_over_veilid() {
    let (_da, a, _) = veilid_repo();
    let (_db, b, b_addr) = veilid_repo();
    let b_events = b.subscribe();

    let parsed: PeerAddr = b_addr.to_string().parse().unwrap();
    assert_eq!(
        a.dial_addr(&parsed, Some(b.peer_id())).unwrap(),
        b.peer_id()
    );
    wait_event(&b_events, "A connecting to B", connected(a.peer_id()));

    edits_flow_both_ways(&a, &b);
    fetch_project_works(&a, &b);
}

#[test]
fn a_kept_veilid_peer_is_dialled_once_ready_and_redialled_after_a_restart() {
    let a_dir = tempfile::tempdir().unwrap();
    let a = Repo::open(a_dir.path()).unwrap();
    let b_dir = tempfile::tempdir().unwrap();
    let (b_id, b_addr) = {
        let b = Repo::open(b_dir.path()).unwrap();
        (b.peer_id(), start(&b))
    };

    // Kept before A's Veilid is up: the supervisor waits for it.
    let a_events = a.subscribe();
    a.keep_peer(b_addr.clone(), Some(b_id));
    let b = Repo::open(b_dir.path()).unwrap();
    // The address is kept in the store: the same after a restart.
    assert_eq!(start(&b), b_addr);
    start(&a);
    wait_event(&a_events, "the first connection", connected(b_id));
    let url = a.create_value(&task(DocUrl::random(), "kept")).unwrap();
    b.fetch(url, TIMEOUT).unwrap();

    drop(b);
    wait_event(&a_events, "the disconnect", disconnected(b_id));
    let b = Repo::open(b_dir.path()).unwrap();
    assert_eq!(start(&b), b_addr);
    wait_event(&a_events, "the redial", connected(b_id));
    assert!(b.contains(url).unwrap());
}

#[test]
fn the_mock_network_is_refused_unless_allowed_and_a_start_can_be_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::open(dir.path()).unwrap();
    assert!(matches!(
        repo.wait_veilid(Duration::from_millis(10)),
        Err(Error::NotStarted("veilid"))
    ));

    repo.start_veilid(VeilidOptions {
        allow_mock_network: false,
        ..options()
    })
    .unwrap();
    let err = repo.wait_veilid(TIMEOUT).unwrap_err();
    assert!(err.to_string().contains("mock network"), "{err}");
    assert!(matches!(repo.veilid_status(), VeilidStatus::Failed(_)));
    assert!(repo.veilid_address().is_none());

    // A failed start can be retried; stopping returns to Stopped.
    repo.start_veilid(options()).unwrap();
    repo.stop_veilid();
    assert_eq!(repo.veilid_status(), VeilidStatus::Stopped);
}
