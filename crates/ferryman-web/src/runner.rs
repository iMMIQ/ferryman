//! Background job scheduler, translation runner, and SHA-256 verified output saving.

use super::storage::{ensure_safe_output_parent, file_sha256};
use super::{AppState, JobEntry, JobStatus, MAX_ACTIVE_JOBS};
use anyhow::{Context, Result, bail, ensure};
use ferryman::batch::{BatchOpts, BatchProgress, run_batch_controlled};
use ferryman::{cache::Cache, engine::Engine};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::{sync::watch, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, warn};
use uuid::Uuid;

async fn mutate_emit(
    state: &AppState,
    id: Uuid,
    f: impl FnOnce(&mut JobEntry) -> bool + Send + 'static,
) -> Result<bool> {
    let Some(updated) = state.store.mutate(id, f).await? else {
        return Ok(false);
    };
    state.events.emit_updated(&updated.owner, &updated.record);
    Ok(true)
}

pub(super) async fn job_worker(state: AppState, shutdown: CancellationToken) {
    let mut active = JoinSet::new();
    let mut active_tasks: HashMap<tokio::task::Id, (Uuid, Option<PathBuf>)> = HashMap::new();
    let mut run_seq = 0u64;
    loop {
        let mut claim_backoff = false;
        while !shutdown.is_cancelled() && active.len() < MAX_ACTIVE_JOBS {
            let busy: HashSet<PathBuf> = active_tasks
                .values()
                .filter_map(|(_, p)| p.clone())
                .collect();
            let busy_ids: HashSet<Uuid> = state.running.lock().await.keys().copied().collect();
            let entry = match state.store.claim_next(busy, busy_ids).await {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(err) => {
                    warn!(%err, "claim_next failed; retrying after backoff");
                    claim_backoff = true;
                    break;
                }
            };
            let (id, save_to, cancel) = (
                entry.record.id,
                entry.save_to.clone(),
                CancellationToken::new(),
            );
            run_seq = run_seq.wrapping_add(1);
            let seq = run_seq;
            let expected_run = entry.run_seq;
            {
                let jlock = state.job_lock(id).await;
                let _jguard = jlock.lock().await;
                {
                    let mut running = state.running.lock().await;
                    if running.contains_key(&id) {
                        continue;
                    }
                    running.insert(id, (seq, cancel.clone()));
                }
                let check = state.store.get(entry.owner.clone(), id).await;
                let still_starting = match check {
                    Ok(Some(ref cur)) => {
                        cur.record.status == JobStatus::StartingModel && cur.run_seq == expected_run
                    }
                    Ok(None) => false,
                    Err(err) => {
                        warn!(%id, %err, "failed to verify claimed job; releasing back to queue");
                        let mut running = state.running.lock().await;
                        if running.get(&id).is_some_and(|(s, _)| *s == seq) {
                            running.remove(&id);
                        }
                        let _ = mutate_emit(&state, id, move |e| {
                            if e.run_seq != expected_run
                                || e.record.status != JobStatus::StartingModel
                            {
                                return false;
                            }
                            e.record.status = JobStatus::Queued;
                            true
                        })
                        .await;
                        claim_backoff = true;
                        break;
                    }
                };
                if !still_starting || cancel.is_cancelled() {
                    let mut running = state.running.lock().await;
                    if running.get(&id).is_some_and(|(s, _)| *s == seq) {
                        running.remove(&id);
                    }
                    continue;
                }
                state.events.emit_updated(&entry.owner, &entry.record);
            }
            let st = state.clone();
            let sd = shutdown.clone();
            let task = active.spawn(async move {
                let output = entry.output.clone();
                if let Err(err) = run_job(&st, entry, cancel, sd).await {
                    warn!(%id, %err, "job failed");
                    let avail = tokio::fs::metadata(&output)
                        .await
                        .is_ok_and(|m| m.is_file());
                    let msg = format!("{err:#}");
                    let _ = mutate_emit(&st, id, move |e| {
                        if e.run_seq != expected_run || e.record.status == JobStatus::Queued {
                            return false;
                        }
                        e.record.result_available = avail;
                        if e.record.status != JobStatus::Cancelled {
                            e.record.status = JobStatus::Failed;
                            e.record.error = Some(msg);
                        }
                        true
                    })
                    .await;
                }
                let mut running = st.running.lock().await;
                if running.get(&id).is_some_and(|(s, _)| *s == seq) {
                    running.remove(&id);
                }
            });
            active_tasks.insert(task.id(), (id, save_to));
        }
        if shutdown.is_cancelled() && active.is_empty() {
            break;
        }
        tokio::select! {
            _ = shutdown.cancelled(), if !shutdown.is_cancelled() => {}
            _ = state.notify.notified(), if !shutdown.is_cancelled() => {}
            _ = tokio::time::sleep(Duration::from_secs(1)), if claim_backoff && !shutdown.is_cancelled() => {}
            res = active.join_next_with_id(), if !active.is_empty() => match res {
                Some(Ok((tid, ()))) => { active_tasks.remove(&tid); }
                Some(Err(e)) => {
                    warn!(%e, "job task panicked");
                    if let Some((jid, _)) = active_tasks.remove(&e.id()) {
                        state.running.lock().await.remove(&jid);
                        let _ = mutate_emit(&state, jid, |entry| {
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
                }
                None => {}
            }
        }
    }
}

async fn run_job(
    state: &AppState,
    entry: JobEntry,
    cancel: CancellationToken,
    shutdown: CancellationToken,
) -> Result<()> {
    let id = entry.record.id;
    let expected_run = entry.run_seq;
    let span = tracing::info_span!("job", %id, owner = %entry.owner);
    async move {
        if shutdown.is_cancelled() && !cancel.is_cancelled() {
            return Ok(());
        }
        match state.store.get(entry.owner.clone(), id).await? {
            Some(cur)
                if cur.record.status == JobStatus::StartingModel && cur.run_seq == expected_run => {
            }
            Some(cur) if cur.record.status == JobStatus::Cancelled => {
                state.events.emit_updated(&entry.owner, &cur.record);
                return Ok(());
            }
            _ => return Ok(()),
        }
        let mut target = entry
            .record
            .model
            .clone()
            .context("此任务缺少模型配置，请配置模型 API 后重新提交文档")?;
        let (key, concurrency, translation_client, is_custom) =
            super::models::resolve_execution(state, &entry.owner, &target).await?;
        target.concurrency = concurrency;
        if shutdown.is_cancelled() && !cancel.is_cancelled() {
            return Ok(());
        }
        if !mutate_emit(state, id, move |e| {
            if e.run_seq != expected_run || e.record.status != JobStatus::StartingModel {
                return false;
            }
            e.record.status = JobStatus::Translating;
            true
        })
        .await?
        {
            return Ok(());
        }
        let limit_scope = if is_custom {
            format!("custom:{}", entry.owner)
        } else {
            "discovered".to_string()
        };
        let limit = state
            .request_limits
            .for_scoped_model(&limit_scope, &target, concurrency);
        let cache = entry
            .record
            .settings
            .cache_enabled
            .then(|| {
                Cache::open(Some(
                    state
                        .config
                        .data_dir
                        .join("users")
                        .join(&entry.owner)
                        .join("cache"),
                ))
            })
            .flatten();
        let prompt_char_budget = target.prompt_char_budget();
        let engine = Engine::new(
            translation_client,
            target,
            entry.record.target.clone(),
            cache,
        )
        .with_request_limit(limit)
        .with_api_key(Some(key))
        .with_checkpoint(Cache::open(Some(entry.dir.join("checkpoint"))));

        let run_cancel = cancel.child_token();
        let sd_cancel = run_cancel.clone();
        let sd_wait = shutdown.clone();
        let sd_bridge = tokio::spawn(async move {
            sd_wait.cancelled().await;
            sd_cancel.cancel();
        });

        let (tx, mut rx) = watch::channel(BatchProgress::default());
        let final_rx = tx.subscribe();
        let (ps, po, mut pr) = (state.clone(), entry.owner.clone(), entry.record.clone());
        pr.status = JobStatus::Translating;
        let p_cancel = run_cancel.clone();
        let p_task = tokio::spawn(async move {
            let mut last_db = Instant::now();
            loop {
                tokio::select! {
                    biased;
                    _ = p_cancel.cancelled() => break,
                    res = rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                    }
                }
                tokio::select! {
                    biased;
                    _ = p_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(350)) => {}
                }
                if p_cancel.is_cancelled() {
                    break;
                }
                let p = rx.borrow_and_update().clone();
                (pr.total, pr.completed, pr.translated, pr.failed_segments) =
                    (p.total, p.completed, p.translated, p.failed);
                ps.events.emit_updated(&po, &pr);
                if last_db.elapsed() >= Duration::from_secs(3) {
                    last_db = Instant::now();
                    let _ = ps
                        .store
                        .mutate(id, move |e| {
                            if e.run_seq != expected_run
                                || e.record.status != JobStatus::Translating
                            {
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
                        .await;
                }
            }
        });

        let summary = run_batch_controlled(
            &engine,
            vec![entry.input.clone()],
            BatchOpts {
                mode: entry.record.mode,
                in_place: false,
                output: Some(entry.output.clone()),
                batch_size: entry.record.settings.batch_size,
                context: entry.record.settings.context_segments,
                limit: None,
                prompt_char_budget,
            },
            run_cancel,
            Arc::new(move |p| {
                tx.send_replace(p);
            }),
        )
        .await;
        sd_bridge.abort();
        let _ = p_task.await;
        let last_progress = final_rx.borrow().clone();

        if shutdown.is_cancelled() && !cancel.is_cancelled() {
            let _ = state
                .store
                .mutate(id, move |e| {
                    if e.run_seq != expected_run || e.record.status != JobStatus::Translating {
                        return false;
                    }
                    if last_progress.total > 0 {
                        (
                            e.record.total,
                            e.record.completed,
                            e.record.translated,
                            e.record.failed_segments,
                        ) = (
                            last_progress.total,
                            last_progress.completed,
                            last_progress.translated,
                            last_progress.failed,
                        );
                    }
                    true
                })
                .await;
            return Ok(());
        }

        if cancel.is_cancelled() || summary.cancelled {
            let avail = tokio::fs::metadata(&entry.output)
                .await
                .is_ok_and(|m| m.is_file());
            mutate_emit(state, id, move |e| {
                if e.run_seq != expected_run || e.record.status == JobStatus::Queued {
                    return false;
                }
                e.record.status = JobStatus::Cancelled;
                e.record.result_available = avail;
                if last_progress.total > 0 {
                    (
                        e.record.total,
                        e.record.completed,
                        e.record.translated,
                        e.record.failed_segments,
                    ) = (
                        last_progress.total,
                        last_progress.completed,
                        last_progress.translated,
                        last_progress.failed,
                    );
                }
                true
            })
            .await?;
            return Ok(());
        }
        if !summary.failed_files.is_empty() {
            if last_progress.total > 0 {
                let _ = state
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
                        ) = (
                            last_progress.total,
                            last_progress.completed,
                            last_progress.translated,
                            last_progress.failed,
                        );
                        true
                    })
                    .await;
            }
            bail!("{}", summary.failed_files[0].1);
        }
        if !mutate_emit(state, id, move |e| {
            if e.run_seq != expected_run || e.record.status != JobStatus::Translating {
                return false;
            }
            e.record.status = JobStatus::Writing;
            e.record.total = summary.translated + summary.failed;
            e.record.completed = e.record.total;
            e.record.translated = summary.translated;
            e.record.failed_segments = summary.failed;
            true
        })
        .await?
        {
            return Ok(());
        }
        if entry.save_to.is_some() {
            save_job_result(&entry).await?;
        }
        mutate_emit(state, id, move |e| {
            if e.run_seq != expected_run || e.record.status != JobStatus::Writing {
                return false;
            }
            e.retry_base_hash = None;
            e.record.status = JobStatus::Completed;
            e.record.total = summary.translated + summary.failed;
            e.record.completed = e.record.total;
            e.record.translated = summary.translated;
            e.record.failed_segments = summary.failed;
            e.record.error = None;
            e.record.result_available = true;
            true
        })
        .await?;
        Ok(())
    }
    .instrument(span)
    .await
}

pub(crate) async fn save_job_result(entry: &JobEntry) -> Result<()> {
    let (Some(target), Some(root)) = (&entry.save_to, &entry.save_root) else {
        return Ok(());
    };
    let parent = ensure_safe_output_parent(root, target).await?;
    let target = parent.join(target.file_name().context("output path has no filename")?);
    let out_hash = file_sha256(&entry.output).await?;
    let retry_hash = entry.retry_base_hash.as_deref();
    let overwrite = entry.overwrite || retry_hash.is_some();

    #[cfg(unix)]
    let mut existing_perms: Option<std::fs::Permissions> = None;
    match tokio::fs::symlink_metadata(&target).await {
        Ok(m) if m.is_file() && !m.file_type().is_symlink() => {
            #[cfg(unix)]
            {
                existing_perms = Some(m.permissions());
            }
            let cur = file_sha256(&target).await?;
            if cur == out_hash {
                return Ok(());
            }
            if let Some(base) = retry_hash {
                ensure!(
                    cur == base,
                    "保存位置在补译期间被修改，结果已保留在任务内，请下载后另存"
                );
            } else if !entry.overwrite {
                bail!("output file already exists");
            }
        }
        Ok(_) => bail!("output target is not a regular file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !overwrite => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("overwrite target no longer exists")
        }
        Err(e) => return Err(e.into()),
    }

    let tmp = tokio::task::spawn_blocking(move || {
        let mut b = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            b.permissions(std::fs::Permissions::from_mode(0o666));
        }
        b.tempfile_in(parent)
    })
    .await??;
    let (file, tmp_path) = tmp.into_parts();
    let mut dst = tokio::fs::File::from_std(file);
    tokio::io::copy(&mut tokio::fs::File::open(&entry.output).await?, &mut dst).await?;
    dst.sync_all().await?;
    drop(dst);
    if let Some(base) = retry_hash {
        ensure!(
            file_sha256(&target).await? == base,
            "保存位置在补译期间被修改，结果已保留在任务内，请下载后另存"
        );
    }
    let src_output = entry.output.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        if overwrite {
            #[cfg(unix)]
            if let Some(perms) = existing_perms {
                std::fs::set_permissions(&tmp_path, perms)
                    .with_context(|| format!("restore permissions on {}", target.display()))?;
            }
            tmp_path.persist(&target).map_err(|e| e.error)?;
            return Ok(());
        }
        match tmp_path.persist_noclobber(&target) {
            Ok(()) => Ok(()),
            Err(pe)
                if matches!(
                    pe.error.kind(),
                    std::io::ErrorKind::Unsupported
                        | std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                {
                    Ok(mut dst) => {
                        let mut src = std::fs::File::open(&src_output)?;
                        if let Err(err) =
                            std::io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all())
                        {
                            let _ = std::fs::remove_file(&target);
                            return Err(err.into());
                        }
                        drop(pe.path);
                        Ok(())
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        bail!("output file already exists");
                    }
                    Err(err) => Err(err.into()),
                }
            }
            Err(pe) => Err(pe.error.into()),
        }
    })
    .await??;
    Ok(())
}
