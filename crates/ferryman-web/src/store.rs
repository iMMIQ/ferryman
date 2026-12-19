//! SQLite single source of truth (jobs, models, receipts), AEAD API-key cipher, and sweeper.

use super::jobs::{JobPhase, JobPhaseCounts};
use super::models::{ModelInfo, StoredModel};
use super::{
    AppState, JOB_SWEEP_BATCH, JobEntry, JobRecord, JobStatus, StorageKind, now_epoch_seconds,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use ferryman::{format::OutputMode, model_api::TranslationSettings};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::{error, info, warn};
use uuid::Uuid;

const SCHEMA_VERSION: i64 = 6;
const ENC_PREFIX: &str = "enc:v1:";
const PLAIN_PREFIX: &str = "plain:v1:";
const ACTIVE_SQL: &str = "('queued','starting_model','translating','writing')";
const TERMINAL_SQL: &str = "('completed','failed','cancelled')";
pub(crate) const DEFAULT_CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub(crate) const DEFAULT_CACHE_TTL_SECONDS: u64 = 30 * 24 * 3600;

#[derive(Clone, Default)]
pub(crate) struct SecretCipher(Option<Arc<LessSafeKey>>);

impl SecretCipher {
    pub(crate) fn from_env() -> Self {
        match std::env::var("FERRYMAN_SECRET_KEY") {
            Ok(s) if !s.trim().is_empty() => Self::from_passphrase(s.trim()),
            _ => Self::default(),
        }
    }
    pub(crate) fn from_passphrase(passphrase: &str) -> Self {
        let digest = Sha256::digest(passphrase.as_bytes());
        let key = UnboundKey::new(&CHACHA20_POLY1305, &digest).unwrap();
        Self(Some(Arc::new(LessSafeKey::new(key))))
    }
    pub(crate) fn encrypt(&self, plain: &str) -> Result<String> {
        let Some(key) = self.0.as_ref().filter(|_| !plain.is_empty()) else {
            if plain.starts_with(ENC_PREFIX) || plain.starts_with(PLAIN_PREFIX) {
                return Ok(format!("{PLAIN_PREFIX}{plain}"));
            }
            return Ok(plain.into());
        };
        let mut nonce = [0u8; 12];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow!("random nonce failed"))?;
        let mut buf = plain.as_bytes().to_vec();
        key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut buf)
            .map_err(|_| anyhow!("encrypt secret failed"))?;
        Ok(format!(
            "{ENC_PREFIX}{}:{}",
            hex::encode(nonce),
            hex::encode(buf)
        ))
    }
    pub(crate) fn decrypt(&self, stored: &str) -> Result<String> {
        if let Some(rest) = stored.strip_prefix(PLAIN_PREFIX) {
            return Ok(rest.into());
        }
        let Some(rest) = stored.strip_prefix(ENC_PREFIX) else {
            return Ok(stored.into());
        };
        let key = self
            .0
            .as_ref()
            .context("FERRYMAN_SECRET_KEY is required to decrypt stored API keys")?;
        let (nh, ch) = rest.split_once(':').context("malformed encrypted secret")?;
        let mut nonce = [0u8; 12];
        hex::decode_to_slice(nh, &mut nonce).context("invalid encrypted secret nonce")?;
        let mut buf = hex::decode(ch).context("invalid encrypted secret ciphertext")?;
        let plain = key
            .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut buf)
            .map_err(|_| anyhow!("failed to decrypt secret; check FERRYMAN_SECRET_KEY"))?;
        String::from_utf8(plain.to_vec()).context("decrypted secret is not UTF-8")
    }
}

#[derive(Clone)]
pub(crate) struct JobStore {
    conn: tokio_rusqlite::Connection,
    cipher: SecretCipher,
}
#[derive(Clone, Debug)]
pub(crate) struct JobCursor {
    pub(crate) created_at: u64,
    pub(crate) id: Uuid,
}
pub(crate) struct JobPage {
    pub(crate) jobs: Vec<JobRecord>,
    pub(crate) next_cursor: Option<JobCursor>,
    pub(crate) total: usize,
    pub(crate) counts: JobPhaseCounts,
}
#[derive(Debug)]
pub(crate) enum InsertBatchError {
    AtLimit,
    Other(anyhow::Error),
}

