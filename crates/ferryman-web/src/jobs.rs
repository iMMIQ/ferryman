//! Job upload, mounted selection preview/create, pagination, cancel, retry, download, and delete.

use super::storage::{
    SaveStrategy, StorageKind, file_sha256, path_for_api, resolve_storage_path,
    verify_safe_existing_parent,
};
use super::store::{CancelOutcome, InsertBatchError, JobCursor, RetryJobOutcome};
use super::{
    AppError, AppResult, AppState, DEFAULT_JOB_PAGE_SIZE, JobEntry, JobRecord, JobStatus,
    MAX_DIRECTORY_DEPTH, MAX_DIRECTORY_FILES, MAX_DIRECTORY_VISITS, MAX_JOB_PAGE_SIZE,
    MAX_MULTIPART_FIELDS, MAX_TEXT_FIELD_BYTES, MAX_UPLOAD_BYTES, MAX_USER_NONTERMINAL_JOBS,
    UserIdentity, now_epoch_seconds,
};
use anyhow::{Context, Result, bail, ensure};
use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferryman::batch::{is_generated_output, suffixed_output_path};
use ferryman::format::{Format, OutputMode};
use ferryman::model_api::{ModelTarget, TranslationSettings};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;
use tracing::warn;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct SourceSelection {
    storage: StorageKind,
    path: String,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct CreateDirectoryJobsRequest {
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    request_id: Option<Uuid>,
    #[serde(default)]
    #[cfg_attr(
        feature = "ts-export",
        ts(as = "Option<Vec<SourceSelection>>", optional)
    )]
    sources: Vec<SourceSelection>,
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<SaveStrategy>", optional))]
    save_strategy: SaveStrategy,
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    save_storage: Option<StorageKind>,
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    save_path: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    model_id: Option<String>,
    target: String,
    mode: OutputMode,
    #[serde(default)]
    #[cfg_attr(
        feature = "ts-export",
        ts(as = "Option<TranslationSettings>", optional)
    )]
    settings: TranslationSettings,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct DirectoryJobsResponse {
    jobs: Vec<JobRecord>,
    skipped_existing: usize,
    skipped_incompatible: usize,
    skipped_unsupported: usize,
    skipped_generated: usize,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct PreviewFile {
    source_path: String,
    source_storage: StorageKind,
    save_path: String,
    save_storage: StorageKind,
    overwrite: bool,
    skip_reason: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct SelectionPreview {
    files: Vec<PreviewFile>,
    eligible_count: usize,
    skipped_existing: usize,
    skipped_incompatible: usize,
    skipped_unsupported: usize,
    skipped_generated: usize,
}

#[derive(Deserialize)]
pub(super) struct JobListQuery {
    cursor: Option<String>,
    limit: Option<usize>,
    phase: Option<JobPhase>,
    q: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobPhase {
    Queued,
    InProgress,
    Completed,
    Failed,
    Partial,
    Cancelled,
}
impl JobPhase {
    pub(crate) fn sql_filter(self) -> &'static str {
        match self {
            Self::Queued => " AND status='queued'",
            Self::InProgress => " AND status IN ('starting_model','translating','writing')",
            Self::Completed => " AND status='completed' AND failed_segments=0",
            Self::Partial => " AND status='completed' AND failed_segments>0",
            Self::Cancelled => " AND status='cancelled'",
            Self::Failed => " AND status='failed'",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct JobPhaseCounts {
    pub(crate) all: usize,
    pub(crate) queued: usize,
    pub(crate) in_progress: usize,
    pub(crate) completed: usize,
    pub(crate) partial: usize,
    pub(crate) cancelled: usize,
    pub(crate) failed: usize,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct JobListResponse {
    jobs: Vec<JobRecord>,
    next_cursor: Option<String>,
    total: usize,
    counts: JobPhaseCounts,
}
#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct ActiveJobsResponse {
    jobs: Vec<JobRecord>,
}

struct DirsGuard(Vec<PathBuf>);
impl DirsGuard {
    fn commit(mut self) {
        self.0.clear();
    }
}
impl Drop for DirsGuard {
    fn drop(&mut self) {
        for d in self.0.drain(..) {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn job_dir(s: &AppState, owner: &str, id: Uuid) -> PathBuf {
    s.config
        .data_dir
        .join("users")
        .join(owner)
        .join("jobs")
        .join(id.to_string())
}
fn file_ext(p: &FsPath) -> String {
    p.extension()
        .and_then(|v| v.to_str())
        .unwrap_or("bin")
        .to_ascii_lowercase()
}
fn json_created(body: String) -> Response {
    (
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}
fn map_insert_err(e: InsertBatchError) -> AppError {
    match e {
        InsertBatchError::AtLimit => AppError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many queued or active jobs",
        ),
        InsertBatchError::Other(err) => err.into(),
    }
}

async fn copy_regular_file_checked(src: &FsPath, dst: &FsPath) -> Result<()> {
    let sm = tokio::fs::symlink_metadata(src)
        .await
        .with_context(|| format!("stat {}", src.display()))?;
    ensure!(
        sm.is_file() && !sm.file_type().is_symlink(),
        "source path is not a regular file"
    );
    ensure!(
        sm.len() <= MAX_UPLOAD_BYTES,
        "source file exceeds {MAX_UPLOAD_BYTES} bytes"
    );
    let src_file = tokio::fs::File::open(src)
        .await
        .with_context(|| format!("open {}", src.display()))?;
    let fm = src_file.metadata().await?;
    ensure!(fm.is_file(), "source path is not a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            fm.dev() == sm.dev() && fm.ino() == sm.ino(),
            "source file changed concurrently"
        );
    }
    let mut dst_file = tokio::fs::File::create(dst)
        .await
        .with_context(|| format!("create {}", dst.display()))?;
    let mut limited = src_file.take(MAX_UPLOAD_BYTES + 1);
    let copied = tokio::io::copy(&mut limited, &mut dst_file).await?;
    ensure!(
        copied <= MAX_UPLOAD_BYTES,
        "source file exceeds {MAX_UPLOAD_BYTES} bytes"
    );
    dst_file.flush().await?;
    Ok(())
}

async fn opt_model(
    s: &AppState,
    owner: &str,
    mid: Option<&str>,
) -> std::result::Result<Option<ModelTarget>, AppError> {
    match mid.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => Ok(Some(
            super::models::selected(s, owner, m)
                .await
                .map_err(AppError::bad)?,
        )),
        None => Ok(None),
    }
}

async fn require_model(
    s: &AppState,
    owner: &str,
    mid: Option<&str>,
) -> std::result::Result<ModelTarget, AppError> {
    let mid = mid
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| AppError::bad("请选择模型"))?;
    super::models::selected(s, owner, mid)
        .await
        .map_err(AppError::bad)
}

pub(super) async fn list_jobs(
    State(s): State<AppState>,
    id: UserIdentity,
    Query(q): Query<JobListQuery>,
) -> AppResult {
    let cursor = q
        .cursor
        .as_deref()
        .map(|v| -> Result<JobCursor> {
            let (ts, u) = v.split_once(':').context("invalid job cursor")?;
            Ok(JobCursor {
                created_at: ts.parse()?,
                id: Uuid::parse_str(u)?,
            })
        })
        .transpose()
        .map_err(AppError::bad)?;
    let lim = q
        .limit
        .unwrap_or(DEFAULT_JOB_PAGE_SIZE)
        .clamp(1, MAX_JOB_PAGE_SIZE);
    let query = q.q.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let page = s
        .store
        .list_page(id.owner, q.phase, query, cursor, lim)
        .await?;
    let next_cursor = page
        .next_cursor
        .map(|c| format!("{}:{}", c.created_at, c.id));
    Ok(Json(JobListResponse {
        jobs: page.jobs,
        next_cursor,
        total: page.total,
        counts: page.counts,
    })
    .into_response())
}

pub(super) async fn list_active_jobs(State(s): State<AppState>, id: UserIdentity) -> AppResult {
    Ok(Json(ActiveJobsResponse {
        jobs: s.store.list_active(id.owner).await?,
    })
    .into_response())
}

pub(super) async fn create_job(
    State(s): State<AppState>,
    id: UserIdentity,
    mut mp: Multipart,
) -> AppResult {
    if s.store.count_active(id.owner.clone()).await? >= MAX_USER_NONTERMINAL_JOBS {
        return Err(AppError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many queued or active jobs",
        ));
    }
    let jid = Uuid::new_v4();
    let dir = job_dir(&s, &id.owner, jid);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(AppError::internal)?;
    let guard = DirsGuard(vec![dir.clone()]);
    let upload = dir.join(".upload.tmp");

    let (mut filename, mut model_id, mut save_dir, mut save_st) = (None, None, None, None);
    let (mut target, mut mode, mut settings) = (
        "中文".to_string(),
        OutputMode::Bilingual,
        TranslationSettings::default(),
    );
    let mut fields = 0usize;
    while let Some(mut f) = mp.next_field().await.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            AppError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("upload exceeds {MAX_UPLOAD_BYTES} bytes"),
            )
        } else {
            AppError::bad(format!("malformed multipart body: {e}"))
        }
    })? {
        fields += 1;
        if fields > MAX_MULTIPART_FIELDS {
            return Err(AppError::bad("too many multipart fields"));
        }
        match f.name().unwrap_or_default() {
            "file" if filename.is_none() => {
                let orig = f.file_name().unwrap_or("document").to_string();
                if orig.len() > 1024 {
                    return Err(AppError::bad("filename is too long"));
                }
                if Format::from_path(FsPath::new(&orig)).is_err() {
                    return Err(AppError::bad("unsupported document format"));
                }
                let mut out = tokio::fs::File::create(&upload)
                    .await
                    .map_err(AppError::internal)?;
                let mut written = 0u64;
                while let Some(c) = f.chunk().await.map_err(|e| {
                    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                        AppError::new(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!("upload exceeds {MAX_UPLOAD_BYTES} bytes"),
                        )
                    } else {
                        AppError::bad(e)
                    }
                })? {
                    written += c.len() as u64;
                    if written > MAX_UPLOAD_BYTES {
                        return Err(AppError::new(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!("upload exceeds {MAX_UPLOAD_BYTES} bytes"),
                        ));
                    }
                    out.write_all(&c).await.map_err(AppError::internal)?;
                }
                out.flush().await.map_err(AppError::internal)?;
                filename = Some(orig);
            }
            name => {
                let (name, mut buf) = (name.to_string(), Vec::new());
                while let Some(c) = f.chunk().await.map_err(AppError::bad)? {
                    if buf.len() + c.len() > MAX_TEXT_FIELD_BYTES {
                        return Err(AppError::bad(format!(
                            "field exceeds {MAX_TEXT_FIELD_BYTES} bytes"
                        )));
                    }
                    buf.extend_from_slice(&c);
                }
                let val = String::from_utf8_lossy(&buf).into_owned();
                match name.as_str() {
                    "model_id" => model_id = Some(val),
                    "target" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() || trimmed.chars().count() > 64 {
                            return Err(AppError::bad("invalid target language"));
                        }
                        target = trimmed.into();
                    }
                    "mode" => {
                        mode = val
                            .parse()
                            .map_err(|_| AppError::bad("invalid output mode"))?;
                    }
                    "save_path" => save_dir = Some(val.trim().to_string()),
                    "save_storage" if !val.trim().is_empty() => {
                        save_st = Some(match val.trim() {
                            "documents" => StorageKind::Documents,
                            "remote_fs" => StorageKind::RemoteFs,
                            _ => return Err(AppError::bad("invalid save storage")),
                        });
                    }
                    "batch_size" => {
                        settings.batch_size = val
                            .parse()
                            .map_err(|_| AppError::bad("invalid batch size"))?
                    }
                    "context_segments" => {
                        settings.context_segments = val
                            .parse()
                            .map_err(|_| AppError::bad("invalid context segments"))?
                    }
                    "cache_enabled" => {
                        settings.cache_enabled = matches!(val.as_str(), "1" | "true" | "on")
                    }
                    _ => {}
                }
            }
        }
    }

    let filename = filename.ok_or_else(|| AppError::bad("file field is required"))?;
    let settings = settings.validate_for_web().map_err(AppError::bad)?;
    let model = Some(require_model(&s, &id.owner, model_id.as_deref()).await?);
    let mut entry = JobEntry::new(
        jid,
        id.owner.clone(),
        dir,
        &file_ext(FsPath::new(&filename)),
        filename.clone(),
        model,
        target,
        mode,
        settings,
        now_epoch_seconds(),
    );
    if save_st.is_some() || save_dir.as_deref().is_some_and(|p| !p.is_empty()) {
        let save_st = save_st.unwrap_or(StorageKind::Documents);
        let sd = save_dir.unwrap_or_default();
        let (root, dest, rel) = resolve_storage_path(&s.config, &id, save_st, &sd)
            .await
            .map_err(AppError::bad)?;
        if !dest.is_dir() {
            return Err(AppError::bad("save path is not a directory"));
        }
        let out_name = suffixed_output_path(FsPath::new(&filename), mode)
            .file_name()
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| "ferryman-result".into());
        let out_path = dest.join(&out_name);
        match tokio::fs::symlink_metadata(&out_path).await {
            Ok(_) => {
                return Err(AppError::conflict(
                    "an output file already exists in the save location",
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(AppError::bad(format!("invalid output path: {err}")));
            }
        }
        (
            entry.save_root,
            entry.save_to,
            entry.record.save_path,
            entry.record.save_storage,
        ) = (
            Some(root),
            Some(out_path),
            Some(path_for_api(&rel.join(out_name))),
            Some(save_st),
        );
    }
    tokio::fs::rename(&upload, &entry.input)
        .await
        .map_err(AppError::internal)?;
    s.store
        .insert_batch(vec![entry.clone()], MAX_USER_NONTERMINAL_JOBS, None)
        .await
        .map_err(map_insert_err)?;
    guard.commit();
    s.events.emit_updated(&entry.owner, &entry.record);
    s.notify.notify_one();
    Ok((StatusCode::CREATED, Json(entry.record)).into_response())
}

