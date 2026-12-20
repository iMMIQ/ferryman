//! Single-boundary coordinator for job lifecycle, concurrency locks, worker claims, and SSE events.

use super::events::JobEventHub;
use super::jobs::JobPhase;
use super::store::{
    CancelOutcome, InsertBatchError, JobCursor, JobPage, JobStore, RetryJobOutcome,
};
use super::{JOB_SWEEP_BATCH, JobEntry, JobRecord, JobStatus, now_epoch_seconds};
use anyhow::Result;
use ferryman::batch::BatchProgress;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

type RunningMap = HashMap<Uuid, (u64, CancellationToken)>;
type JobLockMap = HashMap<Uuid, Arc<Mutex<()>>>;

pub(crate) enum RetryError {
    NotFound,
    Running,
    NotRetryable,
    AtLimit,
    Conflict(anyhow::Error),
    Internal(anyhow::Error),
}

pub(crate) enum DeleteOutcome {
    Deleted,
    NotFound,
    Running,
    NotTerminal,
    Conflict,
}

pub(crate) struct ClaimedJob {
    pub(crate) entry: JobEntry,
    pub(crate) cancel: CancellationToken,
    pub(crate) seq: u64,
    pub(crate) expected_run: u64,
}

#[derive(Clone)]
pub(crate) struct JobCoordinator {
    store: JobStore,
    running: Arc<Mutex<RunningMap>>,
    job_locks: Arc<Mutex<JobLockMap>>,
    notify: Arc<Notify>,
    events: JobEventHub,
    next_seq: Arc<AtomicU64>,
}

impl JobCoordinator {
    pub(crate) fn new(store: JobStore) -> Self {
        Self {
            store,
            running: Arc::default(),
            job_locks: Arc::default(),
            notify: Arc::new(Notify::new()),
            events: JobEventHub::default(),
            next_seq: Arc::new(AtomicU64::new(0)),
        }
    }

    async fn job_lock(&self, id: Uuid) -> Arc<Mutex<()>> {
        let mut locks = self.job_locks.lock().await;
        if locks.len() >= 256 {
            locks.retain(|_, v| Arc::strong_count(v) > 1);
        }
        locks.entry(id).or_default().clone()
    }

    pub(crate) fn events(&self) -> &JobEventHub {
        &self.events
    }

    pub(crate) fn wake_one(&self) {
        self.notify.notify_one();
    }