impl From<anyhow::Error> for InsertBatchError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

pub(crate) enum RetryJobOutcome {
    Retried(Box<JobEntry>),
    NotFound,
    NotRetryable,
    AtLimit,
}
pub(crate) enum CancelOutcome {
    NotFound,
    Writing,
    Done(Box<JobRecord>),
}

impl JobStore {
    pub(crate) async fn open(path: PathBuf) -> Result<Self> {
        if let Some(p) = path.parent() {
            tokio::fs::create_dir_all(p).await?;
        }
        let conn = tokio_rusqlite::Connection::open(&path)
            .await
            .with_context(|| format!("open job database {}", path.display()))?;
        let store = Self {
            conn,
            cipher: SecretCipher::from_env(),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await?;
        }
        store.call(|c| {
            c.execute_batch("PRAGMA journal_mode=WAL;PRAGMA synchronous=NORMAL;PRAGMA foreign_keys=ON;PRAGMA busy_timeout=5000;")?;
            match c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? {
                0 => c.execute_batch(
                    "BEGIN IMMEDIATE;
                     CREATE TABLE jobs(id TEXT PRIMARY KEY NOT NULL,owner TEXT NOT NULL,status TEXT NOT NULL,
                       failed_segments INTEGER NOT NULL DEFAULT 0,created_at INTEGER NOT NULL,
                       updated_at INTEGER NOT NULL,filename_lc TEXT NOT NULL DEFAULT '',data TEXT NOT NULL);
                     CREATE INDEX jobs_owner_created_idx ON jobs(owner,created_at DESC,id DESC);
                     CREATE INDEX jobs_status_created_idx ON jobs(status,created_at,id);
                     CREATE INDEX jobs_owner_status_created_idx ON jobs(owner,status,created_at DESC,id DESC);
                     PRAGMA user_version=6;COMMIT;",
                )?,
                1..=5 => migrate_legacy_to_v6(c)?,
                SCHEMA_VERSION => {}
                v => bail!("unsupported job database schema {v}; expected {SCHEMA_VERSION}"),
            }
            let has_filename_lc: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('jobs') WHERE name='filename_lc')",
                [],
                |r| r.get(0),
            )?;
            if !has_filename_lc {
                let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute_batch(
                    "ALTER TABLE jobs ADD COLUMN filename_lc TEXT NOT NULL DEFAULT '';",
                )?;
                let mut rows_to_update = Vec::new();
                {
                    let mut st = tx.prepare("SELECT id, data FROM jobs")?;
                    let mut rows = st.query([])?;
                    while let Some(r) = rows.next()? {
                        let id: String = r.get(0)?;
                        let data: String = r.get(1)?;
                        if let Ok(entry) = serde_json::from_str::<JobEntry>(&data) {
                            rows_to_update.push((id, entry.record.filename.to_lowercase()));
                        }
                    }
                }
                for (id, lc) in rows_to_update {
                    tx.execute("UPDATE jobs SET filename_lc=?1 WHERE id=?2", params![lc, id])?;
                }
                tx.commit()?;
            }
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS model_sources(owner TEXT NOT NULL,id TEXT NOT NULL,
                   source TEXT NOT NULL,definition TEXT NOT NULL,PRIMARY KEY(owner,id));
                 CREATE TABLE IF NOT EXISTS submissions(owner TEXT NOT NULL,id TEXT NOT NULL,
                   payload TEXT NOT NULL,response TEXT NOT NULL,created_at INTEGER NOT NULL DEFAULT 0,
                   PRIMARY KEY(owner,id));",
            )?;
            let has_sub_created: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('submissions') WHERE name='created_at')",
                [],
                |r| r.get(0),
            )?;
            if !has_sub_created {
                c.execute_batch(
                    "ALTER TABLE submissions ADD COLUMN created_at INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            c.execute(
                "UPDATE submissions SET created_at=?1 WHERE created_at<=0",
                [now_epoch_seconds() as i64],
            )?;
            c.execute_batch(
                "CREATE INDEX IF NOT EXISTS submissions_created_idx ON submissions(created_at);",
            )?;
            Ok(())
        }).await?;
        Ok(store)
    }

    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.conn.call_raw(f).await.context("database worker")?
    }

    async fn tx<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
        .await
    }

    pub(crate) async fn ping(&self) -> Result<()> {
        self.call(|c| {
            ensure!(c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))? == 1);
            Ok(())
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn models(&self, owner: String) -> Result<Vec<StoredModel>> {
        let cipher = self.cipher.clone();
        self.call(move |c| {
            let mut st =
                c.prepare("SELECT definition FROM model_sources WHERE owner=?1 ORDER BY id")?;
            let rows: Vec<String> = st
                .query_map([owner], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .map(|raw| {
                    let mut m: StoredModel = serde_json::from_str(&raw)?;
                    m.api_key = cipher.decrypt(&m.api_key)?;
                    Ok(m)
                })
                .collect()
        })
        .await
    }

    pub(crate) async fn model_infos(&self, owner: String) -> Result<Vec<ModelInfo>> {
        self.call(move |c| {
            let mut st =
                c.prepare("SELECT definition FROM model_sources WHERE owner=?1 ORDER BY id")?;
            let rows: Vec<String> = st
                .query_map([owner], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .map(|raw| Ok(serde_json::from_str::<StoredModel>(&raw)?.info))
                .collect()
        })
        .await
    }

    pub(crate) async fn model(&self, owner: String, id: String) -> Result<Option<StoredModel>> {
        let cipher = self.cipher.clone();
        self.call(move |c| {
            let raw: Option<String> = c
                .query_row(
                    "SELECT definition FROM model_sources WHERE owner=?1 AND id=?2",
                    params![owner, id],
                    |r| r.get(0),
                )
                .optional()?;
            raw.map(|s| {
                let mut m: StoredModel = serde_json::from_str(&s)?;
                m.api_key = cipher.decrypt(&m.api_key)?;
                Ok(m)
            })
            .transpose()
        })
        .await
    }

    pub(crate) async fn save_custom_model(
        &self,
        owner: String,
        mut model: StoredModel,
        max_custom: usize,
    ) -> Result<bool> {
        let cipher = self.cipher.clone();
        self.tx(move |tx| {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM model_sources WHERE owner=?1 AND id=?2)",
                params![owner, model.info.target.id],
                |r| r.get(0),
            )?;
            if !exists {
                let count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM model_sources WHERE owner=?1 AND source='custom'",
                    [&owner],
                    |r| r.get(0),
                )?;
                if count as usize >= max_custom {
                    return Ok(false);
                }
            }
            model.api_key = cipher.encrypt(&model.api_key)?;
            let def = serde_json::to_string(&model)?;
            tx.execute(
                "INSERT INTO model_sources(owner,id,source,definition) VALUES (?1,?2,?3,?4)
                 ON CONFLICT(owner,id) DO UPDATE SET source=excluded.source,definition=excluded.definition",
                params![owner, model.info.target.id, model.info.source, def],
            )?;
            Ok(true)
        })
        .await
    }

    #[cfg(feature = "lazycat")]
    pub(crate) async fn save_models(
        &self,
        owner: String,
        models: Vec<StoredModel>,
        disc: bool,
        complete: bool,
    ) -> Result<()> {
        let cipher = self.cipher.clone();
        self.tx(move |tx| {
            if disc && complete {
                tx.execute("DELETE FROM model_sources WHERE owner=?1 AND source='discovered'", [&owner])?;
            }
            for mut m in models {
                m.api_key = cipher.encrypt(&m.api_key)?;
                let def = serde_json::to_string(&m)?;
                tx.execute(
                    "INSERT INTO model_sources(owner,id,source,definition) VALUES (?1,?2,?3,?4)
                     ON CONFLICT(owner,id) DO UPDATE SET source=excluded.source,definition=excluded.definition",
                    params![owner, m.info.target.id, m.info.source, def],
                )?;
            }
            Ok(())
        }).await
    }

    pub(crate) async fn delete_model(&self, owner: String, id: String) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "DELETE FROM model_sources WHERE owner=?1 AND id=?2 AND source='custom'",
                params![owner, id],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn submission(
        &self,
        owner: String,
        id: Uuid,
        payload: String,
    ) -> Result<Option<String>> {
        self.call(move |c| {
            let sql = "SELECT payload,response FROM submissions WHERE owner=?1 AND id=?2";
            let prev: Option<(String, String)> = c
                .query_row(sql, params![owner, id.to_string()], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            prev.map(|(saved, resp)| {
                ensure!(
                    saved == payload,
                    "submission id already used for another request"
                );
                Ok(resp)
            })
            .transpose()
        })
        .await
    }

    pub(crate) async fn insert_batch(
        &self,
        entries: Vec<JobEntry>,
        limit: usize,
        receipt: Option<(String, Uuid, String, String)>,
    ) -> std::result::Result<(), InsertBatchError> {
        let ok = self
            .tx(move |tx| {
                if let Some(first) = entries.first() {
                    let n = count_active_conn(tx, &first.owner)?;
                    if n.saturating_add(entries.len()) > limit {
                        return Ok(false);
                    }
                }
                for e in entries {
                    upsert_job(tx, &e)?;
                }
                if let Some((owner, id, payload, resp)) = receipt {
                    let ts = now_epoch_seconds() as i64;
                    tx.execute(
                        "INSERT INTO submissions(owner,id,payload,response,created_at) VALUES (?1,?2,?3,?4,?5)",
                        params![owner, id.to_string(), payload, resp, ts],
                    )?;
                }
                Ok(true)
            })
            .await?;
        if ok {
            Ok(())
        } else {
            Err(InsertBatchError::AtLimit)
        }
    }

    pub(crate) async fn mutate(
        &self,
        id: Uuid,
        f: impl FnOnce(&mut JobEntry) -> bool + Send + 'static,
    ) -> Result<Option<JobEntry>> {
        self.tx(move |tx| {
            let Some(mut e) = load_job(tx, None, id)? else {
                return Ok(None);
            };
            if !f(&mut e) {
                return Ok(None);
            }
            e.record.updated_at = now_epoch_seconds();
            upsert_job(tx, &e)?;
            Ok(Some(e))
        })
        .await
    }

    pub(crate) async fn recover_nonterminal(&self) -> Result<usize> {
        self.tx(|tx| {
            let mut st = tx.prepare(
                "SELECT data FROM jobs WHERE status IN ('starting_model','translating','writing')",
            )?;
            let rows: Vec<String> = st
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let now = now_epoch_seconds();
            for raw in &rows {
                let mut e: JobEntry = serde_json::from_str(raw)?;
                (e.record.status, e.record.updated_at) = (JobStatus::Queued, now);
                upsert_job(tx, &e)?;
            }
            Ok(rows.len())
        })
        .await
    }

    pub(crate) async fn claim_next(
        &self,
        busy: HashSet<PathBuf>,
        busy_ids: HashSet<Uuid>,
    ) -> Result<Option<JobEntry>> {
        self.tx(move |tx| {
            let mut st = tx.prepare(
                "SELECT id, data FROM jobs WHERE status='queued' ORDER BY created_at ASC,id ASC",
            )?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                let raw_id: String = r.get(0)?;
                let raw_data: String = r.get(1)?;
                let mut e: JobEntry = match serde_json::from_str(&raw_data) {
                    Ok(entry) => entry,
                    Err(err) => {
                        error!(id = %raw_id, %err, "skipping malformed queued job row");
                        continue;
                    }
                };
                if busy_ids.contains(&e.record.id) {
                    continue;
                }
                if !e.save_to.as_ref().is_some_and(|p| busy.contains(p)) {
                    drop(rows);
                    drop(st);
                    e.run_seq = e.run_seq.wrapping_add(1);
                    e.record.status = JobStatus::StartingModel;
                    e.record.error = None;
                    e.record.updated_at = now_epoch_seconds();
                    upsert_job(tx, &e)?;
                    return Ok(Some(e));
                }
            }
            Ok(None)
        })
        .await
    }

    pub(crate) async fn cancel(&self, owner: String, id: Uuid) -> Result<CancelOutcome> {
        self.tx(move |tx| {
            let Some(mut e) = load_job(tx, Some(&owner), id)? else {
                return Ok(CancelOutcome::NotFound);
            };
            if e.record.status.is_terminal() {
                return Ok(CancelOutcome::Done(Box::new(e.record)));
            }
            if e.record.status == JobStatus::Writing {
                return Ok(CancelOutcome::Writing);
            }
            e.record.status = JobStatus::Cancelled;
            e.record.error = None;
            e.record.updated_at = now_epoch_seconds();
            upsert_job(tx, &e)?;
            Ok(CancelOutcome::Done(Box::new(e.record)))
        })
        .await
    }

    pub(crate) async fn retry_incomplete(
        &self,
        owner: String,
        id: Uuid,
        limit: usize,
        hash: Option<String>,
    ) -> Result<RetryJobOutcome> {
        self.tx(move |tx| {
            let Some(mut e) = load_job(tx, Some(&owner), id)? else {
                return Ok(RetryJobOutcome::NotFound);
            };
            let ok = matches!(e.record.status, JobStatus::Failed | JobStatus::Cancelled)
                || (e.record.status == JobStatus::Completed && e.record.failed_segments > 0);
            if !ok {
                return Ok(RetryJobOutcome::NotRetryable);
            }
            if count_active_conn(tx, &owner)? >= limit {
                return Ok(RetryJobOutcome::AtLimit);
            }
            let now = now_epoch_seconds();
            e.run_seq = e.run_seq.wrapping_add(1);
            e.retry_base_hash = hash;
            e.record.status = JobStatus::Queued;
            (
                e.record.total,
                e.record.completed,
                e.record.translated,
                e.record.failed_segments,
            ) = (0, 0, 0, 0);
            (
                e.record.error,
                e.record.result_available,
                e.record.created_at,
                e.record.updated_at,
            ) = (None, false, now, now);
            upsert_job(tx, &e)?;
            Ok(RetryJobOutcome::Retried(Box::new(e)))
        })
        .await
    }

    pub(crate) async fn get(&self, owner: String, id: Uuid) -> Result<Option<JobEntry>> {
        self.call(move |c| load_job(c, Some(&owner), id)).await
    }

    pub(crate) async fn list_page(
        &self,
        owner: String,
        phase: Option<JobPhase>,
        query: Option<String>,
        cursor: Option<JobCursor>,
        limit: usize,
    ) -> Result<JobPage> {
        self.call(move |c| {
            let like = query.as_deref().map(escape_like_pattern);
            let q_sql = if like.is_some() {
                " AND filename_lc LIKE ?2 ESCAPE '\\'"
            } else {
                ""
            };
            let counts_sql = format!(
                "SELECT COUNT(*),
                        COALESCE(SUM(CASE WHEN status='queued' THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN status IN ('starting_model','translating','writing') THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN status='completed' AND failed_segments=0 THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN status='completed' AND failed_segments>0 THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN status='cancelled' THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN status='failed' THEN 1 ELSE 0 END),0)
                 FROM jobs WHERE owner=?1{q_sql}"
            );
            let counts = if let Some(ref pat) = like {
                c.query_row(&counts_sql, params![owner, pat], row_to_counts)?
            } else {
                c.query_row(&counts_sql, params![owner], row_to_counts)?
            };
            let total = match phase {
                None => counts.all,
                Some(JobPhase::Queued) => counts.queued,
                Some(JobPhase::InProgress) => counts.in_progress,
                Some(JobPhase::Completed) => counts.completed,
                Some(JobPhase::Partial) => counts.partial,
                Some(JobPhase::Cancelled) => counts.cancelled,
                Some(JobPhase::Failed) => counts.failed,
            };
            let f = phase.map(JobPhase::sql_filter).unwrap_or_default();
            let (cts, cid) = (
                cursor.as_ref().map(|x| x.created_at as i64),
                cursor.as_ref().map(|x| x.id.to_string()),
            );
            let mut jobs: Vec<JobRecord> = if let Some(ref pat) = like {
                let sql = format!(
                    "SELECT data FROM jobs WHERE owner=?1{f} AND filename_lc LIKE ?2 ESCAPE '\\' AND (?3 IS NULL OR created_at<?3 OR (created_at=?3 AND id<?4)) ORDER BY created_at DESC,id DESC LIMIT ?5"
                );
                let mut st = c.prepare(&sql)?;
                st.query_map(params![owner, pat, cts, cid, (limit + 1) as i64], |r| r.get::<_, String>(0))?
                    .map(|raw| Ok(serde_json::from_str::<JobEntry>(&raw?)?.record))
                    .collect::<Result<_>>()?
            } else {
                let sql = format!(
                    "SELECT data FROM jobs WHERE owner=?1{f} AND (?2 IS NULL OR created_at<?2 OR (created_at=?2 AND id<?3)) ORDER BY created_at DESC,id DESC LIMIT ?4"
                );
                let mut st = c.prepare(&sql)?;
                st.query_map(params![owner, cts, cid, (limit + 1) as i64], |r| r.get::<_, String>(0))?
                    .map(|raw| Ok(serde_json::from_str::<JobEntry>(&raw?)?.record))
                    .collect::<Result<_>>()?
            };
            let more = jobs.len() > limit;
            jobs.truncate(limit);
            let next_cursor = more
                .then(|| jobs.last())
                .flatten()
                .map(|j| JobCursor { created_at: j.created_at, id: j.id });
            Ok(JobPage { jobs, next_cursor, total, counts })
        })
        .await
    }

    pub(crate) async fn list_active(&self, owner: String) -> Result<Vec<JobRecord>> {
        self.call(move |c| {
            let sql = format!("SELECT data FROM jobs WHERE owner=?1 AND status IN {ACTIVE_SQL} ORDER BY created_at DESC,id DESC");
            let mut st = c.prepare(&sql)?;
            st.query_map([owner], |r| r.get::<_, String>(0))?.map(|raw| Ok(serde_json::from_str::<JobEntry>(&raw?)?.record)).collect()
        }).await
    }

    pub(crate) async fn count_active(&self, owner: String) -> Result<usize> {
        self.call(move |c| count_active_conn(c, &owner)).await
    }

    pub(crate) async fn delete_terminal(&self, owner: String, id: Uuid) -> Result<bool> {
        self.call(move |c| {
            let sql =
                format!("DELETE FROM jobs WHERE id=?1 AND owner=?2 AND status IN {TERMINAL_SQL}");
            Ok(c.execute(&sql, params![id.to_string(), owner])? == 1)
        })
        .await
    }

    pub(crate) async fn delete_expired_terminal(
        &self,
        owner: String,
        id: Uuid,
        cutoff: u64,
    ) -> Result<bool> {
        self.call(move |c| {
            let sql = format!(
                "DELETE FROM jobs WHERE id=?1 AND owner=?2 AND status IN {TERMINAL_SQL} AND updated_at<?3"
            );
            Ok(c.execute(&sql, params![id.to_string(), owner, cutoff as i64])? == 1)
        })
        .await
    }

    pub(crate) async fn expired_terminal(
        &self,
        cutoff: u64,
        limit: usize,
    ) -> Result<Vec<JobEntry>> {
        self.call(move |c| {
            let sql = format!("SELECT data FROM jobs WHERE status IN {TERMINAL_SQL} AND updated_at<?1 ORDER BY updated_at ASC,id ASC LIMIT ?2");
            let mut st = c.prepare(&sql)?;
            st.query_map(params![cutoff as i64, limit as i64], |r| r.get::<_, String>(0))?.map(|raw| Ok(serde_json::from_str(&raw?)?)).collect()
        }).await
    }

    pub(crate) async fn delete_expired_submissions(&self, cutoff: u64) -> Result<usize> {
        self.call(move |c| {
            Ok(c.execute(
                "DELETE FROM submissions WHERE created_at>0 AND created_at<?1",
                [cutoff as i64],
            )?)
        })
        .await
    }
}

