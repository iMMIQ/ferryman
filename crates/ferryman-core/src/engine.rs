//! Cached translation of format-independent units through OpenAI-compatible HTTP APIs.

use crate::cache::Cache;
use crate::format::SegmentId;
use crate::model_api::{ModelTarget, RequestLimit};
use crate::translate::{self, ChatClient};
use anyhow::Result;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use std::sync::Arc;
use std::time::Duration;

/// Install the process-wide `ring` crypto provider for `rustls` (idempotent).
/// Sharing `ring` with `ferryman-web`'s AEAD cipher avoids compiling a second
/// native C/ASM cryptography stack (`aws-lc-sys`).
pub fn ensure_tls_provider() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub fn build_translation_client(
    timeout: Duration,
    bearer_token: Option<&str>,
) -> Result<reqwest::Client> {
    ensure_tls_provider();
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(token) = bearer_token.map(str::trim).filter(|t| !t.is_empty()) {
        let mut headers = HeaderMap::new();
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
        builder = builder.default_headers(headers);
    }
    Ok(builder.build()?)
}

fn cache_scope(endpoint: &str, cues: &[&str], context: &[&str], index: Option<usize>) -> String {
    serde_json::to_string(&(endpoint.trim_end_matches('/'), index, cues, context))
        .expect("serialize translation scope")
}

pub struct Engine {
    client: reqwest::Client,
    model_target: ModelTarget,
    target: String,
    cache: Option<Cache>,
    checkpoint: Option<Cache>,
    api_key: Option<String>,
    request_limit: Option<Arc<RequestLimit>>,
}

#[derive(Clone, Debug)]
pub enum Unit {
    Single {
        id: SegmentId,
        text: String,
    },
    Batch {
        ids: Vec<SegmentId>,
        cues: Vec<String>,
        context: Vec<String>,
    },
}

impl Unit {
    pub fn attempted(&self) -> usize {
        match self {
            Unit::Single { .. } => 1,
            Unit::Batch { cues, .. } => cues.len(),
        }
    }
}

#[derive(Debug)]
pub struct UnitDone {
    pub attempted: usize,
    pub pairs: Vec<(SegmentId, String)>,
}

impl Engine {
    pub fn new(
        client: reqwest::Client,
        model_target: ModelTarget,
        target: String,
        cache: Option<Cache>,
    ) -> Self {
        Self {
            client,
            model_target,
            target,
            cache,
            checkpoint: None,
            api_key: None,
            request_limit: None,
        }
    }

    pub fn with_api_key(mut self, api_key: Option<String>) -> Self {
        self.api_key = api_key.filter(|k| !k.is_empty());
        self
    }

    pub fn with_request_limit(mut self, limit: Arc<RequestLimit>) -> Self {
        self.request_limit = Some(limit);
        self
    }

    pub fn with_checkpoint(mut self, checkpoint: Option<Cache>) -> Self {
        self.checkpoint = checkpoint;
        self
    }

    pub fn concurrency(&self) -> usize {
        self.model_target.concurrency
    }

    async fn cached(&self, key: &str) -> Option<String> {
        if let Some(cp) = &self.checkpoint
            && let Some(v) = cp.get(key).await
        {
            return Some(v);
        }
        let v = self.cache.as_ref()?.get(key).await?;
        if let Some(cp) = &self.checkpoint {
            cp.put(key, &v).await;
        }
        Some(v)
    }

    async fn remember(&self, key: &str, value: &str) {
        for store in [&self.checkpoint, &self.cache].into_iter().flatten() {
            store.put(key, value).await;
        }
    }

    pub async fn exec_unit(&self, unit: Unit) -> UnitDone {
        let client = ChatClient {
            client: &self.client,
            target: &self.model_target,
            api_key: self.api_key.as_deref(),
            limit: self.request_limit.as_ref(),
        };
        let single = matches!(unit, Unit::Single { .. });
        let (ids, cues, context) = match unit {
            Unit::Single { id, text } => (vec![id], vec![text], vec![]),
            Unit::Batch { ids, cues, context } => (ids, cues, context),
        };
        let attempted = cues.len();
        let cue_refs: Vec<_> = cues.iter().map(String::as_str).collect();
        let ctx_refs: Vec<_> = context.iter().map(String::as_str).collect();
        let has_cache = self.cache.is_some() || self.checkpoint.is_some();
        let keys: Vec<_> = cues
            .iter()
            .enumerate()
            .map(|(i, text)| {
                has_cache.then(|| {
                    let scope = if single {
                        cache_scope(&self.model_target.base_url, &[], &[], None)
                    } else {
                        cache_scope(&self.model_target.base_url, &cue_refs, &ctx_refs, Some(i))
                    };
                    let scope = format!("{}:{scope}", self.model_target.cache_identity());
                    Cache::key(&self.model_target.model_id, &self.target, text, &scope)
                })
            })
            .collect();

        let mut results = Vec::with_capacity(attempted);
        for key in &keys {
            results.push(match key {
                Some(k) => self.cached(k).await,
                None => None,
            });
        }
        let misses: Vec<_> = (0..attempted).filter(|&i| results[i].is_none()).collect();
        if !misses.is_empty() {
            let translations = if single {
                let res = translate::translate_using(&client, &cues[0], &self.target).await;
                if let Err(error) = &res {
                    tracing::warn!(segment = ids[0], %error, "segment translation failed");
                }
                vec![res.ok()]
            } else {
                let texts: Vec<_> = misses.iter().map(|&i| cue_refs[i]).collect();
                translate::translate_batch_using(&client, &texts, &ctx_refs, &self.target).await
            };
            for (i, tr) in misses.into_iter().zip(translations) {
                if let Some(tr) = tr {
                    if let Some(key) = &keys[i] {
                        self.remember(key, &tr).await;
                    }
                    results[i] = Some(tr);
                }
            }
        }
        UnitDone {
            attempted,
            pairs: ids
                .into_iter()
                .zip(results)
                .filter_map(|(id, t)| t.map(|t| (id, t)))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_scope_distinguishes_context_neighbors_and_position() {
        let a = cache_scope("http://a/v1/", &["hi", "bye"], &["ctx"], Some(0));
        let b = cache_scope("http://a/v1", &["hi", "bye"], &["ctx"], Some(1));
        let c = cache_scope("http://a/v1", &["hi", "bye"], &[], Some(0));
        let s = cache_scope("http://a/v1", &[], &[], None);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, s);
    }
}
