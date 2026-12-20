use anyhow::{Context, Result};
use axum::extract::{DefaultBodyLimit, State};
#[cfg(feature = "lazycat")]
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ferryman::engine::{build_translation_client, ensure_tls_provider};
use ferryman::format::OutputMode;
use ferryman::model_api::{
    DEFAULT_REQUEST_TIMEOUT_SECONDS, MAX_WEB_BATCH_SIZE, MAX_WEB_CONTEXT_SEGMENTS, ModelTarget,
    RequestLimits, TranslationSettings,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tower_http::{services::ServeDir, trace::TraceLayer};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

mod coordinator;
mod events;
mod http;
mod jobs;
mod models;
mod runner;
mod storage;
mod store;

use coordinator::JobCoordinator;
pub(crate) use http::{AppError, AppResult, UserIdentity};
use storage::StorageKind;
use store::{DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_TTL_SECONDS, JobStore, evict_user_caches};

const MAX_DIRECTORY_FILES: usize = 1000;
const MAX_DIRECTORY_DEPTH: usize = 64;
const MAX_DIRECTORY_VISITS: usize = 20_000;
const MAX_MULTIPART_FIELDS: usize = 32;
const MAX_ACTIVE_JOBS: usize = 8;
const MAX_UPLOAD_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TEXT_FIELD_BYTES: usize = 8 * 1024;
const DEFAULT_JOB_PAGE_SIZE: usize = 50;
const MAX_JOB_PAGE_SIZE: usize = 100;
const MAX_USER_NONTERMINAL_JOBS: usize = 2000;
const DEFAULT_JOB_RETENTION_SECONDS: u64 = 7 * 24 * 3600;
const JOB_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);
const JOB_SWEEP_BATCH: usize = 500;

type SubmissionGateMap = HashMap<(String, Uuid), Arc<Mutex<()>>>;