fn load_job(conn: &Connection, owner: Option<&str>, id: Uuid) -> Result<Option<JobEntry>> {
    let id_s = id.to_string();
    let raw: Option<String> = match owner {
        Some(o) => conn
            .query_row(
                "SELECT data FROM jobs WHERE id=?1 AND owner=?2",
                params![id_s, o],
                |r| r.get(0),
            )
            .optional()?,
        None => conn
            .query_row("SELECT data FROM jobs WHERE id=?1", [id_s], |r| r.get(0))
            .optional()?,
    };
    raw.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
}

fn count_active_conn(conn: &Connection, owner: &str) -> Result<usize> {
    let sql = format!("SELECT COUNT(*) FROM jobs WHERE owner=?1 AND status IN {ACTIVE_SQL}");
    Ok(conn.query_row(&sql, [owner], |r| r.get::<_, i64>(0))? as usize)
}

fn upsert_job(conn: &Connection, e: &JobEntry) -> Result<()> {
    let (r, data) = (&e.record, serde_json::to_string(e)?);
    let filename_lc = r.filename.to_lowercase();
    let sql = "INSERT INTO jobs(id,owner,status,failed_segments,created_at,updated_at,filename_lc,data) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
               ON CONFLICT(id) DO UPDATE SET status=excluded.status,failed_segments=excluded.failed_segments,
               created_at=excluded.created_at,updated_at=excluded.updated_at,filename_lc=excluded.filename_lc,data=excluded.data";
    conn.execute(
        sql,
        params![
            r.id.to_string(),
            e.owner,
            r.status.as_str(),
            r.failed_segments as i64,
            r.created_at as i64,
            r.updated_at as i64,
            filename_lc,
            data
        ],
    )?;
    Ok(())
}

