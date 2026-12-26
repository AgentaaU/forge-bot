//! Serialize host sampling across the scheduler and adapter retries.
use crate::load::{self, Decision, Readings};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex;
use tokio::time::Instant;

pub(super) struct Gate {
    sampler: Arc<dyn Fn() -> Readings + Send + Sync>,
    last: Mutex<Option<(Decision, Instant)>>,
    holds: AtomicUsize,
}

impl Gate {
    pub(super) fn new(sampler: impl Fn() -> Readings + Send + Sync + 'static) -> Self {
        Self {
            sampler: Arc::new(sampler),
            last: Mutex::new(None),
            holds: AtomicUsize::new(0),
        }
    }

    /// A clear sample after a hold cannot validate an earlier forge read.
    pub(super) fn holds(&self) -> usize {
        self.holds.load(Ordering::Relaxed)
    }

    /// A checkout or a slow follow-up can outlive the dispatch sample.
    /// If another check is in progress, wait for its decision too.
    pub(super) fn recently_clear(&self) -> bool {
        self.last.try_lock().is_ok_and(
            |last| matches!(*last, Some((Decision::Dispatch, at)) if at.elapsed() < load::RETRY),
        )
    }

    /// Callers already waiting for a sample share its result. A later batch
    /// needs a fresh reading, but a hold always lasts the full retry interval.
    pub(super) async fn wait(&self) {
        let requested = Instant::now();
        let mut last = self.last.lock().await;
        loop {
            match *last {
                Some((Decision::Dispatch, at)) if at >= requested && at.elapsed() < load::RETRY => {
                    return;
                }
                Some((Decision::Hold, at)) => tokio::time::sleep_until(at + load::RETRY).await,
                _ => {}
            }
            let sample = self.sampler.clone();
            let (readings, at) = tokio::task::spawn_blocking(move || (sample(), Instant::now()))
                .await
                .unwrap_or_else(|_| (Readings::default(), Instant::now()));
            if at.elapsed() >= load::RETRY {
                continue;
            }
            let report = readings.evaluate();
            if !report.warnings.is_empty() {
                tracing::warn!(warnings = ?report.warnings, "missing or invalid host load readings");
            }
            let clear = report.decision == Decision::Dispatch;
            *last = Some((report.decision, at));
            if clear {
                return;
            }
            self.holds.fetch_add(1, Ordering::Relaxed);
            tracing::info!(reasons = ?report.reasons, "waiting for host capacity");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_pressure_invalidates_the_checkout_sample() {
        let count = AtomicUsize::new(0);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(Gate::new(move || {
            let n = count.fetch_add(1, Ordering::SeqCst);
            tx.send(n).unwrap();
            Readings {
                cpu_busy: Some(if n == 1 { 99. } else { 5. }),
                ..Default::default()
            }
        }));
        gate.wait().await;
        assert_eq!(rx.recv().await, Some(0));
        assert!(gate.recently_clear());
        let check = gate.clone();
        let task = tokio::spawn(async move { check.wait().await });
        assert_eq!(rx.recv().await, Some(1));
        assert!(!gate.recently_clear());
        tokio::time::pause();
        tokio::time::timeout(load::RETRY * 3, gate.wait())
            .await
            .unwrap();
        task.await.unwrap();
        assert_eq!(rx.recv().await, Some(2));
        assert!(rx.try_recv().is_err());
        assert!(gate.recently_clear());
        tokio::time::advance(load::RETRY).await;
        assert!(!gate.recently_clear());
    }
}