#[derive(Clone)]
pub(crate) struct AppState {
    #[cfg(feature = "lazycat")]
    delegate_tickets: Arc<Mutex<HashMap<String, (HeaderValue, std::time::Instant)>>>,
    store: JobStore,
    jobs: JobCoordinator,
    submission_gates: Arc<Mutex<SubmissionGateMap>>,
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
    #[serde(default)]
    run_seq: u64,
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
            run_seq: 0,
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct JobRecord {
    id: Uuid,
    filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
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

pub(crate) fn now_epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
struct TranslationLimits {
    max_batch_size: usize,
    max_context_segments: usize,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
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
            "epub", "docx", "pdf", "srt", "vtt", "ass", "ssa", "lrc", "txt", "md", "markdown",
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

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let json_logs =
        env::var("FERRYMAN_LOG_FORMAT").is_ok_and(|v| v.trim().eq_ignore_ascii_case("json"));
    if json_logs {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

fn healthcheck_target(listen: &str) -> Result<std::net::SocketAddr> {
    let addr: std::net::SocketAddr = listen
        .parse()
        .with_context(|| format!("invalid FERRYMAN_WEB_LISTEN address: {listen}"))?;
    let ip = match addr.ip() {
        std::net::IpAddr::V4(v4) if v4.is_unspecified() => {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        }
        std::net::IpAddr::V6(v6) if v6.is_unspecified() => {
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        }
        ip => ip,
    };
    Ok(std::net::SocketAddr::new(ip, addr.port()))
}

fn run_healthcheck(listen: &str) -> Result<()> {
    use std::io::{Read, Write};
    let target = healthcheck_target(listen)?;
    let timeout = Duration::from_secs(4);
    let mut stream = std::net::TcpStream::connect_timeout(&target, timeout)
        .with_context(|| format!("connect healthcheck {target}"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut buf = [0u8; 64];
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = stream.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
        if buf[..filled].contains(&b'\n') {
            break;
        }
    }
    let status_line = std::str::from_utf8(&buf[..filled])
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("");
    if status_line.starts_with("HTTP/1.1 200") || status_line.starts_with("HTTP/1.0 200") {
        Ok(())
    } else {
        anyhow::bail!("unhealthy response from {target}: {status_line:?}")
    }
}

fn main() -> Result<()> {
    if env::args().nth(1).as_deref() == Some("--healthcheck") {
        let listen = env::var("FERRYMAN_WEB_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());
        return run_healthcheck(&listen);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve())
}

async fn serve() -> Result<()> {
    init_tracing();
    ensure_tls_provider();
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
    let jobs = JobCoordinator::new(store.clone());
    let recovered = jobs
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
        jobs,
        submission_gates: Arc::default(),
        request_limits: Arc::default(),
        translation_client,
        config: Arc::new(cfg),
    };
    let shutdown = CancellationToken::new();
    let worker = tokio::spawn(runner::job_worker(state.clone(), shutdown.clone()));
    state.jobs.wake_one();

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
                sw.jobs.sweep_terminal_jobs(Duration::from_secs(ret)).await;
            }
            let sub_ret = if ret > 0 {
                ret
            } else {
                DEFAULT_JOB_RETENTION_SECONDS
            };
            sw.jobs
                .sweep_expired_submissions(Duration::from_secs(sub_ret))
                .await;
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
                .layer::<_, std::convert::Infallible>(middleware::from_fn(
                    http::guard_multipart_framing,
                ))
                .layer(DefaultBodyLimit::max(
                    (MAX_UPLOAD_BYTES as usize).saturating_add(2 * 1024 * 1024),
                )),
        )
        .route("/api/jobs/active", get(jobs::list_active_jobs))
        .route("/api/jobs/events", get(events::job_events))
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
        .fallback_service(
            ServeDir::new(web_dir)
                .precompressed_gzip()
                .precompressed_br()
                .append_index_html_on_directories(true),
        )
        .layer(middleware::from_fn(http::csrf_protect))
        .layer(middleware::from_fn(http::response_headers));
    #[cfg(feature = "lazycat")]
    let app = app.layer(middleware::from_fn_with_state(
        state.clone(),
        http::capture_ticket,
    ));
    let app = app
        .layer(TraceLayer::new_for_http())
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(&listen).await?;
    info!(%listen, "Ferryman Web listening");
    let ev = state.jobs.events().clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            ev.close();
        })
        .await?;
    sweeper.abort();
    shutdown.cancel();
    state.jobs.wake_all();
    let _ = tokio::time::timeout(Duration::from_secs(10), worker).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Path;

    async fn test_state(base: &std::path::Path) -> AppState {
        ensure_tls_provider();
        let cfg = Config {
            data_dir: base.join("data"),
            user_documents_dir: base.join("documents"),
            remote_fs_dir: base.join("remote"),
            discovery_url: String::new(),
            allow_local_user: true,
            client: reqwest::Client::new(),
        };
        let store = JobStore::open(base.join("jobs.sqlite3")).await.unwrap();
        let jobs = JobCoordinator::new(store.clone());
        AppState {
            #[cfg(feature = "lazycat")]
            delegate_tickets: Arc::default(),
            store,
            jobs,
            submission_gates: Arc::default(),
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

    #[cfg(feature = "ts-export")]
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
            http::user_identity(&axum::http::HeaderMap::new(), false).is_err()
                && http::user_identity(&axum::http::HeaderMap::new(), true).is_ok()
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
        assert!(
            store::SecretCipher::from_passphrase("wrong")
                .decrypt(&enc)
                .is_err()
        );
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
            .list_page("alice".into(), None, None, None, 1)
            .await
            .unwrap();
        let p2 = st
            .store
            .list_page("alice".into(), None, None, p1.next_cursor, 1)
            .await
            .unwrap();
        assert_eq!((p1.total, p1.jobs[0].id, p2.jobs[0].id), (2, id2, id1));
        assert_eq!(
            (p1.counts.all, p1.counts.queued, p1.counts.failed),
            (2, 1, 1)
        );
        let pq = st
            .store
            .list_page("alice".into(), None, Some("a.txt".into()), None, 10)
            .await
            .unwrap();
        assert_eq!(pq.total, 2);
        let mut e3 = test_entry(tmp.path().join("j-uni"), "alice", JobStatus::Completed, 30);
        e3.record.filename = "Über.txt".into();
        let id3 = e3.record.id;
        st.store.insert_batch(vec![e3], 10, None).await.unwrap();
        let puni = st
            .store
            .list_page("alice".into(), None, Some("über".into()), None, 10)
            .await
            .unwrap();
        assert_eq!((puni.total, puni.jobs[0].id), (1, id3));
        assert!(st.store.delete_terminal("alice".into(), id3).await.unwrap());
        let pnone = st
            .store
            .list_page("alice".into(), None, Some("missing".into()), None, 10)
            .await
            .unwrap();
        assert_eq!((pnone.total, pnone.counts.all), (0, 0));
        let cl = st
            .store
            .claim_next(Default::default(), Default::default())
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
        assert!(
            jobs::retry_job(State(st.clone()), u(), Path(id))
                .await
                .is_ok()
        );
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
            Json(req("http://127.0.0.1:9999/v1", Some("secret"))),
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
        assert!(
            st.store.models("alice".into()).await.unwrap()[0]
                .api_key
                .is_empty()
        );

        // Non-overwrite retry succeeds even if the user deleted the partial output file.
        let del_root = tmp.path().join("del-retry-root");
        std::fs::create_dir_all(&del_root).unwrap();
        let del_target = del_root.join("book.bilingual.txt");
        let del_dir = tmp.path().join("del-retry-job");
        let mut del_entry = test_entry(del_dir, &u().owner, JobStatus::Writing, 1);
        std::fs::write(&del_entry.output, "complete").unwrap();
        del_entry.save_root = Some(del_root);
        del_entry.save_to = Some(del_target.clone());
        del_entry.overwrite = false;
        del_entry.retry_base_hash = Some("deadbeef".into());
        runner::save_job_result(&del_entry).await.unwrap();
        assert_eq!(std::fs::read_to_string(&del_target).unwrap(), "complete");

        // SSRF protection applies to custom model save as well as probe, and concurrency is capped.
        for bad_url in [
            "http://169.254.169.254/latest/meta-data",
            "http://100.100.100.200/latest/meta-data",
            "http://0.1.2.3:8080/v1",
            "http://[64:ff9b::169.254.169.254]/v1",
            "http://metadata.google.internal./v1",
            "http://0.0.0.0:8080/v1",
        ] {
            assert_eq!(
                models::save(State(st.clone()), u(), Json(req(bad_url, None)))
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::BAD_REQUEST,
                "url={bad_url}"
            );
            assert_eq!(
                models::probe(
                    State(st.clone()),
                    u(),
                    Json(models::ProbeRequest {
                        base_url: bad_url.into(),
                        api_key: None,
                        id: None,
                    })
                )
                .await
                .unwrap_err()
                .0,
                StatusCode::BAD_REQUEST,
                "probe url={bad_url}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ov_root = tmp.path().join("ov-root");
            std::fs::create_dir_all(&ov_root).unwrap();
            let ov_target = ov_root.join("secret.txt");
            std::fs::write(&ov_target, "old").unwrap();
            std::fs::set_permissions(&ov_target, std::fs::Permissions::from_mode(0o600)).unwrap();
            let ov_dir = tmp.path().join("ov-job");
            let mut ov_entry = test_entry(ov_dir, &u().owner, JobStatus::Writing, 1);
            std::fs::write(&ov_entry.output, "new").unwrap();
            ov_entry.save_root = Some(ov_root);
            ov_entry.save_to = Some(ov_target.clone());
            ov_entry.overwrite = true;
            runner::save_job_result(&ov_entry).await.unwrap();
            assert_eq!(
                std::fs::metadata(&ov_target).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let mut huge_conc = req("https://a.test/v1", None);
        huge_conc.concurrency = ferryman::model_api::MAX_CONCURRENCY + 1;
        assert_eq!(
            models::save(State(st.clone()), u(), Json(huge_conc))
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn migrates_schema_v3_jobs_submissions_and_models_to_v6() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("jobs.sqlite3");
        let job_id = Uuid::new_v4();
        let sub_id = Uuid::new_v4();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE jobs (
                    id TEXT PRIMARY KEY NOT NULL, owner TEXT NOT NULL, filename TEXT NOT NULL,
                    preset TEXT NOT NULL, target_language TEXT NOT NULL, output_mode TEXT NOT NULL,
                    status TEXT NOT NULL, total INTEGER NOT NULL, completed INTEGER NOT NULL,
                    translated INTEGER NOT NULL, failed_segments INTEGER NOT NULL, error TEXT,
                    batch_size INTEGER NOT NULL, context_segments INTEGER NOT NULL,
                    cache_enabled INTEGER NOT NULL, result_available INTEGER NOT NULL,
                    source_path TEXT, source_storage TEXT, save_path TEXT, save_storage TEXT,
                    job_dir TEXT NOT NULL, input_path TEXT NOT NULL, output_path TEXT NOT NULL,
                    save_to TEXT, save_root TEXT, overwrite INTEGER NOT NULL,
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, model_json TEXT
                 );
                 CREATE TABLE model_sources (
                    owner TEXT NOT NULL, id TEXT NOT NULL, source TEXT NOT NULL, definition TEXT NOT NULL,
                    PRIMARY KEY(owner, id)
                 );
                 CREATE TABLE submissions (
                    owner TEXT NOT NULL, id TEXT NOT NULL, payload TEXT NOT NULL, response TEXT NOT NULL,
                    PRIMARY KEY(owner, id)
                 );
                 PRAGMA user_version = 3;",
            )
            .unwrap();
            let model_json = json!({
                "id": "custom:legacy",
                "name": "Legacy Model",
                "base_url": "https://api.example.com/v1",
                "model_id": "gpt-4o-mini",
                "adapter": "generic",
                "context_length": 8192,
                "max_output_tokens": 2048,
                "concurrency": 4
            })
            .to_string();
            conn.execute(
                "INSERT INTO jobs VALUES (
                    ?1,'alice','book.epub','index-2b','中文','bilingual','completed',
                    10,10,10,0,NULL,25,5,1,1,'books/book.epub','documents',NULL,NULL,
                    '/tmp/j','/tmp/j/in.epub','/tmp/j/out.epub',NULL,NULL,0,100,200,?2
                 )",
                rusqlite::params![job_id.to_string(), model_json],
            )
            .unwrap();
            let stored_model = json!({
                "info": {
                    "target": {
                        "id": "custom:legacy",
                        "name": "Legacy Model",
                        "base_url": "https://api.example.com/v1",
                        "model_id": "gpt-4o-mini",
                        "adapter": "generic",
                        "context_length": 8192,
                        "max_output_tokens": 2048,
                        "concurrency": 4
                    },
                    "source": "custom",
                    "category": "chat",
                    "deployment_status": "custom",
                    "runtime_status": "ready",
                    "available": true,
                    "has_api_key": true,
                    "devices": []
                },
                "api_key": "sk-legacy"
            })
            .to_string();
            conn.execute(
                "INSERT INTO model_sources VALUES ('alice','custom:legacy','custom',?1)",
                [stored_model],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO submissions VALUES ('alice',?1,'{}','{\"jobs\":[]}')",
                [sub_id.to_string()],
            )
            .unwrap();
        }
        let store = JobStore::open(db).await.unwrap();
        let page = store
            .list_page("alice".into(), None, None, None, 10)
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.jobs[0].id, job_id);
        assert_eq!(
            page.jobs[0].model.as_ref().map(|m| m.name.as_str()),
            Some("Legacy Model")
        );
        let models = store.models("alice".into()).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].api_key, "sk-legacy");
        assert_eq!(
            store
                .submission("alice".into(), sub_id, "{}".into())
                .await
                .unwrap()
                .as_deref(),
            Some("{\"jobs\":[]}")
        );
    }

