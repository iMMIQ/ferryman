//! User storage roots, safe subtree confinement, SHA-256 hashing, and document listing API.

use super::{AppError, AppResult, AppState, Config, UserIdentity};
use anyhow::{Context, Result, bail, ensure};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use ferryman::format::Format;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Component, Path as FsPath, PathBuf};
use tokio::io::AsyncReadExt;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub(crate) enum StorageKind {
    Documents,
    RemoteFs,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub(crate) enum SaveStrategy {
    SiblingSuffix,
    SiblingOverwrite,
    #[default]
    Directory,
}

#[derive(Deserialize)]
pub(super) struct DocumentQuery {
    storage: StorageKind,
    #[serde(default)]
    path: String,
}
#[derive(Deserialize)]
pub(super) struct CreateDirectoryRequest {
    storage: StorageKind,
    path: String,
}
#[derive(Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub(crate) enum DocumentKind {
    Directory,
    File,
}
#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct DocumentEntry {
    name: String,
    path: String,
    kind: DocumentKind,
    supported: bool,
    size: Option<u64>,
}
#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct DocumentListing {
    path: String,
    parent: Option<String>,
    entries: Vec<DocumentEntry>,
}

pub(crate) fn normalize_relative_path(value: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for c in FsPath::new(value).components() {
        match c {
            Component::Normal(p) if !p.is_empty() => out.push(p),
            Component::CurDir => {}
            _ => bail!("invalid document path"),
        }
    }
    Ok(out)
}

pub(crate) fn path_for_api(path: &FsPath) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) async fn resolve_storage_path(
    config: &Config,
    identity: &UserIdentity,
    storage: StorageKind,
    value: &str,
) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let rel = normalize_relative_path(value)?;
    let base = match storage {
        StorageKind::Documents => &config.user_documents_dir,
        StorageKind::RemoteFs => &config.remote_fs_dir,
    };
    let mount = tokio::fs::canonicalize(base)
        .await
        .context("storage mount is unavailable")?;
    let user = tokio::fs::canonicalize(mount.join(&identity.uid))
        .await
        .context("user storage is unavailable")?;
    ensure!(
        user.starts_with(&mount),
        "user storage escapes its mounted directory"
    );
    let cand = tokio::fs::canonicalize(user.join(&rel))
        .await
        .with_context(|| format!("open storage path {}", path_for_api(&rel)))?;
    ensure!(
        cand.starts_with(&user),
        "storage path escapes its mounted directory"
    );
    Ok((user, cand, rel))
}

pub(crate) async fn ensure_safe_output_parent(root: &FsPath, target: &FsPath) -> Result<PathBuf> {
    let root = tokio::fs::canonicalize(root).await?;
    let rel = target
        .parent()
        .context("output path has no parent")?
        .strip_prefix(&root)
        .context("output path escapes the user directory")?;
    let mut cur = root.clone();
    for comp in rel.components() {
        let Component::Normal(part) = comp else {
            bail!("invalid output directory")
        };
        let next = cur.join(part);
        match tokio::fs::create_dir(&next).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let m = tokio::fs::symlink_metadata(&next).await?;
                ensure!(
                    m.is_dir() && !m.file_type().is_symlink(),
                    "output parent is not a safe directory"
                );
            }
            Err(e) => return Err(e.into()),
        }
        cur = tokio::fs::canonicalize(&next).await?;
        ensure!(
            cur.starts_with(&root),
            "output directory escapes the user directory"
        );
    }
    Ok(cur)
}

