//! Syncing until done: one document, all of them, or a project with everything it links to.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use automerge::{AutoCommit, ChangeHash};
use futures::StreamExt;
use subduction_core::timeout::call::CallTimeout;
use taskr_model::{DocUrl, Document, Project};

use crate::{
    Error, Repo,
    convert::sedimentree_id,
    repo::{OpenDoc, Shared, lock, project_links},
};

/// How long to wait before retrying a sync round no peer answered.
const RETRY_DELAY: Duration = Duration::from_millis(50);

/// The longest a single sync round may take.
const MAX_ROUND: Duration = Duration::from_secs(30);

/// How many documents [`Repo::sync_all`] and [`Repo::fetch_project`] sync at once.
const PARALLEL: usize = 16;

/// What a sync exchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// History items (loose commits and fragments) sent to peers.
    pub sent: usize,
    /// History items received from peers.
    pub received: usize,
    /// Rounds it took to settle.
    pub rounds: usize,
    /// The document's heads once every peer that answered held them all (for [`Repo::sync_doc`];
    /// empty for [`Repo::sync_all`]).
    pub heads: Vec<ChangeHash>,
}

impl SyncReport {
    fn add(&mut self, other: &Self) {
        self.sent += other.sent;
        self.received += other.received;
        self.rounds = self.rounds.max(other.rounds);
    }
}

/// What [`Repo::fetch_project`] brought in.
#[derive(Debug, Clone)]
pub struct ProjectFetch {
    /// The project as fetched.
    pub project: Project,
    /// Every task and board the project lists that the repo now has.
    pub fetched: Vec<DocUrl>,
    /// Those that no peer had (or that did not arrive in time).
    pub missing: Vec<DocUrl>,
}

impl Repo {
    /// Syncs `url` with every connected peer, and returns once each peer that answered holds
    /// every local change and every change it had is stored and applied here.
    ///
    /// Fails with [`Error::NotConnected`] without peers and with [`Error::Timeout`] when the
    /// exchange does not settle in time (which includes a peer whose policy refuses the
    /// document: Subduction does not report that as an error). Opens the document, so it stays
    /// live with peers afterwards.
    pub fn sync_doc(&self, url: DocUrl, timeout: Duration) -> Result<SyncReport, Error> {
        let shared = self.shared.clone();
        self.block_on(async move {
            require_peers(&shared).await?;
            let deadline = Instant::now() + timeout;
            let run = async {
                let open = shared.open(url).await?;
                settle(&shared, &open, deadline).await
            };
            tokio::time::timeout(timeout, run)
                .await
                .map_err(|_| Error::Timeout(timeout))?
        })
    }

    /// [`Repo::sync_doc`] for every stored and open document, at most `timeout` in all.
    pub fn sync_all(&self, timeout: Duration) -> Result<SyncReport, Error> {
        let mut urls = self.list()?;
        urls.extend(lock(&self.shared.docs).keys().copied());
        urls.sort();
        urls.dedup();
        let shared = self.shared.clone();
        self.block_on(async move {
            require_peers(&shared).await?;
            let deadline = Instant::now() + timeout;
            let run = async {
                let results: Vec<Result<SyncReport, Error>> = futures::stream::iter(urls)
                    .map(|url| {
                        let shared = shared.clone();
                        async move {
                            let open = shared.open(url).await?;
                            settle(&shared, &open, deadline).await
                        }
                    })
                    .buffer_unordered(PARALLEL)
                    .collect()
                    .await;
                let mut total = SyncReport::default();
                for result in results {
                    total.add(&result?);
                }
                Ok(total)
            };
            tokio::time::timeout(timeout, run)
                .await
                .map_err(|_| Error::Timeout(timeout))?
        })
    }

    /// Fetches the document `url` from connected peers ([`Repo::sync_doc`]) and returns it;
    /// [`Error::NotFound`] when no peer has it.
    pub fn fetch(&self, url: DocUrl, timeout: Duration) -> Result<AutoCommit, Error> {
        let report = self.sync_doc(url, timeout)?;
        if report.heads.is_empty() {
            return Err(Error::NotFound(url));
        }
        self.load(url)?.ok_or(Error::NotFound(url))
    }