pub(super) async fn create_directory_jobs(
    State(s): State<AppState>,
    id: UserIdentity,
    Json(r): Json<CreateDirectoryJobsRequest>,
) -> AppResult {
    tokio::spawn(directory_jobs(s, id, r, false))
        .await
        .map_err(AppError::internal)?
}
pub(super) async fn preview_directory_jobs(
    State(s): State<AppState>,
    id: UserIdentity,
    Json(r): Json<CreateDirectoryJobsRequest>,
) -> AppResult {
    directory_jobs(s, id, r, true).await
}

async fn directory_jobs(
    s: AppState,
    id: UserIdentity,
    req: CreateDirectoryJobsRequest,
    preview: bool,
) -> AppResult {
    let payload = serde_json::to_string(&req).map_err(AppError::bad)?;
    let sub_gate: Option<Arc<Mutex<()>>> = if let Some(rid) = req.request_id.filter(|_| !preview) {
        let mut gates = s.submission_gates.lock().await;
        if gates.len() > 512 {
            gates.retain(|_, g| Arc::strong_count(g) > 1);
        }
        Some(
            gates
                .entry((id.owner.clone(), rid))
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone(),
        )
    } else {
        None
    };
    let _sub_lock = match &sub_gate {
        Some(gate) => {
            let g = gate.lock().await;
            if let Some(rid) = req.request_id
                && let Some(resp) = s
                    .store
                    .submission(id.owner.clone(), rid, payload.clone())
                    .await
                    .map_err(AppError::conflict)?
            {
                return Ok(json_created(resp));
            }
            Some(g)
        }
        None => None,
    };
    let model = if preview {
        opt_model(&s, &id.owner, req.model_id.as_deref()).await?
    } else {
        Some(require_model(&s, &id.owner, req.model_id.as_deref()).await?)
    };
    let settings = req.settings.validate_for_web().map_err(AppError::bad)?;
    let target = req.target.trim();
    if target.is_empty() || target.chars().count() > 64 {
        return Err(AppError::bad("invalid target language"));
    }
    let mut requested: Vec<_> = req
        .sources
        .iter()
        .map(|x| (x.storage, x.path.clone()))
        .collect();
    requested.sort();
    requested.dedup();
    if requested.is_empty() {
        return Err(AppError::bad("select at least one file or directory"));
    }
    if requested.len() > MAX_DIRECTORY_FILES {
        return Err(AppError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("select no more than {MAX_DIRECTORY_FILES} files or directories"),
        ));
    }

    let (mut roots, mut selected) = (HashMap::new(), Vec::with_capacity(requested.len()));
    for (st, p) in requested {
        let (root, res, _) = resolve_storage_path(&s.config, &id, st, &p)
            .await
            .map_err(AppError::bad)?;
        roots.insert(st, root);
        selected.push((st, res));
    }
    let mixed = roots.len() > 1;
    let dir_dest = if req.save_strategy == SaveStrategy::Directory {
        let (Some(ss), Some(sp)) = (req.save_storage, req.save_path.as_deref()) else {
            return Err(AppError::bad("save directory is required"));
        };
        let dest = resolve_storage_path(&s.config, &id, ss, sp)
            .await
            .map_err(AppError::bad)?;
        if !dest.1.is_dir() {
            return Err(AppError::bad("save path must be a directory"));
        }
        Some((ss, dest))
    } else {
        None
    };

    let inputs = tokio::task::spawn_blocking(move || -> Result<Vec<(StorageKind, PathBuf)>> {
        let mut set = BTreeSet::new();
        let mut visited = 0usize;
        for (st, p) in &selected {
            for e in walkdir::WalkDir::new(p)
                .max_depth(MAX_DIRECTORY_DEPTH)
                .follow_links(false)
                .follow_root_links(false)
                .into_iter()
                .filter_entry(|entry| {
                    entry.depth() == 0 || !entry.file_name().to_string_lossy().starts_with('.')
                })
            {
                visited += 1;
                ensure!(
                    visited <= MAX_DIRECTORY_VISITS,
                    "selection traverses too many entries"
                );
                let e = e?;
                if e.file_type().is_file() {
                    set.insert((*st, e.into_path()));
                    ensure!(
                        set.len() <= MAX_DIRECTORY_FILES,
                        "selection contains too many files"
                    );
                }
            }
        }
        Ok(set.into_iter().collect())
    })
    .await
    .map_err(AppError::internal)?
    .map_err(AppError::bad)?;

    let (mut files, mut planned, mut sk_ex, mut sk_incompat, mut sk_un, mut sk_gen) =
        (Vec::new(), Vec::new(), 0, 0, 0, 0);
    let overwrite = req.save_strategy == SaveStrategy::SiblingOverwrite;
    for (src_st, input) in inputs {
        let src_root = &roots[&src_st];
        let rel = input
            .strip_prefix(src_root)
            .map_err(|_| AppError::bad("source path escaped its storage"))?;
        let (save_st, save_root, save_to, save_path) = match req.save_strategy {
            SaveStrategy::SiblingSuffix => {
                let mut ro = rel.to_path_buf();
                ro.set_file_name(suffixed_output_path(&input, req.mode).file_name().unwrap());
                (
                    src_st,
                    src_root.clone(),
                    src_root.join(&ro),
                    path_for_api(&ro),
                )
            }
            SaveStrategy::SiblingOverwrite => {
                (src_st, src_root.clone(), input.clone(), path_for_api(rel))
            }
            SaveStrategy::Directory => {
                let (ss, (sr, sd, srel)) = dir_dest.as_ref().unwrap();
                let mut ro = if mixed {
                    PathBuf::from(if src_st == StorageKind::Documents {
                        "documents"
                    } else {
                        "remote_fs"
                    })
                    .join(rel)
                } else {
                    rel.to_path_buf()
                };
                ro.set_file_name(suffixed_output_path(&input, req.mode).file_name().unwrap());
                (*ss, sr.clone(), sd.join(&ro), path_for_api(&srel.join(&ro)))
            }
        };
        let src_path = path_for_api(rel);
        let reason = if Format::from_path(&input).is_err() {
            sk_un += 1;
            Some("不支持的文件格式")
        } else if is_generated_output(&input) {
            sk_gen += 1;
            Some("已生成的译文，不重复翻译")
        } else {
            match verify_safe_existing_parent(&save_root, &save_to).await {
                Ok(Some(safe_parent)) => {
                    let safe_target = safe_parent.join(save_to.file_name().unwrap_or_default());
                    match tokio::fs::symlink_metadata(&safe_target).await {
                        Ok(_) if !overwrite => {
                            sk_ex += 1;
                            Some("输出文件已存在，不会覆盖")
                        }
                        Ok(_) => None,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                        Err(_) => {
                            sk_incompat += 1;
                            Some("输出路径无效或文件名过长")
                        }
                    }
                }
                Ok(None) => None,
                Err(_) => {
                    sk_incompat += 1;
                    Some("输出路径无效或包含不安全的符号链接")
                }
            }
        };
        files.push(PreviewFile {
            source_path: src_path.clone(),
            source_storage: src_st,
            save_path: save_path.clone(),
            save_storage: save_st,
            overwrite,
            skip_reason: reason.map(str::to_owned),
        });
        if reason.is_none() {
            planned.push((
                input, src_path, src_st, save_root, save_to, save_path, save_st,
            ));
        }
    }
    let eligible_count = planned.len();
    if s.store
        .count_active(id.owner.clone())
        .await?
        .saturating_add(eligible_count)
        > MAX_USER_NONTERMINAL_JOBS
    {
        return Err(AppError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "selection would exceed the queued or active job limit",
        ));
    }
    if preview {
        return Ok(Json(SelectionPreview {
            eligible_count,
            skipped_existing: sk_ex,
            skipped_incompatible: sk_incompat,
            skipped_unsupported: sk_un,
            skipped_generated: sk_gen,
            files,
        })
        .into_response());
    }

    let (mut guard, mut jobs, now) = (
        DirsGuard(Vec::with_capacity(eligible_count)),
        Vec::with_capacity(eligible_count),
        now_epoch_seconds(),
    );
    for (src, sp, sst, sroot, sto, save_p, save_s) in planned {
        let jid = Uuid::new_v4();
        let dir = job_dir(&s, &id.owner, jid);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(AppError::internal)?;
        guard.0.push(dir.clone());
        let fname = src
            .file_name()
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| "document".into());
        let mut e = JobEntry::new(
            jid,
            id.owner.clone(),
            dir,
            &file_ext(&src),
            fname,
            model.clone(),
            target.into(),
            req.mode,
            settings,
            now,
        );
        copy_regular_file_checked(&src, &e.input)
            .await
            .map_err(AppError::bad)?;
        (e.save_to, e.save_root, e.overwrite) = (Some(sto), Some(sroot), overwrite);
        (
            e.record.source_path,
            e.record.source_storage,
            e.record.save_path,
            e.record.save_storage,
        ) = (Some(sp), Some(sst), Some(save_p), Some(save_s));
        jobs.push(e);
    }
    let body = serde_json::to_string(&DirectoryJobsResponse {
        jobs: jobs.iter().map(|e| e.record.clone()).collect(),
        skipped_existing: sk_ex,
        skipped_incompatible: sk_incompat,
        skipped_unsupported: sk_un,
        skipped_generated: sk_gen,
    })
    .unwrap();
    let receipt = req
        .request_id
        .map(|rid| (id.owner.clone(), rid, payload, body.clone()));
    s.store
        .insert_batch(jobs.clone(), MAX_USER_NONTERMINAL_JOBS, receipt)
        .await
        .map_err(map_insert_err)?;
    guard.commit();
    if jobs.len() > 64 {
        s.events.emit_resync(&id.owner);
    } else {
        for e in &jobs {
            s.events.emit_updated(&e.owner, &e.record);
        }
    }
    s.notify.notify_waiters();
    Ok(json_created(body))
}