fn migrate_legacy_to_v6(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_model_json: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('jobs') WHERE name='model_json')",
        [],
        |r| r.get(0),
    )?;
    let st_kind = |s: Option<String>| match s.as_deref() {
        Some("documents") => Some(StorageKind::Documents),
        Some("remote_fs") => Some(StorageKind::RemoteFs),
        _ => None,
    };
    let mut entries = Vec::new();
    {
        let mut st = tx.prepare("SELECT * FROM jobs")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let status = match r.get::<_, String>("status")?.as_str() {
                "queued" => JobStatus::Queued,
                "starting_model" => JobStatus::StartingModel,
                "translating" => JobStatus::Translating,
                "writing" => JobStatus::Writing,
                "completed" => JobStatus::Completed,
                "failed" => JobStatus::Failed,
                _ => JobStatus::Cancelled,
            };
            let model = if has_model_json {
                r.get::<_, Option<String>>("model_json")?
                    .and_then(|s| serde_json::from_str(&s).ok())
            } else {
                None
            };
            let settings = TranslationSettings {
                batch_size: r.get::<_, i64>("batch_size")? as usize,
                context_segments: r.get::<_, i64>("context_segments")? as usize,
                cache_enabled: r.get::<_, i64>("cache_enabled")? != 0,
            };
            entries.push(JobEntry {
                owner: r.get("owner")?,
                dir: PathBuf::from(r.get::<_, String>("job_dir")?),
                input: PathBuf::from(r.get::<_, String>("input_path")?),
                output: PathBuf::from(r.get::<_, String>("output_path")?),
                save_to: r.get::<_, Option<String>>("save_to")?.map(PathBuf::from),
                save_root: r.get::<_, Option<String>>("save_root")?.map(PathBuf::from),
                overwrite: r.get::<_, i64>("overwrite")? != 0,
                retry_base_hash: None,
                run_seq: 0,
                record: JobRecord {
                    id: Uuid::parse_str(&r.get::<_, String>("id")?)?,
                    filename: r.get("filename")?,
                    model,
                    target: r.get("target_language")?,
                    mode: r
                        .get::<_, String>("output_mode")?
                        .parse()
                        .unwrap_or(OutputMode::Bilingual),
                    status,
                    total: r.get::<_, i64>("total")? as usize,
                    completed: r.get::<_, i64>("completed")? as usize,
                    translated: r.get::<_, i64>("translated")? as usize,
                    failed_segments: r.get::<_, i64>("failed_segments")? as usize,
                    error: r.get("error")?,
                    settings,
                    result_available: r.get::<_, i64>("result_available")? != 0,
                    source_path: r.get("source_path")?,
                    source_storage: st_kind(r.get("source_storage")?),
                    save_path: r.get("save_path")?,
                    save_storage: st_kind(r.get("save_storage")?),
                    created_at: r.get::<_, i64>("created_at")? as u64,
                    updated_at: r.get::<_, i64>("updated_at")? as u64,
                },
            });
        }
    }
    tx.execute_batch(
        "DROP TABLE jobs;
         CREATE TABLE jobs(id TEXT PRIMARY KEY NOT NULL,owner TEXT NOT NULL,status TEXT NOT NULL,
           failed_segments INTEGER NOT NULL DEFAULT 0,created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL,filename_lc TEXT NOT NULL DEFAULT '',data TEXT NOT NULL);
         CREATE INDEX jobs_owner_created_idx ON jobs(owner,created_at DESC,id DESC);
         CREATE INDEX jobs_status_created_idx ON jobs(status,created_at,id);
         CREATE INDEX jobs_owner_status_created_idx ON jobs(owner,status,created_at DESC,id DESC);
         PRAGMA user_version=6;",
    )?;
    for e in entries {
        upsert_job(&tx, &e)?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) async fn sweep_terminal_jobs(state: &AppState, retention: Duration) {
    let cutoff = now_epoch_seconds().saturating_sub(retention.as_secs());
    let mut swept = 0usize;
    loop {
        let expired = match state.store.expired_terminal(cutoff, JOB_SWEEP_BATCH).await {
            Ok(v) if !v.is_empty() => v,
            Ok(_) => break,
            Err(e) => {
                error!(%e, "list expired terminal jobs");
                return;
            }
        };
        let (n, mut removed) = (expired.len(), 0usize);
        for cand in expired {
            if state.running.lock().await.contains_key(&cand.record.id) {
                continue;
            }
            let deleted = match state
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
            state.events.emit_deleted(&cand.owner, cand.record.id);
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
    sweep_expired_submissions(state, retention).await;
}

pub(crate) async fn sweep_expired_submissions(state: &AppState, retention: Duration) {
    let cutoff = now_epoch_seconds().saturating_sub(retention.as_secs());
    if let Some(n) = state
        .store
        .delete_expired_submissions(cutoff)
        .await
        .ok()
        .filter(|&n| n > 0)
    {
        info!(submissions = n, "swept expired submission receipts");
    }
}

pub(crate) async fn evict_user_caches(data_dir: &Path, max_bytes: u64, ttl: Duration) {
    let users = data_dir.join("users");
    let _ = tokio::task::spawn_blocking(move || {
        let Ok(rd) = std::fs::read_dir(&users) else {
            return;
        };
        let now = SystemTime::now();
        for dir in rd
            .flatten()
            .map(|u| u.path().join("cache"))
            .filter(|d| d.is_dir())
        {
            let n = evict_cache_dir(&dir, max_bytes, ttl, now);
            if n > 0 {
                info!(dir = %dir.display(), files = n, "evicted user cache entries");
            }
        }
    })
    .await;
}

pub(crate) fn evict_cache_dir(
    cache_dir: &Path,
    max_bytes: u64,
    ttl: Duration,
    now: SystemTime,
) -> usize {
    let cutoff = (!ttl.is_zero()).then(|| now.checked_sub(ttl)).flatten();
    let (mut entries, mut removed) = (Vec::new(), 0usize);
    let walker = walkdir::WalkDir::new(cache_dir)
        .min_depth(1)
        .max_depth(3)
        .follow_links(false);
    for e in walker
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
    {
        let Ok(m) = e.metadata() else { continue };
        let mt = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if cutoff.is_some_and(|c| mt < c) {
            removed += usize::from(std::fs::remove_file(e.path()).is_ok());
        } else {
            entries.push((e.into_path(), m.len(), mt));
        }
    }
    if max_bytes > 0 {
        let mut total: u64 = entries.iter().map(|(_, l, _)| *l).sum();
        if total > max_bytes {
            entries.sort_by_key(|(_, _, mt)| *mt);
            for (p, l, _) in entries {
                if total <= max_bytes {
                    break;
                }
                if std::fs::remove_file(&p).is_ok() {
                    total = total.saturating_sub(l);
                    removed += 1;
                }
            }
        }
    }
    removed
}

fn escape_like_pattern(q: &str) -> String {
    let mut out = String::with_capacity(q.len() + 2);
    out.push('%');
    for ch in q.to_lowercase().chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

fn row_to_counts(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobPhaseCounts> {
    Ok(JobPhaseCounts {
        all: r.get::<_, i64>(0)? as usize,
        queued: r.get::<_, i64>(1)? as usize,
        in_progress: r.get::<_, i64>(2)? as usize,
        completed: r.get::<_, i64>(3)? as usize,
        partial: r.get::<_, i64>(4)? as usize,
        cancelled: r.get::<_, i64>(5)? as usize,
        failed: r.get::<_, i64>(6)? as usize,
    })
}