pub(crate) async fn verify_safe_existing_parent(
    root: &FsPath,
    target: &FsPath,
) -> Result<Option<PathBuf>> {
    let root = tokio::fs::canonicalize(root).await?;
    let rel = target
        .parent()
        .context("output path has no parent")?
        .strip_prefix(&root)
        .context("output path escapes the user directory")?;
    let mut cur = root.clone();
    for comp in rel.components() {
        let Component::Normal(part) = comp else {
            bail!("invalid output directory")
        };
        let next = cur.join(part);
        match tokio::fs::symlink_metadata(&next).await {
            Ok(m) => {
                ensure!(
                    m.is_dir() && !m.file_type().is_symlink(),
                    "output parent is not a safe directory"
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        cur = tokio::fs::canonicalize(&next).await?;
        ensure!(
            cur.starts_with(&root),
            "output directory escapes the user directory"
        );
    }
    Ok(Some(cur))
}

pub(crate) async fn file_sha256(path: &FsPath) -> Result<String> {
    let (mut file, mut hasher, mut buf) = (
        tokio::fs::File::open(path).await?,
        Sha256::new(),
        [0u8; 64 * 1024],
    );
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

pub(super) async fn list_documents(
    State(s): State<AppState>,
    id: UserIdentity,
    Query(q): Query<DocumentQuery>,
) -> AppResult {
    normalize_relative_path(&q.path).map_err(AppError::bad)?;
    let (_, dir, rel) = resolve_storage_path(&s.config, &id, q.storage, &q.path)
        .await
        .map_err(AppError::not_found)?;
    if !tokio::fs::metadata(&dir)
        .await
        .map_err(AppError::not_found)?
        .is_dir()
    {
        return Err(AppError::bad("document path is not a directory"));
    }
    let mut rd = tokio::fs::read_dir(&dir)
        .await
        .map_err(|e| AppError::new(StatusCode::FORBIDDEN, e.to_string()))?;
    let mut entries = Vec::new();
    while let Some(e) = rd.next_entry().await.map_err(AppError::internal)? {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(m) = tokio::fs::symlink_metadata(e.path()).await else {
            continue;
        };
        if m.file_type().is_symlink() || (!m.is_dir() && !m.is_file()) {
            continue;
        }
        entries.push(DocumentEntry {
            path: path_for_api(&rel.join(&name)),
            supported: m.is_file() && Format::from_path(&e.path()).is_ok(),
            size: m.is_file().then_some(m.len()),
            kind: if m.is_dir() {
                DocumentKind::Directory
            } else {
                DocumentKind::File
            },
            name,
        });
    }
    entries.sort_by(|a, b| {
        (a.kind != DocumentKind::Directory, a.name.to_lowercase())
            .cmp(&(b.kind != DocumentKind::Directory, b.name.to_lowercase()))
    });
    let parent = rel
        .parent()
        .map(path_for_api)
        .filter(|_| !rel.as_os_str().is_empty());
    Ok(Json(DocumentListing {
        path: path_for_api(&rel),
        parent,
        entries,
    })
    .into_response())
}

pub(super) async fn create_document_directory(
    State(s): State<AppState>,
    id: UserIdentity,
    Json(r): Json<CreateDirectoryRequest>,
) -> AppResult {
    let rel = normalize_relative_path(&r.path)
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| AppError::bad("folder name is required"))?;
    let name = rel
        .file_name()
        .ok_or_else(|| AppError::bad("invalid folder name"))?;
    let name_str = name.to_string_lossy();
    if name_str.starts_with('.') || name_str.chars().any(char::is_control) {
        return Err(AppError::bad("invalid folder name"));
    }
    let parent_rel = rel.parent().unwrap_or_else(|| FsPath::new(""));
    let (root, parent, _) =
        resolve_storage_path(&s.config, &id, r.storage, &path_for_api(parent_rel))
            .await
            .map_err(AppError::not_found)?;
    if !tokio::fs::metadata(&parent)
        .await
        .map_err(AppError::not_found)?
        .is_dir()
    {
        return Err(AppError::bad("parent path is not a directory"));
    }
    let dest = parent.join(name);
    match tokio::fs::create_dir(&dest).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(AppError::conflict("folder already exists"));
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidFilename
            ) =>
        {
            return Err(AppError::bad("invalid folder name"));
        }
        Err(e) => return Err(AppError::internal(e)),
    }
    if !tokio::fs::canonicalize(&dest)
        .await
        .is_ok_and(|p| p.starts_with(&root))
    {
        let _ = tokio::fs::remove_dir(&dest).await;
        return Err(AppError::bad("folder escapes the user directory"));
    }
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "path": path_for_api(&rel) })),
    )
        .into_response())
}