    /// Fetches the project `url` and then every task and board it lists (Subduction syncs
    /// documents by id and does not follow links), all within `timeout`. The project is
    /// followed afterwards ([`Repo::follow_project`]): tasks and boards linked to it later are
    /// fetched as they appear, while connected.
    pub fn fetch_project(&self, url: DocUrl, timeout: Duration) -> Result<ProjectFetch, Error> {
        let started = Instant::now();
        let doc = self.fetch(url, timeout)?;
        let project = Project::load(&doc)?;
        lock(&self.shared.followed).insert(url);

        let links = project_links(&project);
        let remaining = timeout.saturating_sub(started.elapsed());
        let shared = self.shared.clone();
        let results: Vec<(DocUrl, bool)> = self.block_on(async move {
            let deadline = Instant::now() + remaining;
            futures::stream::iter(links)
                .map(|link| {
                    let shared = shared.clone();
                    async move {
                        let run = async {
                            let open = shared.open(link).await?;
                            settle(&shared, &open, deadline).await
                        };
                        let ok = match tokio::time::timeout(remaining, run).await {
                            Ok(Ok(report)) => !report.heads.is_empty(),
                            Ok(Err(e)) => {
                                tracing::warn!(doc = %link, error = %e, "fetching failed");
                                false
                            }
                            Err(_) => false,
                        };
                        (link, ok)
                    }
                })
                .buffer_unordered(PARALLEL)
                .collect()
                .await
        });
        let (mut fetched, mut missing) = (Vec::new(), Vec::new());
        for (link, ok) in results {
            if ok {
                fetched.push(link);
            } else {
                missing.push(link);
            }
        }
        fetched.sort();
        missing.sort();
        Ok(ProjectFetch {
            project,
            fetched,
            missing,
        })
    }
}

async fn require_peers(shared: &Shared) -> Result<(), Error> {
    if shared.node.total_connection_count().await == 0 {
        return Err(Error::NotConnected);
    }
    Ok(())
}

/// Runs sync rounds until every peer that answers provably holds our whole history (after
/// cricket's `settle`).
///
/// Each round a peer sends what we lack (stored and applied before the round ends), asks for
/// what it lacks, and reports its heads as they were before this round's upload. "It asked for
/// nothing" is not proof, because Subduction logs and swallows a failed upload of the requested
/// data; so a round only settles when every local change is reachable from the heads the peer
/// reported, i.e. it already held them all.
async fn settle(
    shared: &Arc<Shared>,
    open: &OpenDoc,
    deadline: Instant,
) -> Result<SyncReport, Error> {
    let url = open.url();
    let sid = sedimentree_id(url);
    let mut report = SyncReport::default();
    loop {
        report.rounds += 1;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::Timeout(Duration::ZERO));
        }
        let round = left.min(MAX_ROUND);
        let per_peer = shared
            .node
            .sync_with_all_peers(
                sid,
                true,
                CallTimeout::TimeoutMillis(round.as_millis() as u64),
            )
            .await
            .map_err(|e| Error::Sync(e.to_string()))?;
        shared.catch_up(open).await?;
        let per_peer = per_peer.into_map();
        if per_peer.is_empty() {
            return Err(Error::NotConnected);
        }
        let (mut answered, mut covered, mut sent) = (false, true, 0);
        for (success, stats, _) in per_peer.into_values() {
            sent += stats.commits_sent + stats.fragments_sent;
            report.received += stats.commits_received + stats.fragments_received;
            if success {
                answered = true;
                let heads: Vec<ChangeHash> = stats
                    .remote_heads
                    .heads
                    .iter()
                    .map(|h| ChangeHash(*h.as_bytes()))
                    .collect();
                // Unknown heads are ignored here, so this errs towards another round, never
                // towards stopping early.
                covered &= open.with_doc(|d| d.get_changes(&heads).is_empty());
            }
        }
        report.sent += sent;
        if answered && covered {
            tracing::debug!(doc = %url, ?report, "sync settled");
            break;
        }
        // Pace retries unless we just uploaded and want the confirming round.
        if sent == 0 {
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }
    report.heads = open.with_doc(|d| d.get_heads());
    Ok(report)
}
