//! What Subduction asks of its runtime: a spawner and a timer on tokio (after speedrun's
//! doc-sync).

use std::time::Duration;

use future_form::Sendable;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::{AbortHandle, Abortable};
use subduction_core::spawn::Spawn;
use subduction_core::timeout::{TimedOut, Timeout};

/// Spawns on the tokio runtime the caller is in: the repo's own, since every call into
/// Subduction is made from it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TokioSpawn;

impl Spawn<Sendable> for TokioSpawn {
    fn spawn(&self, fut: BoxFuture<'static, ()>) -> AbortHandle {
        let (handle, reg) = AbortHandle::new_pair();
        tokio::spawn(async move {
            let _ = Abortable::new(fut, reg).await;
        });
        handle
    }
}

/// A deadline on tokio's clock.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TokioTimeout;

impl Timeout<Sendable> for TokioTimeout {
    fn timeout<'a, T: 'a>(
        &'a self,
        dur: Duration,
        fut: BoxFuture<'a, T>,
    ) -> BoxFuture<'a, Result<T, TimedOut>> {
        async move { tokio::time::timeout(dur, fut).await.map_err(|_| TimedOut) }.boxed()
    }
}