    #[test]
    fn healthcheck_target_and_probe() {
        use std::io::{Read, Write};
        assert_eq!(
            healthcheck_target("0.0.0.0:8080").unwrap().to_string(),
            "127.0.0.1:8080"
        );
        assert_eq!(
            healthcheck_target("[::]:9090").unwrap().to_string(),
            "[::1]:9090"
        );
        assert!(healthcheck_target("not-an-addr").is_err());

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let ok_server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = [0u8; 128];
            let _ = s.read(&mut req);
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n{\"status\":\"ok\"}")
                .unwrap();
        });
        run_healthcheck(&addr.to_string()).unwrap();
        ok_server.join().unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let err_server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = [0u8; 128];
            let _ = s.read(&mut req);
            s.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        assert!(run_healthcheck(&addr.to_string()).is_err());
        err_server.join().unwrap();
    }

    #[tokio::test]
    async fn shutdown_preserves_running_job_for_recovery_and_validates_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let st = test_state(tmp.path()).await;
        let user_docs = st.config.user_documents_dir.join("local-development-user");
        std::fs::create_dir_all(&user_docs).unwrap();
        std::fs::write(user_docs.join("plain.txt"), "not a dir").unwrap();

        // 1. Slow mock model server to verify graceful shutdown keeps job recoverable.
        let model_app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                ""
            }),
        );
        let ml = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let murl = format!("http://{}/v1", ml.local_addr().unwrap());
        let msrv = tokio::spawn(async move { axum::serve(ml, model_app).await.unwrap() });

        let u = UserIdentity {
            uid: "local-development-user".into(),
            owner: "alice".into(),
        };
        models::save(
            State(st.clone()),
            u,
            Json(models::CustomModelRequest {
                id: Some("custom:slow".into()),
                name: "Slow".into(),
                base_url: murl,
                model_id: "m".into(),
                api_key: None,
                adapter: ferryman::model_api::PromptAdapter::Generic,
                context_length: 2048,
                max_output_tokens: 768,
                concurrency: 1,
            }),
        )
        .await
        .unwrap();
        let target = models::selected(&st, "alice", "custom:slow").await.unwrap();
        let mut entry = test_entry(tmp.path().join("j-sd"), "alice", JobStatus::Queued, 100);
        entry.record.model = Some(target);
        let jid = entry.record.id;
        st.store.insert_batch(vec![entry], 10, None).await.unwrap();

        let sd = CancellationToken::new();
        let worker = tokio::spawn(runner::job_worker(st.clone(), sd.clone()));
        st.jobs.wake_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if st
                    .store
                    .get("alice".into(), jid)
                    .await
                    .unwrap()
                    .is_some_and(|e| e.record.status == JobStatus::Translating)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        sd.cancel();
        st.jobs.wake_all();
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
        let after_sd = st.store.get("alice".into(), jid).await.unwrap().unwrap();
        assert_eq!(after_sd.record.status, JobStatus::Translating);
        assert_eq!(st.store.recover_nonterminal().await.unwrap(), 1);
        assert_eq!(
            st.store
                .get("alice".into(), jid)
                .await
                .unwrap()
                .unwrap()
                .record
                .status,
            JobStatus::Queued
        );
        msrv.abort();

        // 2. HTTP validation for create_document_directory (file parent -> 400) & create_job invalid fields -> 400.
        let app = Router::new()
            .route(
                "/api/documents/directories",
                post(storage::create_document_directory),
            )
            .route("/api/jobs", post(jobs::create_job))
            .with_state(st.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let client = reqwest::Client::new();

        let dir_res = client
            .post(format!("http://{addr}/api/documents/directories"))
            .json(&json!({ "storage": "documents", "path": "plain.txt/sub" }))
            .send()
            .await
            .unwrap();
        assert_eq!(dir_res.status(), StatusCode::BAD_REQUEST);

        for (field, val) in [
            ("mode", "invalid_mode"),
            ("target", "   "),
            ("save_storage", "invalid_storage"),
        ] {
            let boundary = "ferryman-test-boundary";
            let body = format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{val}\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\r\nhi\r\n\
                 --{boundary}--\r\n"
            );
            let res = client
                .post(format!("http://{addr}/api/jobs"))
                .header(
                    "Content-Type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "field={field}");
        }
        srv.abort();
    }

    #[tokio::test]
    async fn security_and_storage_regressions() {
        let tmp = tempfile::tempdir().unwrap();
        let st = test_state(tmp.path()).await;
        let user_docs = st.config.user_documents_dir.join("local-development-user");
        std::fs::create_dir_all(&user_docs).unwrap();
        let u = http::user_identity(&axum::http::HeaderMap::new(), true).unwrap();

        // 1. Plaintext API key starting with `enc:v1:` must not brick model listing or saving.
        let cipher = store::SecretCipher::default();
        let stored_plain = cipher.encrypt("enc:v1:not-ciphertext").unwrap();
        assert_eq!(
            cipher.decrypt(&stored_plain).unwrap(),
            "enc:v1:not-ciphertext"
        );
        models::save(
            State(st.clone()),
            UserIdentity {
                uid: u.uid.clone(),
                owner: u.owner.clone(),
            },
            Json(models::CustomModelRequest {
                id: Some("custom:enc-prefix".into()),
                name: "EncPrefix".into(),
                base_url: "http://127.0.0.1:9999/v1".into(),
                model_id: "m".into(),
                api_key: Some("enc:v1:literal-key".into()),
                adapter: ferryman::model_api::PromptAdapter::Generic,
                context_length: 2048,
                max_output_tokens: 768,
                concurrency: 1,
            }),
        )
        .await
        .unwrap();
        let list_resp = models::list(
            State(st.clone()),
            UserIdentity {
                uid: u.uid.clone(),
                owner: u.owner.clone(),
            },
        )
        .await
        .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        assert_eq!(
            st.store
                .model(u.owner.clone(), "custom:enc-prefix".into())
                .await
                .unwrap()
                .unwrap()
                .api_key,
            "enc:v1:literal-key"
        );

        // 2. Reject invalid custom model IDs and blocked cloud metadata destinations.
        for bad_id in ["custom:", "custom:a/b"] {
            let err = models::save(
                State(st.clone()),
                UserIdentity {
                    uid: u.uid.clone(),
                    owner: u.owner.clone(),
                },
                Json(models::CustomModelRequest {
                    id: Some(bad_id.into()),
                    name: "Bad".into(),
                    base_url: "http://127.0.0.1:9999/v1".into(),
                    model_id: "m".into(),
                    api_key: None,
                    adapter: ferryman::model_api::PromptAdapter::Generic,
                    context_length: 2048,
                    max_output_tokens: 768,
                    concurrency: 1,
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "id={bad_id}");
        }
        for blocked_url in ["http://[fd00:ec2::254]/v1", "http://metadata.goog/v1"] {
            let err = models::save(
                State(st.clone()),
                UserIdentity {
                    uid: u.uid.clone(),
                    owner: u.owner.clone(),
                },
                Json(models::CustomModelRequest {
                    id: Some("custom:ssrf".into()),
                    name: "SSRF".into(),
                    base_url: blocked_url.into(),
                    model_id: "m".into(),
                    api_key: None,
                    adapter: ferryman::model_api::PromptAdapter::Generic,
                    context_length: 2048,
                    max_output_tokens: 768,
                    concurrency: 1,
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "url={blocked_url}");
        }

        // 3. Unicode search uses filename_lc in SQLite accurately.
        let mut ue = test_entry(tmp.path().join("j-uni"), "alice", JobStatus::Completed, 200);
        ue.record.filename = "ÜBER_文档.txt".into();
        st.store.insert_batch(vec![ue], 10, None).await.unwrap();
        let page = st
            .store
            .list_page("alice".into(), None, Some("üb".into()), None, 10)
            .await
            .unwrap();
        assert_eq!(page.jobs.len(), 1);
        assert_eq!(page.jobs[0].filename, "ÜBER_文档.txt");

        // 4. Symlinked parent directory escaping save_root is rejected by verify_safe_existing_parent.
        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("secret.txt"), "secret").unwrap();
            std::os::unix::fs::symlink(&outside, user_docs.join("escape")).unwrap();
            assert!(
                storage::verify_safe_existing_parent(
                    &user_docs,
                    &user_docs.join("escape").join("secret.txt")
                )
                .await
                .is_err()
            );
        }

        // 5. POST /api/jobs accepts save_storage=documents with empty save_path="".
        let app = Router::new()
            .route("/api/jobs", post(jobs::create_job))
            .with_state(st.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let boundary = "ferryman-root-save-boundary";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model_id\"\r\n\r\ncustom:enc-prefix\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"save_storage\"\r\n\r\ndocuments\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"save_path\"\r\n\r\n\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"root.txt\"\r\n\r\nhi\r\n\
             --{boundary}--\r\n"
        );
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/api/jobs"))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let rec: JobRecord = resp.json().await.unwrap();
        assert_eq!(rec.save_storage, Some(StorageKind::Documents));
        assert_eq!(rec.save_path.as_deref(), Some("root.bilingual.txt"));
        srv.abort();
    }
}
