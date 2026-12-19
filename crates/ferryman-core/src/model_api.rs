//! OpenAI-compatible model targets, translation settings, and shared concurrency limits.

use crate::error::CoreError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub const DEFAULT_BATCH_SIZE: usize = 25;
pub const DEFAULT_CONTEXT_SEGMENTS: usize = 5;
pub const DEFAULT_REQUEST_TIMEOUT_SECONDS: u64 = 180;
pub const MAX_WEB_BATCH_SIZE: usize = 100;
pub const MAX_WEB_CONTEXT_SEGMENTS: usize = 50;
pub const MAX_CONCURRENCY: usize = 256;

fn default_batch_size() -> usize {
    DEFAULT_BATCH_SIZE
}
fn default_context_segments() -> usize {
    DEFAULT_CONTEXT_SEGMENTS
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct TranslationSettings {
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    #[serde(default = "default_context_segments")]
    pub context_segments: usize,
    #[serde(default = "default_true")]
    pub cache_enabled: bool,
}

impl Default for TranslationSettings {
    fn default() -> Self {
        Self {
            batch_size: DEFAULT_BATCH_SIZE,
            context_segments: DEFAULT_CONTEXT_SEGMENTS,
            cache_enabled: true,
        }
    }
}

impl TranslationSettings {
    pub fn validate_for_web(self) -> Result<Self, CoreError> {
        if !(1..=MAX_WEB_BATCH_SIZE).contains(&self.batch_size) {
            return Err(CoreError::InvalidSettings(format!(
                "batch size must be between 1 and {MAX_WEB_BATCH_SIZE}"
            )));
        }
        if self.context_segments > MAX_WEB_CONTEXT_SEGMENTS {
            return Err(CoreError::InvalidSettings(format!(
                "context segments must be between 0 and {MAX_WEB_CONTEXT_SEGMENTS}"
            )));
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum PromptAdapter {
    #[default]
    #[cfg_attr(feature = "cli", value(name = "generic"))]
    Generic,
    #[cfg_attr(feature = "cli", value(name = "index-translate"))]
    IndexTranslate,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct ModelTarget {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub model_id: String,
    pub adapter: PromptAdapter,
    pub context_length: u32,
    pub max_output_tokens: u32,
    pub concurrency: usize,
}

impl ModelTarget {
    pub fn from_endpoint(endpoint: &str, model_id: &str, concurrency: usize) -> Self {
        let base_url = normalize_base_url(endpoint)
            .unwrap_or_else(|_| endpoint.trim_end_matches('/').to_string());
        Self {
            id: format!("endpoint:{model_id}"),
            name: model_id.to_string(),
            base_url,
            model_id: model_id.to_string(),
            adapter: PromptAdapter::Generic,
            context_length: 8192,
            max_output_tokens: 4096,
            concurrency,
        }
    }

    pub fn validate(&mut self) -> Result<(), CoreError> {
        self.base_url = normalize_base_url(&self.base_url)?;
        self.model_id = self.model_id.trim().to_string();
        self.name = self.name.trim().to_string();
        if self.model_id.is_empty() || self.model_id.len() > 512 {
            return Err(CoreError::InvalidModelConfig("请填写有效的模型 ID".into()));
        }
        if self.name.is_empty() || self.name.len() > 512 {
            return Err(CoreError::InvalidModelConfig("请填写模型名称".into()));
        }
        if !(512..=2_000_000).contains(&self.context_length)
            || self.max_output_tokens == 0
            || self.max_output_tokens > self.context_length / 2
        {
            return Err(CoreError::InvalidModelConfig(
                "上下文至少为 512 tokens，输出上限须大于 0 且不超过上下文的一半".into(),
            ));
        }
        if self.concurrency == 0 || self.concurrency > MAX_CONCURRENCY {
            return Err(CoreError::InvalidModelConfig(format!(
                "并发上限须在 1 到 {MAX_CONCURRENCY} 之间"
            )));
        }
        Ok(())
    }

    pub fn prompt_char_budget(&self) -> usize {
        (self.context_length.saturating_sub(self.max_output_tokens) as usize / 2)
            .saturating_sub(256)
            .max(128)
    }

    pub fn cache_identity(&self) -> String {
        format!(
            "chat-adapter-v1:{:?}:{}:{}",
            self.adapter, self.context_length, self.max_output_tokens
        )
    }
}

type ModelLimitMap = HashMap<(String, String), (usize, Arc<Semaphore>)>;

#[derive(Default)]
pub struct RequestLimits {
    models: Mutex<ModelLimitMap>,
}

impl RequestLimits {
    pub fn for_model(&self, target: &ModelTarget, limit: usize) -> Arc<Semaphore> {
        let limit = limit.clamp(1, MAX_CONCURRENCY);
        let mut models = self.models.lock().expect("request limit registry");
        let key = (target.base_url.clone(), target.model_id.clone());
        if let Some((cur, sem)) = models.get_mut(&key) {
            if *cur == limit {
                return sem.clone();
            }
            if Arc::strong_count(sem) > 1 {
                if limit > *cur {
                    sem.add_permits(limit - *cur);
                    *cur = limit;
                } else {
                    let removed = sem.forget_permits(*cur - limit);
                    *cur -= removed;
                }
                return sem.clone();
            }
        }
        if models.len() >= 256 {
            models.retain(|_, (_, sem)| Arc::strong_count(sem) > 1);
        }
        let sem = Arc::new(Semaphore::new(limit));
        models.insert(key, (limit, sem.clone()));
        sem
    }
}

pub async fn acquire_limit(limit: &Arc<Semaphore>) -> OwnedSemaphorePermit {
    limit
        .clone()
        .acquire_owned()
        .await
        .expect("request limit semaphore stays open")
}

pub fn normalize_base_url(value: &str) -> Result<String, CoreError> {
    let mut url =
        reqwest::Url::parse(value.trim()).map_err(|e| CoreError::InvalidUrl(e.to_string()))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(CoreError::InvalidUrl(
            "API 地址须为 HTTP(S) URL，不能包含账号、密码、查询参数或片段".into(),
        ));
    }
    let raw_path = url.path().trim_end_matches('/');
    let path = match raw_path.strip_suffix("/chat/completions") {
        Some("") => "/chat/completions",
        Some(prefix) => prefix,
        None if raw_path.is_empty() => "/v1",
        None => raw_path,
    }
    .to_string();
    url.set_path(&path);
    Ok(url.to_string().trim_end_matches('/').to_string())
}

pub fn chat_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        return trimmed.to_string();
    }
    if let Ok(url) = reqwest::Url::parse(trimmed) {
        let path = url.path().trim_end_matches('/');
        return if path.is_empty() {
            format!("{trimmed}/v1/chat/completions")
        } else {
            format!("{trimmed}/chat/completions")
        };
    }
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_normalization_and_settings_validation() {
        assert_eq!(
            normalize_base_url("https://api.example.com").unwrap(),
            "https://api.example.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://api.example.com/v1/chat/completions").unwrap(),
            "https://api.example.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://api.example.com/chat/completions").unwrap(),
            "https://api.example.com/chat/completions"
        );
        assert!(
            ModelTarget::from_endpoint("https://api.example.com/v1", "m", 0)
                .validate()
                .is_err()
        );
        assert!(
            ModelTarget::from_endpoint("https://api.example.com/v1", "m", MAX_CONCURRENCY + 1)
                .validate()
                .is_err()
        );
        let limits = RequestLimits::default();
        let target = ModelTarget::from_endpoint("https://api.example.com/v1", "m", 2);
        let s1 = limits.for_model(&target, 2);
        let s2 = limits.for_model(&target, 4);
        assert!(Arc::ptr_eq(&s1, &s2));
        assert_eq!(s1.available_permits(), 4);
        assert_eq!(
            chat_url("https://api.example.com"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            chat_url("https://api.example.com/v1"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            chat_url("https://open.bigmodel.cn/api/paas/v4"),
            "https://open.bigmodel.cn/api/paas/v4/chat/completions"
        );
        assert_eq!(
            chat_url("https://generativelanguage.googleapis.com/v1beta/openai"),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        assert_eq!(
            chat_url("https://ark.cn-beijing.volces.com/api/v3/chat/completions"),
            "https://ark.cn-beijing.volces.com/api/v3/chat/completions"
        );
        assert!(normalize_base_url("ftp://example.com").is_err());
        assert!(normalize_base_url("https://user:pass@example.com").is_err());
        let s: TranslationSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, TranslationSettings::default());
        assert!(
            TranslationSettings { batch_size: 0, ..s }
                .validate_for_web()
                .is_err()
        );
    }
}
