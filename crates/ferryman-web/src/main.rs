use anyhow::{Context, Result};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{
    sse::{Event, KeepAlive, Sse},
    IntoResponse, Response,
};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ferryman::engine::build_translation_client;
use ferryman::format::OutputMode;
use ferryman::model_api::{
    ModelTarget, RequestLimits, TranslationSettings, DEFAULT_REQUEST_TIMEOUT_SECONDS,
    MAX_WEB_BATCH_SIZE, MAX_WEB_CONTEXT_SEGMENTS,
};
use futures::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::convert::Infallible;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, Mutex, Notify};
use tokio_util::sync::CancellationToken;
use tower_http::{services::ServeDir, trace::TraceLayer};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

mod jobs;
mod models;
mod runner;
mod storage;
mod store;

use storage::StorageKind;
use store::{
    evict_user_caches, sweep_terminal_jobs, JobStore, DEFAULT_CACHE_MAX_BYTES,
    DEFAULT_CACHE_TTL_SECONDS,
};

const MAX_DIRECTORY_FILES: usize = 1000;
const MAX_ACTIVE_JOBS: usize = 8;
const MAX_UPLOAD_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TEXT_FIELD_BYTES: usize = 8 * 1024;
const DEFAULT_JOB_PAGE_SIZE: usize = 50;
const MAX_JOB_PAGE_SIZE: usize = 100;
const MAX_USER_NONTERMINAL_JOBS: usize = 2000;
const DEFAULT_JOB_RETENTION_SECONDS: u64 = 7 * 24 * 3600;
const JOB_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);
const JOB_SWEEP_BATCH: usize = 500;

pub(crate) type AppResult = std::result::Result<Response, AppError>;

#[derive(Debug)]
pub(crate) struct AppError(pub(crate) StatusCode, pub(crate) String);
impl AppError {
    pub(crate) fn new(s: StatusCode, m: impl Into<String>) -> Self {
        Self(s, m.into())
    }
    pub(crate) fn bad(m: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_REQUEST, format!("{m:#}"))
    }
    pub(crate) fn conflict(m: impl std::fmt::Display) -> Self {
        Self(StatusCode::CONFLICT, format!("{m:#}"))
    }
    pub(crate) fn not_found(m: impl std::fmt::Display) -> Self {
        Self(StatusCode::NOT_FOUND, format!("{m:#}"))
    }
    pub(crate) fn internal(m: impl std::fmt::Display) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, m.to_string())
    }
}
impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}
impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

#[derive(Clone)]
pub(crate) struct JobEventHub {
    tx: broadcast::Sender<(String, String)>,
    shutdown: CancellationToken,
}
impl Default for JobEventHub {
    fn default() -> Self {
        Self {
            tx: broadcast::channel(512).0,
            shutdown: CancellationToken::new(),
        }
    }
}
impl JobEventHub {
    pub(crate) fn close(&self) {
        self.shutdown.cancel();
    }
    pub(crate) fn emit_updated(&self, owner: &str, job: &JobRecord) {
        let _ = self.tx.send((
            owner.into(),
            json!({ "type": "updated", "job": job }).to_string(),
        ));
    }
    pub(crate) fn emit_deleted(&self, owner: &str, id: Uuid) {
        let _ = self.tx.send((
            owner.into(),
            json!({ "type": "deleted", "id": id }).to_string(),
        ));
    }
}