    pub(crate) fn wake_all(&self) {
        self.notify.notify_waiters();
    }

    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }

    pub(crate) async fn recover_nonterminal(&self) -> Result<usize> {
        self.store.recover_nonterminal().await
    }

    pub(crate) async fn list_page(
        &self,
        owner: String,
        phase: Option<JobPhase>,
        query: Option<String>,
        cursor: Option<JobCursor>,
        limit: usize,
    ) -> Result<JobPage> {
        self.store
            .list_page(owner, phase, query, cursor, limit)
            .await
    }

    pub(crate) async fn list_active(&self, owner: String) -> Result<Vec<JobRecord>> {
        self.store.list_active(owner).await
    }

    pub(crate) async fn count_active(&self, owner: String) -> Result<usize> {
        self.store.count_active(owner).await
    }

    pub(crate) async fn get(&self, owner: String, id: Uuid) -> Result<Option<JobEntry>> {
        self.store.get(owner, id).await
    }

    pub(crate) async fn submission(
        &self,
        owner: String,
        id: Uuid,
        payload: String,
    ) -> Result<Option<String>> {
        self.store.submission(owner, id, payload).await
    }

    pub(crate) async fn enqueue_batch(
        &self,
        owner: &str,
        entries: Vec<JobEntry>,
        limit: usize,
        receipt: Option<(String, Uuid, String, String)>,
    ) -> std::result::Result<(), InsertBatchError> {
        self.store
            .insert_batch(entries.clone(), limit, receipt)
            .await?;
        if entries.len() > 64 {
            self.events.emit_resync(owner);
        } else {
            for e in &entries {
                self.events.emit_updated(&e.owner, &e.record);
            }
        }
        // Always store a wakeup permit via `wake_one()` so a single job_worker
        // between `claim_next()` and `notified().await` never misses a batch enqueue.
        self.wake_one();
        Ok(())
    }

    pub(crate) async fn cancel(&self, owner: String, id: Uuid) -> Result<CancelOutcome> {
        let jlock = self.job_lock(id).await;
        let _jguard = jlock.lock().await;
        let outcome = self.store.cancel(owner.clone(), id).await?;
        if let CancelOutcome::Done(ref job) = outcome {
            if let Some((_, tok)) = self.running.lock().await.get(&id) {
                tok.cancel();
            }
            self.events.emit_updated(&owner, job);
        }
        Ok(outcome)
    }

    pub(crate) async fn retry<F, Fut>(
        &self,
        owner: String,
        id: Uuid,
        limit: usize,
        compute_hash: F,
    ) -> std::result::Result<JobRecord, RetryError>
    where
        F: FnOnce(JobEntry) -> Fut,
        Fut: Future<Output = Result<Option<String>>>,
    {
        let existing = {
            let jlock = self.job_lock(id).await;
            let _jguard = jlock.lock().await;
            if self.running.lock().await.contains_key(&id) {
                return Err(RetryError::Running);
            }
            let existing = self
                .store
                .get(owner.clone(), id)
                .await
                .map_err(RetryError::Internal)?
                .ok_or(RetryError::NotFound)?;
            let retryable = matches!(
                existing.record.status,
                JobStatus::Failed | JobStatus::Cancelled
            ) || (existing.record.status == JobStatus::Completed
                && existing.record.failed_segments > 0);
            if !retryable {
                return Err(RetryError::NotRetryable);
            }
            existing
        };

        let expected_run_seq = existing.run_seq;
        let hash = compute_hash(existing).await.map_err(RetryError::Conflict)?;

        let jlock = self.job_lock(id).await;
        let _jguard = jlock.lock().await;
        if self.running.lock().await.contains_key(&id) {
            return Err(RetryError::Running);
        }
        match self
            .store
            .retry_incomplete(owner, id, limit, expected_run_seq, hash)
            .await
            .map_err(RetryError::Internal)?
        {
            RetryJobOutcome::Retried(e) => {
                self.events.emit_updated(&e.owner, &e.record);
                self.wake_one();
                Ok(e.record)
            }
            RetryJobOutcome::NotFound => Err(RetryError::NotFound),
            RetryJobOutcome::NotRetryable => Err(RetryError::NotRetryable),
            RetryJobOutcome::AtLimit => Err(RetryError::AtLimit),
        }
    }

    pub(crate) async fn delete(&self, owner: String, id: Uuid) -> Result<DeleteOutcome> {
        let jlock = self.job_lock(id).await;
        let _jguard = jlock.lock().await;
        if self.running.lock().await.contains_key(&id) {
            return Ok(DeleteOutcome::Running);
        }
        let Some(e) = self.store.get(owner.clone(), id).await? else {
            return Ok(DeleteOutcome::NotFound);
        };
        if !e.record.status.is_terminal() {
            return Ok(DeleteOutcome::NotTerminal);
        }
        if !self.store.delete_terminal(owner.clone(), id).await? {
            return Ok(DeleteOutcome::Conflict);
        }
        if let Err(err) = tokio::fs::remove_dir_all(&e.dir).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!(%id, %err, "remove deleted job dir");
        }
        self.events.emit_deleted(&owner, id);
        Ok(DeleteOutcome::Deleted)
    }

    /// Claim the next eligible queued job, register it in `running`, verify its DB state under
    /// the per-job lock, and emit the `StartingModel` transition.
    pub(crate) async fn claim_next(
        &self,
        busy_paths: HashSet<PathBuf>,
    ) -> Result<Option<ClaimedJob>> {
        loop {
            let busy_ids: HashSet<Uuid> = self.running.lock().await.keys().copied().collect();
            let Some(entry) = self.store.claim_next(busy_paths.clone(), busy_ids).await? else {
                return Ok(None);
            };
            let id = entry.record.id;
            let expected_run = entry.run_seq;
            let cancel = CancellationToken::new();
            let seq = self
                .next_seq
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);

            let jlock = self.job_lock(id).await;
            let _jguard = jlock.lock().await;
            {
                let mut running = self.running.lock().await;
                if running.contains_key(&id) {
                    continue;
                }
                running.insert(id, (seq, cancel.clone()));
            }
            let check = self.store.get(entry.owner.clone(), id).await;
            let still_starting = match check {
                Ok(Some(ref cur)) => {
                    cur.record.status == JobStatus::StartingModel && cur.run_seq == expected_run
                }
                Ok(None) => false,
                Err(err) => {
                    self.release_run(id, seq).await;
                    let _ = self
                        .mutate_emit(id, move |e| {
                            if e.run_seq != expected_run
                                || e.record.status != JobStatus::StartingModel
                            {
                                return false;
                            }
                            e.record.status = JobStatus::Queued;
                            true
                        })
                        .await;
                    return Err(err);
                }
            };
            if !still_starting || cancel.is_cancelled() {
                self.release_run(id, seq).await;
                continue;
            }
            self.events.emit_updated(&entry.owner, &entry.record);
            return Ok(Some(ClaimedJob {
                entry,
                cancel,
                seq,
                expected_run,
            }));
        }
    }

    pub(crate) async fn release_run(&self, id: Uuid, seq: u64) {
        let mut running = self.running.lock().await;
        if running.get(&id).is_some_and(|(s, _)| *s == seq) {
            running.remove(&id);
        }
    }

    async fn mutate_emit(
        &self,
        id: Uuid,
        f: impl FnOnce(&mut JobEntry) -> bool + Send + 'static,
    ) -> Result<bool> {
        let Some(updated) = self.store.mutate(id, f).await? else {
            return Ok(false);
        };
        self.events.emit_updated(&updated.owner, &updated.record);
        Ok(true)
    }

    pub(crate) async fn verify_starting(&self, claim: &ClaimedJob) -> Result<bool> {
        match self
            .store
            .get(claim.entry.owner.clone(), claim.entry.record.id)
            .await?
        {
            Some(cur)
                if cur.record.status == JobStatus::StartingModel
                    && cur.run_seq == claim.expected_run =>
            {
                Ok(true)
            }
            Some(cur) if cur.record.status == JobStatus::Cancelled => {
                self.events.emit_updated(&claim.entry.owner, &cur.record);
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    pub(crate) async fn transition_translating(&self, claim: &ClaimedJob) -> Result<bool> {
        let id = claim.entry.record.id;
        let expected_run = claim.expected_run;
        let jlock = self.job_lock(id).await;
        let _jguard = jlock.lock().await;
        self.mutate_emit(id, move |e| {
            if e.run_seq != expected_run || e.record.status != JobStatus::StartingModel {
                return false;
            }
            e.record.status = JobStatus::Translating;
            true
        })
        .await
    }

    pub(crate) fn emit_live_progress(&self, owner: &str, snapshot: &JobRecord) {
        self.events.emit_updated(owner, snapshot);
    }

    pub(crate) async fn persist_progress(
        &self,
        claim: &ClaimedJob,
        p: BatchProgress,
    ) -> Result<bool> {
        let id = claim.entry.record.id;
        let expected_run = claim.expected_run;
        Ok(self
            .store
            .mutate(id, move |e| {
                if e.run_seq != expected_run || e.record.status != JobStatus::Translating {
                    return false;
                }
                (
                    e.record.total,
                    e.record.completed,
                    e.record.translated,
                    e.record.failed_segments,
                ) = (p.total, p.completed, p.translated, p.failed);
                true
            })
            .await?
            .is_some())
    }

    pub(crate) async fn transition_cancelled(
        &self,
        claim: &ClaimedJob,
        p: BatchProgress,
        result_available: bool,
    ) -> Result<bool> {
        let id = claim.entry.record.id;
        let expected_run = claim.expected_run;
        let jlock = self.job_lock(id).await;
        let _jguard = jlock.lock().await;
        self.mutate_emit(id, move |e| {
            if e.run_seq != expected_run || e.record.status == JobStatus::Queued {
                return false;
            }
            e.record.status = JobStatus::Cancelled;
            e.record.result_available = result_available;
            if p.total > 0 {
                (
                    e.record.total,
                    e.record.completed,
                    e.record.translated,
                    e.record.failed_segments,
                ) = (p.total, p.completed, p.translated, p.failed);
            }
            true
        })
        .await
    }

    pub(crate) async fn transition_writing(
        &self,
        claim: &ClaimedJob,
        translated: usize,
        failed: usize,
    ) -> Result<bool> {
        let id = claim.entry.record.id;
        let expected_run = claim.expected_run;
        let jlock = self.job_lock(id).await;
        let _jguard = jlock.lock().await;
        self.mutate_emit(id, move |e| {
            if e.run_seq != expected_run || e.record.status != JobStatus::Translating {
                return false;
            }
            e.record.status = JobStatus::Writing;
            e.record.total = translated + failed;
            e.record.completed = e.record.total;
            e.record.translated = translated;
            e.record.failed_segments = failed;
            true
        })
        .await
    }

    pub(crate) async fn transition_completed(
        &self,
        claim: &ClaimedJob,
        translated: usize,
        failed: usize,
    ) -> Result<bool> {
        let id = claim.entry.record.id;
        let expected_run = claim.expected_run;
        let jlock = self.job_lock(id).await;
        let _jguard = jlock.lock().await;
        self.mutate_emit(id, move |e| {
            if e.run_seq != expected_run || e.record.status != JobStatus::Writing {
                return false;
            }
            e.retry_base_hash = None;
            e.record.status = JobStatus::Completed;
            e.record.total = translated + failed;
            e.record.completed = e.record.total;
            e.record.translated = translated;
            e.record.failed_segments = failed;
            e.record.error = None;
            e.record.result_available = true;
            true
        })
        .await
    }

    pub(crate) async fn transition_failed(
        &self,
        id: Uuid,
        expected_run: u64,
        msg: String,
        result_available: bool,
    ) -> Result<bool> {
        let jlock = self.job_lock(id).await;
        let _jguard = jlock.lock().await;
        self.mutate_emit(id, move |e| {
            if e.run_seq != expected_run || e.record.status == JobStatus::Queued {
                return false;
            }
            e.record.result_available = result_available;
            if e.record.status != JobStatus::Cancelled {
                e.record.status = JobStatus::Failed;
                e.record.error = Some(msg);
            }
            true
        })
        .await
    }

    pub(crate) async fn handle_worker_panic(&self, id: Uuid, seq: u64) {
        let jlock = self.job_lock(id).await;
        let _jguard = jlock.lock().await;
        self.release_run(id, seq).await;
        let _ = self
            .mutate_emit(id, |entry| {
                if !entry.record.status.is_terminal() {
                    entry.record.status = JobStatus::Failed;
                    entry.record.error = Some("internal job worker error".into());
                    true
                } else {
                    false
                }
            })
            .await;
    }

    pub(crate) async fn sweep_terminal_jobs(&self, retention: Duration) {
        let cutoff = now_epoch_seconds().saturating_sub(retention.as_secs());
        let mut swept = 0usize;
        loop {
            let expired = match self.store.expired_terminal(cutoff, JOB_SWEEP_BATCH).await {
                Ok(v) if !v.is_empty() => v,
                Ok(_) => break,
                Err(e) => {
                    error!(%e, "list expired terminal jobs");
                    return;
                }
            };
            let (n, mut removed) = (expired.len(), 0usize);
            for cand in expired {
                let jlock = self.job_lock(cand.record.id).await;
                let _jguard = jlock.lock().await;
                if self.running.lock().await.contains_key(&cand.record.id) {
                    continue;
                }
                let deleted = match self
                    .store
                    .delete_expired_terminal(cand.owner.clone(), cand.record.id, cutoff)
                    .await
                {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(id = %cand.record.id, %err, "delete expired terminal job");
                        continue;
                    }
                };
                if !deleted {
                    continue;
                }
                if let Err(err) = tokio::fs::remove_dir_all(&cand.dir).await
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    warn!(id = %cand.record.id, %err, "remove expired job dir");
                }
                self.events.emit_deleted(&cand.owner, cand.record.id);
                removed += 1;
            }
            swept += removed;
            if removed == 0 || n < JOB_SWEEP_BATCH {
                break;
            }
        }
        if swept > 0 {
            info!(jobs = swept, "swept expired terminal jobs");
        }
        self.sweep_expired_submissions(retention).await;
    }

    pub(crate) async fn sweep_expired_submissions(&self, retention: Duration) {
        let cutoff = now_epoch_seconds().saturating_sub(retention.as_secs());
        if let Some(n) = self
            .store
            .delete_expired_submissions(cutoff)
            .await
            .ok()
            .filter(|&n| n > 0)
        {
            info!(submissions = n, "swept expired submission receipts");
        }
    }
}