pub(super) async fn get_job(
    State(s): State<AppState>,
    id: UserIdentity,
    Path(jid): Path<Uuid>,
) -> AppResult {
    let e = s
        .store
        .get(id.owner, jid)
        .await?
        .ok_or_else(|| AppError::not_found("job not found"))?;
    Ok(Json(e.record).into_response())
}

pub(super) async fn cancel_job(
    State(s): State<AppState>,
    id: UserIdentity,
    Path(jid): Path<Uuid>,
) -> AppResult {
    let jlock = s.job_lock(jid).await;
    let _jguard = jlock.lock().await;
    match s.store.cancel(id.owner.clone(), jid).await? {
        CancelOutcome::NotFound => Err(AppError::not_found("job not found")),
        CancelOutcome::Writing => Err(AppError::conflict(
            "结果正在保存，已无法取消，请等待保存完成",
        )),
        CancelOutcome::Done(job) => {
            if let Some((_, tok)) = s.running.lock().await.get(&jid) {
                tok.cancel();
            }
            s.events.emit_updated(&id.owner, &job);
            Ok(Json(*job).into_response())
        }
    }
}

pub(super) async fn retry_job(
    State(s): State<AppState>,
    id: UserIdentity,
    Path(jid): Path<Uuid>,
) -> AppResult {
    let existing = {
        let jlock = s.job_lock(jid).await;
        let _jguard = jlock.lock().await;
        if s.running.lock().await.contains_key(&jid) {
            return Err(AppError::conflict("任务仍在运行或停止中，请稍后重试"));
        }
        let existing = s
            .store
            .get(id.owner.clone(), jid)
            .await?
            .ok_or_else(|| AppError::not_found("job not found"))?;
        let retryable = matches!(
            existing.record.status,
            JobStatus::Failed | JobStatus::Cancelled
        ) || (existing.record.status == JobStatus::Completed
            && existing.record.failed_segments > 0);
        if !retryable {
            return Err(AppError::conflict(
                "only failed, cancelled or partially completed jobs can be retried",
            ));
        }
        existing
    };
    let hash = compute_retry_base_hash(&existing)
        .await
        .map_err(AppError::conflict)?;
    let jlock = s.job_lock(jid).await;
    let _jguard = jlock.lock().await;
    if s.running.lock().await.contains_key(&jid) {
        return Err(AppError::conflict("任务仍在运行或停止中，请稍后重试"));
    }
    match s
        .store
        .retry_incomplete(id.owner, jid, MAX_USER_NONTERMINAL_JOBS, hash)
        .await?
    {
        RetryJobOutcome::Retried(e) => {
            s.events.emit_updated(&e.owner, &e.record);
            s.notify.notify_one();
            Ok(Json(e.record).into_response())
        }
        RetryJobOutcome::NotFound => Err(AppError::not_found("job not found")),
        RetryJobOutcome::NotRetryable => Err(AppError::conflict(
            "only failed, cancelled or partially completed jobs can be retried",
        )),
        RetryJobOutcome::AtLimit => Err(AppError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many queued or active jobs",
        )),
    }
}