async fn job_events(
    State(st): State<AppState>,
    id: UserIdentity,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let args = (
        st.events.tx.subscribe(),
        st.events.shutdown.clone(),
        id.owner,
    );
    let stream = stream::unfold(args, |(mut rx, sd, owner)| async move {
        loop {
            tokio::select! {
                biased;
                _ = sd.cancelled() => return None,
                r = rx.recv() => match r {
                    Ok((o, d)) if o == owner => return Some((Ok(Event::default().event("job").data(d)), (rx, sd, owner))),
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => return Some((Ok(Event::default().event("resync").data("{}")), (rx, sd, owner))),
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(20))
            .text("keep-alive"),
    )
}

#[derive(Clone)]
pub(crate) struct AppState {
    #[cfg(feature = "lazycat")]
    delegate_tickets: Arc<Mutex<HashMap<String, (HeaderValue, std::time::Instant)>>>,
    store: JobStore,
    running: Arc<Mutex<HashMap<Uuid, CancellationToken>>>,
    submission_gate: Arc<Mutex<()>>,
    notify: Arc<Notify>,
    events: JobEventHub,
    request_limits: Arc<RequestLimits>,
    translation_client: reqwest::Client,
    config: Arc<Config>,
}

pub(crate) struct Config {
    data_dir: PathBuf,
    user_documents_dir: PathBuf,
    remote_fs_dir: PathBuf,
    discovery_url: String,
    allow_local_user: bool,
    client: reqwest::Client,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct JobEntry {
    owner: String,
    dir: PathBuf,
    input: PathBuf,
    output: PathBuf,
    save_to: Option<PathBuf>,
    save_root: Option<PathBuf>,
    overwrite: bool,
    #[serde(default)]
    retry_base_hash: Option<String>,
    record: JobRecord,
}

impl JobEntry {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: Uuid,
        owner: String,
        dir: PathBuf,
        ext: &str,
        filename: String,
        model: Option<ModelTarget>,
        target: String,
        mode: OutputMode,
        settings: TranslationSettings,
        now: u64,
    ) -> Self {
        let (input, output) = (
            dir.join(format!("input.{ext}")),
            dir.join(format!("result.{ext}")),
        );
        Self {
            owner,
            dir,
            input,
            output,
            save_to: None,
            save_root: None,
            overwrite: false,
            retry_base_hash: None,
            record: JobRecord {
                id,
                filename,
                model,
                target,
                mode,
                status: JobStatus::Queued,
                total: 0,
                completed: 0,
                translated: 0,
                failed_segments: 0,
                error: None,
                settings,
                result_available: false,
                source_path: None,
                source_storage: None,
                save_path: None,
                save_storage: None,
                created_at: now,
                updated_at: now,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobStatus {
    Queued,
    StartingModel,
    Translating,
    Writing,
    Completed,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::StartingModel => "starting_model",
            Self::Translating => "translating",
            Self::Writing => "writing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct JobRecord {
    id: Uuid,
    filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    model: Option<ModelTarget>,
    target: String,
    mode: OutputMode,
    status: JobStatus,
    total: usize,
    completed: usize,
    translated: usize,
    failed_segments: usize,
    error: Option<String>,
    #[serde(default)]
    settings: TranslationSettings,
    #[serde(default)]
    result_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_storage: Option<StorageKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    save_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    save_storage: Option<StorageKind>,
    created_at: u64,
    updated_at: u64,
}

pub(crate) struct UserIdentity {
    uid: String,
    owner: String,
}

pub(crate) fn now_epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn user_identity(
    h: &HeaderMap,
    allow_local: bool,
) -> std::result::Result<UserIdentity, StatusCode> {
    let hdr = h
        .get("safe_uid")
        .or_else(|| h.get("x-hc-user-id"))
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty());
    let uid = hdr
        .map(str::to_owned)
        .or_else(|| allow_local.then(|| "local-development-user".into()))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if matches!(uid.as_str(), "." | "..") || uid.contains(['/', '\\', '\0']) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(UserIdentity {
        owner: hex::encode(&Sha256::digest(uid.as_bytes())[..16]),
        uid,
    })
}

impl axum::extract::FromRequestParts<AppState> for UserIdentity {
    type Rejection = AppError;
    async fn from_request_parts(
        p: &mut axum::http::request::Parts,
        s: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        user_identity(&p.headers, s.config.allow_local_user)
            .map_err(|c| AppError::new(c, "missing or invalid user identity"))
    }
}

async fn no_cache(req: Request, next: Next) -> Response {
    let mut r = next.run(req).await;
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    r
}

#[cfg(feature = "lazycat")]
async fn capture_ticket(State(s): State<AppState>, req: Request, next: Next) -> Response {
    if let (Ok(id), Some(t)) = (
        user_identity(req.headers(), s.config.allow_local_user),
        req.headers().get("x-hc-user-ticket"),
    ) {
        let mut map = s.delegate_tickets.lock().await;
        map.retain(|_, (_, ts)| ts.elapsed() < Duration::from_secs(900));
        if map.len() < 1024 || map.contains_key(&id.owner) {
            let mut tok = t.clone();
            tok.set_sensitive(true);
            map.insert(id.owner, (tok, std::time::Instant::now()));
        }
    }
    next.run(req).await
}

#[derive(Serialize, ts_rs::TS)]
struct TranslationLimits {
    max_batch_size: usize,
    max_context_segments: usize,
}

#[derive(Serialize, ts_rs::TS)]
struct ClientConfig {
    formats: Vec<&'static str>,
    storages: Vec<StorageKind>,
    max_upload_bytes: u64,
    translation_defaults: TranslationSettings,
    translation_limits: TranslationLimits,
}

async fn config() -> Json<ClientConfig> {
    Json(ClientConfig {
        formats: vec![
            "epub", "docx", "pdf", "srt", "vtt", "ass", "ssa", "lrc", "txt", "md",
        ],
        storages: vec![StorageKind::Documents, StorageKind::RemoteFs],
        max_upload_bytes: MAX_UPLOAD_BYTES,
        translation_defaults: TranslationSettings::default(),
        translation_limits: TranslationLimits {
            max_batch_size: MAX_WEB_BATCH_SIZE,
            max_context_segments: MAX_WEB_CONTEXT_SEGMENTS,
        },
    })
}

async fn healthz(State(s): State<AppState>) -> AppResult {
    s.store.ping().await.map_err(|e| {
        error!(%e, "health check failed");
        AppError::new(StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
    })?;
    Ok(Json(json!({ "status": "ok" })).into_response())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term => {} }
    info!("shutdown signal received");
}

fn env_u64(k: &str, d: u64) -> u64 {
    env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let listen = env::var("FERRYMAN_WEB_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let data_dir =
        PathBuf::from(env::var("FERRYMAN_DATA_DIR").unwrap_or_else(|_| "./ferryman-data".into()));
    let user_documents_dir = PathBuf::from(
        env::var("FERRYMAN_USER_DOCUMENTS_DIR")
            .or_else(|_| env::var("FERRYMAN_DOCUMENTS_DIR"))
            .unwrap_or_else(|_| "./ferryman-documents".into()),
    );
    let remote_fs_dir = PathBuf::from(
        env::var("FERRYMAN_REMOTE_FS_DIR").unwrap_or_else(|_| "./ferryman-remotefs".into()),
    );
    let web_dir =
        PathBuf::from(env::var("FERRYMAN_WEB_DIR").unwrap_or_else(|_| "./dist/web".into()));
    tokio::fs::create_dir_all(&data_dir).await?;
    #[cfg(feature = "lazycat")]
    let discovery_url = env::var("FERRYMAN_MODEL_DISCOVERY_URL")
        .unwrap_or_else(|_| "http://app.cloud.lazycat.app.ai.lzcx/api/v1/model-deployments".into());
    #[cfg(not(feature = "lazycat"))]
    let discovery_url = String::new();
    let allow_local_user = env::var("FERRYMAN_ALLOW_LOCAL_USER")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if allow_local_user {
        for r in [&user_documents_dir, &remote_fs_dir] {
            tokio::fs::create_dir_all(r.join("local-development-user")).await?;
        }
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    let translation_client =
        build_translation_client(Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECONDS), None)?;
    let store = JobStore::open(data_dir.join("jobs.sqlite3"))
        .await
        .context("open job database")?;
    let recovered = store
        .recover_nonterminal()
        .await
        .context("recover queued jobs")?;
    if recovered > 0 {
        info!(jobs = recovered, "recovered interrupted jobs from SQLite");
    }

    let cfg = Config {
        data_dir,
        user_documents_dir,
        remote_fs_dir,
        discovery_url,
        allow_local_user,
        client,
    };
    let state = AppState {
        #[cfg(feature = "lazycat")]
        delegate_tickets: Arc::default(),
        store,
        running: Arc::default(),
        submission_gate: Arc::default(),
        notify: Arc::new(Notify::new()),
        events: JobEventHub::default(),
        request_limits: Arc::default(),
        translation_client,
        config: Arc::new(cfg),
    };
    let shutdown = CancellationToken::new();
    let worker = tokio::spawn(runner::job_worker(state.clone(), shutdown.clone()));
    state.notify.notify_one();

    let (ret, cmax, cttl) = (
        env_u64(
            "FERRYMAN_JOB_RETENTION_SECONDS",
            DEFAULT_JOB_RETENTION_SECONDS,
        ),
        env_u64("FERRYMAN_CACHE_MAX_BYTES", DEFAULT_CACHE_MAX_BYTES),
        env_u64("FERRYMAN_CACHE_TTL_SECONDS", DEFAULT_CACHE_TTL_SECONDS),
    );
    let sw = state.clone();
    let sweeper = tokio::spawn(async move {
        loop {
            if ret > 0 {
                sweep_terminal_jobs(&sw, Duration::from_secs(ret)).await;
            }
            if cmax > 0 || cttl > 0 {
                evict_user_caches(&sw.config.data_dir, cmax, Duration::from_secs(cttl)).await;
            }
            tokio::time::sleep(JOB_SWEEP_INTERVAL).await;
        }
    });

    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/api/healthz", get(healthz))
        .route("/api/config", get(config))
        .route("/api/documents", get(storage::list_documents))
        .route(
            "/api/documents/directories",
            post(storage::create_document_directory),
        )
        .route(
            "/api/jobs",
            get(jobs::list_jobs)
                .post(jobs::create_job)
                .layer(DefaultBodyLimit::disable()),
        )
        .route("/api/jobs/active", get(jobs::list_active_jobs))
        .route("/api/jobs/events", get(job_events))
        .route("/api/jobs/directory", post(jobs::create_directory_jobs))
        .route("/api/jobs/selection", post(jobs::create_directory_jobs))
        .route(
            "/api/jobs/selection/preview",
            post(jobs::preview_directory_jobs),
        )
        .route(
            "/api/jobs/{id}",
            get(jobs::get_job).delete(jobs::delete_job),
        )
        .route("/api/jobs/{id}/cancel", post(jobs::cancel_job))
        .route("/api/jobs/{id}/retry", post(jobs::retry_job))
        .route("/api/jobs/{id}/result", get(jobs::download_result))
        .route("/api/models", get(models::list).post(models::save))
        .route("/api/models/probe", post(models::probe))
        .route("/api/models/{id}", delete(models::delete));
    #[cfg(feature = "lazycat")]
    let app = app.route("/api/models/discover", post(models::discover));
    let app = app
        .fallback_service(ServeDir::new(web_dir).append_index_html_on_directories(true))
        .layer(middleware::from_fn(no_cache));
    #[cfg(feature = "lazycat")]
    let app = app.layer(middleware::from_fn_with_state(
        state.clone(),
        capture_ticket,
    ));
    let app = app
        .layer(TraceLayer::new_for_http())
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(&listen).await?;
    info!(%listen, "Ferryman Web listening");
    let ev = state.events.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            ev.close();
        })
        .await?;
    sweeper.abort();
    shutdown.cancel();
    for tok in state.running.lock().await.values() {
        tok.cancel();
    }
    state.notify.notify_waiters();
    let _ = tokio::time::timeout(Duration::from_secs(10), worker).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Path;

    async fn test_state(base: &std::path::Path) -> AppState {
        let cfg = Config {
            data_dir: base.join("data"),
            user_documents_dir: base.join("documents"),
            remote_fs_dir: base.join("remote"),
            discovery_url: String::new(),
            allow_local_user: true,
            client: reqwest::Client::new(),
        };
        AppState {
            #[cfg(feature = "lazycat")]
            delegate_tickets: Arc::default(),
            store: JobStore::open(base.join("jobs.sqlite3")).await.unwrap(),
            running: Arc::default(),
            submission_gate: Arc::default(),
            notify: Arc::new(Notify::new()),
            events: JobEventHub::default(),
            request_limits: Arc::default(),
            translation_client: reqwest::Client::new(),
            config: Arc::new(cfg),
        }
    }

    fn test_entry(dir: PathBuf, owner: &str, status: JobStatus, ts: u64) -> JobEntry {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.txt"), "src").unwrap();
        let mut e = JobEntry::new(
            Uuid::new_v4(),
            owner.into(),
            dir,
            "txt",
            "a.txt".into(),
            None,
            "中文".into(),
            OutputMode::Bilingual,
            TranslationSettings::default(),
            ts,
        );
        e.record.status = status;
        e
    }

    #[test]
    #[ignore = "run via bun run types:generate or types:check"]
    fn export_frontend_types() {
        use ts_rs::TS;
        let out = env::var_os("FERRYMAN_TYPES_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/src/lib/generated")
            });
        let cfg = ts_rs::Config::new()
            .with_large_int("number")
            .with_out_dir(out);
        ClientConfig::export_all(&cfg).unwrap();
        storage::DocumentListing::export_all(&cfg).unwrap();
        jobs::CreateDirectoryJobsRequest::export_all(&cfg).unwrap();
        jobs::DirectoryJobsResponse::export_all(&cfg).unwrap();
        jobs::SelectionPreview::export_all(&cfg).unwrap();
        jobs::JobListResponse::export_all(&cfg).unwrap();
        jobs::ActiveJobsResponse::export_all(&cfg).unwrap();
        jobs::JobPhase::export_all(&cfg).unwrap();
        models::ModelsResponse::export_all(&cfg).unwrap();
        models::CustomModelRequest::export_all(&cfg).unwrap();
        models::ProbeRequest::export_all(&cfg).unwrap();
        models::ProbeResponse::export_all(&cfg).unwrap();
    }

    #[test]
    fn identity_paths_and_cipher_roundtrip() {
        assert!(
            user_identity(&HeaderMap::new(), false).is_err()
                && user_identity(&HeaderMap::new(), true).is_ok()
        );
        assert!(storage::normalize_relative_path("../etc").is_err());
        assert_eq!(
            storage::normalize_relative_path("a/./b").unwrap(),
            PathBuf::from("a/b")
        );
        let c = store::SecretCipher::from_passphrase("secret");
        let enc = c.encrypt("sk-123").unwrap();
        assert!(
            enc.starts_with("enc:v1:")
                && !enc.contains("sk-123")
                && c.decrypt(&enc).unwrap() == "sk-123"
        );
        assert_eq!(c.decrypt("legacy-plain").unwrap(), "legacy-plain");
        assert!(store::SecretCipher::from_passphrase("wrong")
            .decrypt(&enc)
            .is_err());
    }

    #[tokio::test]
    async fn sqlite_lifecycle_pagination_cancel_retry_and_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let st = test_state(tmp.path()).await;
        let e1 = test_entry(tmp.path().join("j1"), "alice", JobStatus::Queued, 10);
        let e2 = test_entry(tmp.path().join("j2"), "alice", JobStatus::Failed, 20);
        let (id1, id2) = (e1.record.id, e2.record.id);
        st.store.insert_batch(vec![e1, e2], 10, None).await.unwrap();
        let p1 = st
            .store
            .list_page("alice".into(), None, None, 1)
            .await
            .unwrap();
        let p2 = st
            .store
            .list_page("alice".into(), None, p1.next_cursor, 1)
            .await
            .unwrap();
        assert_eq!((p1.total, p1.jobs[0].id, p2.jobs[0].id), (2, id2, id1));
        let cl = st
            .store
            .claim_next(Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (cl.record.id, cl.record.status),
            (id1, JobStatus::StartingModel)
        );
        assert!(matches!(
            st.store.cancel("alice".into(), id1).await.unwrap(),
            store::CancelOutcome::Done(_)
        ));
        let u = || UserIdentity {
            uid: "alice".into(),
            owner: "alice".into(),
        };
        assert_eq!(
            jobs::retry_job(State(st.clone()), u(), Path(id2))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            st.store
                .get("alice".into(), id2)
                .await
                .unwrap()
                .unwrap()
                .record
                .status,
            JobStatus::Queued
        );
        st.store
            .mutate(id2, |e| {
                e.record.status = JobStatus::Writing;
                true
            })
            .await
            .unwrap();
        assert_eq!(
            jobs::cancel_job(State(st.clone()), u(), Path(id2))
                .await
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        let cdir = tmp.path().join("cache/ab");
        std::fs::create_dir_all(&cdir).unwrap();
        std::fs::write(cdir.join("old"), vec![b'a'; 60]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(cdir.join("new"), vec![b'b'; 60]).unwrap();
        assert_eq!(
            store::evict_cache_dir(
                &tmp.path().join("cache"),
                80,
                Duration::from_secs(3600),
                SystemTime::now()
            ),
            1
        );
    }

    #[tokio::test]
    async fn retry_refuses_externally_modified_saved_file_and_models_isolate_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let st = test_state(tmp.path()).await;
        let root = tmp.path().join("docs");
        std::fs::create_dir_all(&root).unwrap();
        let saved = root.join("out.txt");
        let mut e = test_entry(tmp.path().join("j3"), "alice", JobStatus::Failed, 10);
        std::fs::write(&e.output, "v1").unwrap();
        std::fs::write(&saved, "v1").unwrap();
        (e.save_root, e.save_to) = (Some(root), Some(saved.clone()));
        let id = e.record.id;
        st.store.insert_batch(vec![e], 10, None).await.unwrap();
        let u = || UserIdentity {
            uid: "alice".into(),
            owner: "alice".into(),
        };
        assert!(jobs::retry_job(State(st.clone()), u(), Path(id))
            .await
            .is_ok());
        std::fs::write(&saved, "user-edit").unwrap();
        assert!(
            runner::save_job_result(&st.store.get("alice".into(), id).await.unwrap().unwrap())
                .await
                .is_err()
        );

        let req = |url: &str, key: Option<&str>| models::CustomModelRequest {
            id: Some("custom:t".into()),
            name: "T".into(),
            base_url: url.into(),
            model_id: "m".into(),
            api_key: key.map(str::to_string),
            adapter: ferryman::model_api::PromptAdapter::Generic,
            context_length: 2048,
            max_output_tokens: 768,
            concurrency: 2,
        };
        models::save(
            State(st.clone()),
            u(),
            Json(req("https://a.test/v1", Some("secret"))),
        )
        .await
        .unwrap();
        let target = models::selected(&st, "alice", "custom:t").await.unwrap();
        assert_eq!(
            models::resolve_execution(&st, "alice", &target)
                .await
                .unwrap()
                .0,
            "secret"
        );
        assert!(models::selected(&st, "bob", "custom:t").await.is_err());
        models::save(State(st.clone()), u(), Json(req("https://b.test/v1", None)))
            .await
            .unwrap();
        assert!(st.store.models("alice".into()).await.unwrap()[0]
            .api_key
            .is_empty());
    }
}
