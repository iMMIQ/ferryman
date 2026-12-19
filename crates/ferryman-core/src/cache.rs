//! Content-addressed on-disk translation cache (best-effort, atomic writes).

use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::PathBuf;

pub struct Cache {
    root: PathBuf,
}

impl Cache {
    pub fn open(dir: Option<PathBuf>) -> Option<Self> {
        let root = dir?;
        if std::fs::create_dir_all(&root).is_err() {
            tracing::warn!(dir = ?root, "cache dir unusable; caching disabled");
            return None;
        }
        Some(Self { root })
    }

    pub fn key(model: &str, target: &str, text: &str, scope: &str) -> String {
        let bytes = serde_json::to_vec(&(
            crate::translate::TRANSLATION_CACHE_VERSION,
            model,
            target,
            text,
            scope,
        ))
        .expect("serialize cache key");
        hex::encode(Sha256::digest(bytes))
    }

    pub async fn get(&self, key: &str) -> Option<String> {
        tokio::fs::read_to_string(self.path_of(key))
            .await
            .ok()
            .filter(|text| !text.trim().is_empty())
    }

    pub async fn put(&self, key: &str, val: &str) {
        let path = self.path_of(key);
        let bytes = val.as_bytes().to_vec();
        let res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
            std::fs::create_dir_all(parent)?;
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            file.write_all(&bytes)?;
            file.persist(path).map_err(|e| e.error)?;
            Ok(())
        })
        .await;
        if let Err(error) = res.map_err(std::io::Error::other).and_then(|r| r) {
            tracing::warn!(%error, "cache write failed");
        }
    }

    fn path_of(&self, key: &str) -> PathBuf {
        if key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            let (prefix, rest) = key.split_at(2);
            self.root.join(prefix).join(rest)
        } else {
            let hashed = hex::encode(Sha256::digest(key.as_bytes()));
            let (prefix, rest) = hashed.split_at(2);
            self.root.join(prefix).join(rest)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cache_keys_versioning_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(Some(dir.path().into())).unwrap();
        let k1 = Cache::key("m", "zh", "hello", "s1");
        let k2 = Cache::key("m", "zh", "hello", "s2");
        assert_ne!(k1, k2);
        cache.put(&k1, "   ").await;
        assert!(cache.get(&k1).await.is_none());
        cache.put(&k1, "你好").await;
        assert_eq!(cache.get(&k1).await.as_deref(), Some("你好"));

        // Non-ASCII and path-traversal keys must never panic or escape root.
        cache.put("你好", "value").await;
        assert_eq!(cache.get("你好").await.as_deref(), Some("value"));
        let p = cache.path_of("ab/etc/passwd");
        assert!(p.starts_with(dir.path()));

        // Long hex keys (> 255 bytes) and mixed-case hex keys hash safely without collision.
        let long_hex = "a".repeat(300);
        cache.put(&long_hex, "long-val").await;
        assert_eq!(cache.get(&long_hex).await.as_deref(), Some("long-val"));
        assert_ne!(cache.path_of("AABB"), cache.path_of("aabb"));
    }
}