async fn compute_retry_base_hash(e: &JobEntry) -> Result<Option<String>> {
    let (Some(target), Some(root)) = (e.save_to.as_ref(), e.save_root.as_ref()) else {
        return Ok(None);
    };
    let Some(safe_parent) = verify_safe_existing_parent(root, target).await? else {
        if e.overwrite {
            bail!("overwrite target no longer exists");
        }
        return Ok(None);
    };
    let safe_target = safe_parent.join(target.file_name().context("output path has no filename")?);
    match tokio::fs::symlink_metadata(&safe_target).await {
        Ok(m) => {
            ensure!(
                m.is_file() && !m.file_type().is_symlink(),
                "保存位置不是普通文件"
            );
            let cur = file_sha256(&safe_target).await?;
            let ok = file_sha256(&e.output).await.is_ok_and(|h| h == cur)
                || (e.overwrite && file_sha256(&e.input).await.is_ok_and(|h| h == cur))
                || e.retry_base_hash.as_deref() == Some(cur.as_str());
            ensure!(
                ok,
                "保存位置的文件已被修改，无法安全重试；请另建任务并选择新的保存位置"
            );
            Ok(Some(cur))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if e.overwrite {
                bail!("overwrite target no longer exists");
            }
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

pub(super) async fn download_result(
    State(s): State<AppState>,
    id: UserIdentity,
    Path(jid): Path<Uuid>,
) -> AppResult {
    let e = s
        .store
        .get(id.owner, jid)
        .await?
        .ok_or_else(|| AppError::not_found("job not found"))?;
    if e.record.status != JobStatus::Completed && !e.record.result_available {
        return Err(AppError::conflict("job is not complete"));
    }
    let file = tokio::fs::File::open(&e.output)
        .await
        .map_err(AppError::not_found)?;
    let name = suffixed_output_path(FsPath::new(&e.record.filename), e.record.mode);
    let name = name.file_name().unwrap_or_default().to_string_lossy();
    const ENC: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    let disp = format!(
        "attachment; filename=\"ferryman-result.{}\"; filename*=UTF-8''{}",
        file_ext(&e.output),
        percent_encoding::utf8_percent_encode(&name, ENC)
    );
    let mut resp = Response::new(Body::from_stream(ReaderStream::new(file)));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(v) = HeaderValue::from_str(&disp) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

pub(super) async fn delete_job(
    State(s): State<AppState>,
    id: UserIdentity,
    Path(jid): Path<Uuid>,
) -> AppResult {
    let jlock = s.job_lock(jid).await;
    let _jguard = jlock.lock().await;
    if s.running.lock().await.contains_key(&jid) {
        return Err(AppError::conflict("任务仍在停止中，请稍后删除"));
    }
    let e = s
        .store
        .get(id.owner.clone(), jid)
        .await?
        .ok_or_else(|| AppError::not_found("job not found"))?;
    if !e.record.status.is_terminal() {
        return Err(AppError::conflict("cancel the job before deleting it"));
    }
    if !s.store.delete_terminal(id.owner.clone(), jid).await? {
        return Err(AppError::conflict("job is no longer deletable"));
    }
    if let Err(err) = tokio::fs::remove_dir_all(&e.dir).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        warn!(id = %jid, %err, "remove deleted job dir");
    }
    s.events.emit_deleted(&id.owner, jid);
    Ok(StatusCode::NO_CONTENT.into_response())
}
