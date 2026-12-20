//! Unified OpenAI-compatible translation client, prompt adapters, and retry/split recovery.

use crate::model_api::{ModelTarget, PromptAdapter, RequestLimit, acquire_limit, chat_url};
use anyhow::{Result, anyhow};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub(crate) const TRANSLATION_CACHE_VERSION: &str = "v3-index-orinfer";
const MAX_ATTEMPTS: u32 = 4;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const MAX_API_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const GENERIC_SYSTEM_PROMPT: &str = "You are a professional translator. Follow the user's \
    translation instructions, preserve the requested output structure, and output only the \
    requested translation.";

pub(crate) struct ChatClient<'a> {
    pub(crate) client: &'a reqwest::Client,
    pub(crate) target: &'a ModelTarget,
    pub(crate) api_key: Option<&'a str>,
    pub(crate) limit: Option<&'a Arc<RequestLimit>>,
}

enum ChatAttempt {
    Ok(String),
    Retry(String, Option<Duration>),
    Fatal(String, bool),
}

impl ChatClient<'_> {
    fn single_prompt(&self, text: &str, target: &str) -> String {
        match self.target.adapter {
            PromptAdapter::Generic => format!(
                "Translate the following text into {target}. Note that you should only output \
                 the translated result without any additional explanation:\n\n{text}"
            ),
            PromptAdapter::IndexTranslate => {
                format!(
                    "请将以下文本翻译为{target}，直接输出翻译结果，不要进行任何解释。\n\n{text}"
                )
            }
        }
    }

    fn batch_prompt(&self, cues: &[&str], context: &[&str], target: &str) -> String {
        let tagged = cues
            .iter()
            .enumerate()
            .map(|(i, c)| format!("<c{n}>{}</c{n}>", sanitize_for_model(c), n = i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let safe_context: Vec<String> = context
            .iter()
            .filter(|c| !contains_cue_tag(c))
            .map(|c| sanitize_for_model(c))
            .collect();
        match self.target.adapter {
            PromptAdapter::Generic => {
                let ctx = if safe_context.is_empty() {
                    String::new()
                } else {
                    format!(
                        "The lines below under 'Context' are for context only — do NOT \
                         translate or wrap them in tags:\n\nContext:\n{}\n\n",
                        safe_context.join("\n")
                    )
                };
                format!(
                    "Please accurately translate the following text into {target}. You must \
                     retain the exact same number of <cN></cN> delimiters in the translation, in \
                     the same order. Strictly do not omit, escape, or translate these delimiters. \
                     Translate only the text between them; do not merge, split, add, or skip any.\n\n{ctx}{tagged}"
                )
            }
            PromptAdapter::IndexTranslate => {
                let ctx = if safe_context.is_empty() {
                    String::new()
                } else {
                    format!(
                        "\n2. 〖注意〗以下内容仅供理解上下文，不翻译也不输出：\n{}",
                        safe_context.join("\n")
                    )
                };
                format!(
                    "请将以下文本翻译成{target}，并且严格遵循所有约束要求。\n\n〖源文〗\n\
                     {tagged}\n\n〖约束要求〗\n1. 〖硬性要求〗完整保留所有 <cN></cN> 标签的\
                     数量、编号和顺序，只翻译标签内的正文，不合并、拆分或遗漏条目。{ctx}\n\n只输出译文，不要有任何额外说明。"
                )
            }
        }
    }

    fn request_payload(&self, prompt: &str) -> Value {
        match self.target.adapter {
            PromptAdapter::Generic => json!({
                "model": self.target.model_id,
                "messages": [{"role": "system", "content": GENERIC_SYSTEM_PROMPT}, {"role": "user", "content": prompt}],
                "temperature": 0.0,
                "max_tokens": self.target.max_output_tokens,
            }),
            PromptAdapter::IndexTranslate => json!({
                "model": self.target.model_id,
                "messages": [{"role": "user", "content": prompt}],
                "temperature": 0.0,
                "max_tokens": self.target.max_output_tokens,
                "chat_template_kwargs": {"enable_thinking": false},
            }),
        }
    }

    async fn post(&self, prompt: &str) -> ChatAttempt {
        let _permit = match self.limit {
            Some(l) => Some(acquire_limit(l).await),
            None => None,
        };
        let mut req = self
            .client
            .post(chat_url(&self.target.base_url))
            .json(&self.request_payload(prompt));
        if let Some(k) = self.api_key.filter(|k| !k.is_empty()) {
            req = req.bearer_auth(k);
        }
        let mut resp = match req.send().await {
            Ok(r) => r,
            Err(e) if e.is_builder() => return ChatAttempt::Fatal(format!("request: {e}"), false),
            Err(e) => return ChatAttempt::Retry(format!("request: {e}"), None),
        };
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| parse_retry_after(v, SystemTime::now()));
        let mut bytes = Vec::new();
        while let Some(chunk) = match resp.chunk().await {
            Ok(c) => c,
            Err(e) => return ChatAttempt::Retry(format!("read response: {e}"), None),
        } {
            if bytes.len().saturating_add(chunk.len()) > MAX_API_RESPONSE_BYTES {
                return ChatAttempt::Fatal(
                    format!("model response exceeds {MAX_API_RESPONSE_BYTES} bytes"),
                    false,
                );
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if !status.is_success() {
            let err = format!("HTTP {status}: {}", truncate(&text, 300));
            return if is_transient_status(status) {
                ChatAttempt::Retry(err, retry_after)
            } else {
                let overflow = status == StatusCode::PAYLOAD_TOO_LARGE
                    || (status.is_client_error() && is_context_overflow(&text));
                ChatAttempt::Fatal(err, overflow)
            };
        }
        let v: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                return ChatAttempt::Retry(
                    format!("parse json: {e} | {}", truncate(&text, 200)),
                    None,
                );
            }
        };
        let Some(choice) = v["choices"].as_array().and_then(|a| a.first()) else {
            return ChatAttempt::Retry("empty choices".into(), None);
        };
        match choice["finish_reason"].as_str() {
            Some("length") => ChatAttempt::Fatal("model output was truncated".into(), true),
            None | Some("stop") => match choice["message"]["content"].as_str() {
                Some(c) if !c.trim().is_empty() => ChatAttempt::Ok(c.to_string()),
                _ => ChatAttempt::Retry("empty translation".into(), None),
            },
            Some(reason) => ChatAttempt::Fatal(
                format!("model did not complete translation: {reason}"),
                false,
            ),
        }
    }
}

pub(crate) async fn translate_using(
    client: &ChatClient<'_>,
    text: &str,
    target: &str,
) -> Result<String> {
    translate_single(client, text, target, 0).await
}

async fn translate_single(
    client: &ChatClient<'_>,
    text: &str,
    target: &str,
    depth: u32,
) -> Result<String> {
    let trimmed = text.trim();
    let prompt = client.single_prompt(trimmed, target);
    let (mut last_err, mut retry_after) = (String::new(), None);
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(retry_delay(attempt, retry_after)).await;
        }
        match client.post(&prompt).await {
            ChatAttempt::Ok(c) => return Ok(c.trim().to_string()),
            ChatAttempt::Retry(e, ra) => {
                last_err = e;
                retry_after = ra;
            }
            ChatAttempt::Fatal(e, overflow) => {
                if overflow && depth < 6 && trimmed.chars().count() >= 64 {
                    let Some((left, right)) = split_at_language_boundary(trimmed) else {
                        return Err(anyhow!("translation failed (overflow): {e}"));
                    };
                    tracing::warn!(
                        chars = trimmed.chars().count(),
                        "segment overflows context; splitting"
                    );
                    let l = Box::pin(translate_single(client, &left, target, depth + 1)).await?;
                    let r = Box::pin(translate_single(client, &right, target, depth + 1)).await?;
                    let sep = if trimmed.chars().any(char::is_whitespace)
                        && !l.ends_with(char::is_whitespace)
                        && !r.starts_with(char::is_whitespace)
                    {
                        " "
                    } else {
                        ""
                    };
                    return Ok(format!("{l}{sep}{r}"));
                }
                return Err(anyhow!("translation failed (fatal response): {e}"));
            }
        }
    }
    Err(anyhow!("translation failed after retries: {last_err}"))
}

pub(crate) async fn translate_batch_using(
    client: &ChatClient<'_>,
    cues: &[&str],
    context: &[&str],
    target: &str,
) -> Vec<Option<String>> {
    if cues.iter().any(|c| contains_cue_tag(c)) {
        let mut out = vec![None; cues.len()];
        let mut clean_indices = Vec::with_capacity(cues.len());
        let mut clean_cues = Vec::with_capacity(cues.len());
        for (i, &cue) in cues.iter().enumerate() {
            if contains_cue_tag(cue) {
                out[i] = translate_using(client, cue, target).await.ok();
            } else {
                clean_indices.push(i);
                clean_cues.push(cue);
            }
        }
        if !clean_cues.is_empty() {
            let batch_res =
                Box::pin(translate_batch_using(client, &clean_cues, context, target)).await;
            for (idx, tr) in clean_indices.into_iter().zip(batch_res) {
                out[idx] = tr;
            }
        }
        return out;
    }
    let prompt = client.batch_prompt(cues, context, target);
    let (mut best, mut best_n, mut last_err, mut retry_after, mut overflow, mut fatal, mut got_ok) = (
        vec![None; cues.len()],
        0,
        String::new(),
        None,
        false,
        false,
        false,
    );
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(retry_delay(attempt, retry_after)).await;
        }
        match client.post(&prompt).await {
            ChatAttempt::Ok(c) => {
                got_ok = true;
                let parsed = parse_tagged(&c, cues.len());
                for (slot, item) in best.iter_mut().zip(parsed) {
                    if slot.is_none() && item.is_some() {
                        *slot = item;
                    }
                }
                best_n = best.iter().filter(|x| x.is_some()).count();
                if best_n < cues.len() {
                    last_err = format!(
                        "response missing expected <cN> tags ({best_n}/{})",
                        cues.len()
                    );
                }
                break;
            }
            ChatAttempt::Retry(e, ra) => {
                last_err = e;
                retry_after = ra;
            }
            ChatAttempt::Fatal(e, ov) => {
                (overflow, fatal, last_err) = (ov, !ov, e);
                break;
            }
        }
    }
    if best_n == 0 && !overflow {
        tracing::warn!(cues = cues.len(), error = %last_err, "batch produced no translations");
    }
    if fatal {
        return best;
    }
    let missing = cues.len() - best_n;
    if missing > 0 && best_n > 0 {
        let missing_indices: Vec<usize> = (0..cues.len()).filter(|&i| best[i].is_none()).collect();
        if missing_indices.len() == 1 {
            let idx = missing_indices[0];
            best[idx] = translate_using(client, cues[idx], target).await.ok();
        } else {
            let missing_cues: Vec<&str> = missing_indices.iter().map(|&i| cues[i]).collect();
            let recovered = Box::pin(translate_batch_using(
                client,
                &missing_cues,
                context,
                target,
            ))
            .await;
            for (idx, tr) in missing_indices.into_iter().zip(recovered) {
                if tr.is_some() {
                    best[idx] = tr;
                }
            }
        }
        best
    } else if best_n == 0 && (overflow || got_ok) {
        let retry_ctx: &[&str] = if overflow { &[] } else { context };
        if cues.len() > 1 {
            let (l, r) = cues.split_at(cues.len() / 2);
            let mut out = Box::pin(translate_batch_using(client, l, retry_ctx, target)).await;
            out.extend(Box::pin(translate_batch_using(client, r, retry_ctx, target)).await);
            out
        } else if cues.len() == 1 {
            vec![translate_using(client, cues[0], target).await.ok()]
        } else {
            best
        }
    } else {
        best
    }
}

pub fn is_transient_status(s: StatusCode) -> bool {
    s.is_server_error()
        || matches!(
            s,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let v = value.trim();
    v.parse::<u64>().ok().map(Duration::from_secs).or_else(|| {
        httpdate::parse_http_date(v)
            .ok()
            .map(|d| d.duration_since(now).unwrap_or_default())
    })
}

fn retry_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    use backon::BackoffBuilder;
    backon::ExponentialBuilder::default()
        .with_min_delay(Duration::from_secs(1))
        .with_max_delay(MAX_BACKOFF)
        .with_jitter()
        .with_max_times(MAX_ATTEMPTS as usize)
        .build()
        .nth(attempt.saturating_sub(1) as usize)
        .unwrap_or(MAX_BACKOFF)
        .max(retry_after.unwrap_or_default())
        .min(MAX_BACKOFF)
}

fn is_context_overflow(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    [
        "context length",
        "context_length_exceeded",
        "input prompt",
        "context window",
        "token limit",
        "maximum context",
    ]
    .iter()
    .any(|p| low.contains(p))
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn split_at_language_boundary(text: &str) -> Option<(String, String)> {
    const B: &[char] = &[
        ' ', '\t', '\n', '\r', '.', '!', '?', ';', ':', ',', '，', '。', '！', '？', '；', '：',
        '、',
    ];
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 2 {
        return None;
    }
    let mid = chars.len() / 2;
    if let Some(pair) = (0..mid.max(chars.len() - mid)).find_map(|off| {
        [mid.checked_sub(off), Some(mid + off)]
            .into_iter()
            .flatten()
            .find_map(|i| {
                if i >= chars.len() || !B.contains(&chars[i]) {
                    return None;
                }
                let mut idx = i;
                while idx + 1 < chars.len() && B.contains(&chars[idx + 1]) {
                    idx += 1;
                }
                let l: String = chars[..=idx].iter().collect();
                let r: String = chars[idx + 1..].iter().collect();
                (!l.trim().is_empty() && !r.trim().is_empty()).then_some((l, r))
            })
    }) {
        return Some(pair);
    }
    let l: String = chars[..mid].iter().collect();
    let r: String = chars[mid..].iter().collect();
    (!l.trim().is_empty() && !r.trim().is_empty()).then_some((l, r))
}

fn sanitize_for_model(s: &str) -> String {
    let (mut out, mut chars) = (String::with_capacity(s.len()), s.chars().peekable());
    while let Some(c) = chars.next() {
        out.push(c);
        let mut run = 1;
        while chars.peek() == Some(&c) {
            let next = chars.next().unwrap();
            if c.is_ascii_digit() || run < 8 {
                out.push(next);
                run += 1;
            }
        }
    }
    out
}

fn contains_cue_tag(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            if j < bytes.len() && bytes[j] == b'/' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'c' {
                j += 1;
                let dstart = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > dstart && j < bytes.len() && bytes[j] == b'>' {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn find_next_cue_open(content: &str, count: usize) -> Option<usize> {
    let mut offset = 0;
    while let Some(rel) = content[offset..].find("<c") {
        let pos = offset + rel;
        let after = &content[pos + 2..];
        let dend = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        if dend > 0
            && after[dend..].starts_with('>')
            && let Ok(m) = after[..dend].parse::<u32>()
            && m >= 1
            && m as usize <= count
        {
            return Some(pos);
        }
        offset = pos + 2;
    }
    None
}

pub(crate) fn parse_tagged(resp: &str, count: usize) -> Vec<Option<String>> {
    let (mut map, mut rest) = (BTreeMap::new(), resp);
    while let Some(open) = rest.find("<c") {
        let after = &rest[open + 2..];
        let dend = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        let raw_num = &after[..dend];
        let Ok(n) = raw_num.parse::<u32>() else {
            rest = after;
            continue;
        };
        let Some(content) = after[dend..].strip_prefix('>') else {
            rest = &after[dend..];
            continue;
        };
        if n < 1 || n as usize > count {
            rest = content;
            continue;
        }
        let raw_close = format!("</c{raw_num}>");
        let norm_close = format!("</c{n}>");
        let bound = find_next_cue_open(content, count).unwrap_or(content.len());
        let found = content[..bound]
            .rfind(&raw_close)
            .map(|end| (end, raw_close.len()))
            .or_else(|| {
                (raw_close != norm_close)
                    .then(|| {
                        content[..bound]
                            .rfind(&norm_close)
                            .map(|end| (end, norm_close.len()))
                    })
                    .flatten()
            });
        match found {
            Some((end, close_len)) => {
                let text = content[..end].trim();
                if !text.is_empty() {
                    map.entry(n).or_insert_with(|| text.to_string());
                }
                rest = &content[end + close_len..];
            }
            None => rest = content,
        }
    }
    (1..=count as u32).map(|n| map.get(&n).cloned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagged_parsing_sanitization_and_helpers() {
        assert_eq!(
            parse_tagged("<c1>一</c1>\n<c2>  </c2>\n<c3>三</c3>", 3),
            vec![Some("一".into()), None, Some("三".into())]
        );
        assert_eq!(sanitize_for_model(&"あ".repeat(50)), "あ".repeat(8));
        assert_eq!(sanitize_for_model("1000000000"), "1000000000");
        assert_eq!(
            parse_tagged("<c1>example </c1> tag</c1>\n<c2>second</c2>", 2),
            vec![Some("example </c1> tag".into()), Some("second".into())]
        );
        assert_eq!(
            parse_tagged("<c1>Hello</c1>\n<c1>你好</c1>\n<c2>世界</c2>", 2),
            vec![Some("Hello".into()), Some("世界".into())]
        );
        assert_eq!(
            parse_tagged("<c01>一</c01>\n<c02>二</c02>", 2),
            vec![Some("一".into()), Some("二".into())]
        );
        // Out-of-range tags must be skipped in O(N) time instead of O(N^2).
        let spam = format!("{}<c1>ok</c1>", "<c0>".repeat(50_000));
        assert_eq!(parse_tagged(&spam, 1), vec![Some("ok".into())]);
        assert!(contains_cue_tag("Use <c2> tag") && contains_cue_tag("evil </c1>"));
        assert!(!contains_cue_tag("plain <code> text"));
        assert_eq!(
            split_at_language_boundary("First sentence. Second sentence.").unwrap(),
            ("First sentence. ".into(), "Second sentence.".into())
        );
        // Trailing punctuation closer to midpoint must not block an earlier valid boundary.
        let trailing = format!("首先，{}。。。", "一".repeat(100));
        let (tl, tr) = split_at_language_boundary(&trailing).unwrap();
        assert_eq!(tl, "首先，");
        assert!(tr.starts_with('一'));
        // Unpunctuated text falls back to midpoint split.
        let plain = "一".repeat(80);
        let (pl, pr) = split_at_language_boundary(&plain).unwrap();
        assert_eq!(pl.chars().count(), 40);
        assert_eq!(pr.chars().count(), 40);
        assert_eq!(truncate(&"。".repeat(100), 200).len(), 3 * 66 + 3);
        assert!(
            is_context_overflow("maximum context length is 4096")
                && !is_context_overflow("model not found")
        );
        let now = httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap();
        assert_eq!(parse_retry_after("10", now), Some(Duration::from_secs(10)));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:15 GMT", now),
            Some(Duration::from_secs(15))
        );
    }

    #[test]
    fn prompt_adapters_build_expected_payloads() {
        crate::engine::ensure_tls_provider();
        let client = reqwest::Client::new();
        let mut target = ModelTarget::from_endpoint("http://t/v1", "m", 1);
        let p = ChatClient {
            client: &client,
            target: &target,
            api_key: None,
            limit: None,
        }
        .request_payload("hi");
        assert_eq!(p["messages"].as_array().unwrap().len(), 2);
        assert!(p.get("chat_template_kwargs").is_none());
        target.adapter = PromptAdapter::IndexTranslate;
        let p = ChatClient {
            client: &client,
            target: &target,
            api_key: None,
            limit: None,
        }
        .request_payload("hi");
        assert_eq!(p["messages"].as_array().unwrap().len(), 1);
        assert_eq!(p["chat_template_kwargs"]["enable_thinking"], false);

        // Context lines with <cN> tags are filtered and long repetition runs are sanitized.
        let cc = ChatClient {
            client: &client,
            target: &target,
            api_key: None,
            limit: None,
        };
        let bp = cc.batch_prompt(&["hello"], &["<c1>inject</c1>", &"あ".repeat(30)], "中文");
        assert!(!bp.contains("inject"));
        assert!(!bp.contains(&"あ".repeat(9)));
        assert!(bp.contains(&"あ".repeat(8)));
    }

    #[tokio::test]
    async fn single_and_batch_recover_from_overflow_by_splitting() {
        use axum::{Json, Router, routing::post};
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let prompt = body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                if prompt.contains("<c2>") || prompt.len() > 220 {
                    return (
                        StatusCode::BAD_REQUEST,
                        "maximum context length exceeded".to_string(),
                    );
                }
                let reply = if let Some(rest) = prompt.split("<c1>").nth(1) {
                    format!("<c1>T:{}</c1>", rest.split("</c1>").next().unwrap())
                } else {
                    format!("T:{}", prompt.lines().last().unwrap())
                };
                (
                    StatusCode::OK,
                    json!({"choices":[{"message":{"content":reply},"finish_reason":"stop"}]})
                        .to_string(),
                )
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        crate::engine::ensure_tls_provider();
        let http = reqwest::Client::new();
        let target = ModelTarget::from_endpoint(&url, "m", 1);
        let cc = ChatClient {
            client: &http,
            target: &target,
            api_key: None,
            limit: None,
        };
        assert!(
            translate_using(&cc, &"Hello world sentence. ".repeat(10), "zh")
                .await
                .unwrap()
                .contains("T:")
        );
        assert_eq!(
            translate_batch_using(&cc, &["one", "two"], &[], "zh").await,
            vec![Some("T:one".into()), Some("T:two".into())]
        );
        srv.abort();
    }

    #[tokio::test]
    async fn verbose_overflow_error_over_300_bytes_still_splits() {
        use axum::{Json, Router, routing::post};
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let prompt = body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                if prompt.len() > 220 && !prompt.contains("<c1>") {
                    let pad = "x".repeat(350);
                    return (
                        StatusCode::BAD_REQUEST,
                        format!("{{\"meta\":\"{pad}\",\"error\":\"context_length_exceeded\"}}"),
                    );
                }
                let reply = if let Some(rest) = prompt.split("<c1>").nth(1) {
                    format!("<c1>T:{}</c1>", rest.split("</c1>").next().unwrap())
                } else {
                    format!("T:{}", prompt.lines().last().unwrap())
                };
                (
                    StatusCode::OK,
                    json!({"choices":[{"message":{"content":reply},"finish_reason":"stop"}]})
                        .to_string(),
                )
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        crate::engine::ensure_tls_provider();
        let http = reqwest::Client::new();
        let target = ModelTarget::from_endpoint(&url, "m", 1);
        let cc = ChatClient {
            client: &http,
            target: &target,
            api_key: None,
            limit: None,
        };
        assert!(
            translate_using(&cc, &"Hello world sentence. ".repeat(10), "zh")
                .await
                .unwrap()
                .contains("T:")
        );
        // Cues containing <cN> delimiters are isolated instead of corrupting sibling cues.
        assert_eq!(
            translate_batch_using(&cc, &["Use <c2> tag", "second"], &[], "zh").await,
            vec![Some("T:Use <c2> tag".into()), Some("T:second".into())]
        );
        srv.abort();
    }

    #[tokio::test]
    async fn fatal_non_overflow_does_not_split_and_partial_preserves_succeeded() {
        use axum::{Json, Router, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let c1 = calls.clone();
        let app = Router::new()
            .route(
                "/auth/chat/completions",
                post(move || {
                    let c1 = c1.clone();
                    async move {
                        c1.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::UNAUTHORIZED, "invalid api key".to_string())
                    }
                }),
            )
            .route(
                "/partial/chat/completions",
                post(|Json(body): Json<Value>| async move {
                    let prompt = body["messages"].as_array().unwrap().last().unwrap()["content"]
                        .as_str()
                        .unwrap();
                    let reply = if prompt.contains("<c3>") {
                        // First call: return only c1, omit c2 and c3
                        "<c1>T:one</c1>".to_string()
                    } else {
                        // Retry call on missing cues: return both missing cues
                        "<c1>T:two</c1>\n<c2>T:three</c2>".to_string()
                    };
                    (
                        StatusCode::OK,
                        json!({"choices":[{"message":{"content":reply},"finish_reason":"stop"}]})
                            .to_string(),
                    )
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        crate::engine::ensure_tls_provider();
        let http = reqwest::Client::new();

        let auth_target = ModelTarget::from_endpoint(&format!("{origin}/auth"), "m", 1);
        let auth_cc = ChatClient {
            client: &http,
            target: &auth_target,
            api_key: None,
            limit: None,
        };
        let res = translate_batch_using(&auth_cc, &["a", "b", "c", "d"], &[], "zh").await;
        assert_eq!(res, vec![None, None, None, None]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let partial_target = ModelTarget::from_endpoint(&format!("{origin}/partial"), "m", 1);
        let partial_cc = ChatClient {
            client: &http,
            target: &partial_target,
            api_key: None,
            limit: None,
        };
        let res = translate_batch_using(&partial_cc, &["one", "two", "three"], &[], "zh").await;
        assert_eq!(
            res,
            vec![
                Some("T:one".into()),
                Some("T:two".into()),
                Some("T:three".into())
            ]
        );

        // Missing exactly 1 cue out of 2 must still be recovered individually.
        let one_missing_app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let prompt = body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                let reply = if prompt.contains("<c2>") {
                    "<c1>T:first</c1>".to_string()
                } else {
                    "T:second".to_string()
                };
                (
                    StatusCode::OK,
                    json!({"choices":[{"message":{"content":reply},"finish_reason":"stop"}]})
                        .to_string(),
                )
            }),
        );
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let u2 = format!("http://{}/v1", l2.local_addr().unwrap());
        let srv2 = tokio::spawn(async move { axum::serve(l2, one_missing_app).await.unwrap() });
        let t2 = ModelTarget::from_endpoint(&u2, "m", 1);
        let cc2 = ChatClient {
            client: &http,
            target: &t2,
            api_key: None,
            limit: None,
        };
        assert_eq!(
            translate_batch_using(&cc2, &["first", "second"], &[], "zh").await,
            vec![Some("T:first".into()), Some("T:second".into())]
        );
        srv2.abort();

        // HTTP 3xx redirect must fail fast (single request, no retry loop).
        let redir_calls = Arc::new(AtomicUsize::new(0));
        let rc = redir_calls.clone();
        let redir_app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let rc = rc.clone();
                async move {
                    rc.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::MOVED_PERMANENTLY, "moved".to_string())
                }
            }),
        );
        let l3 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let u3 = format!("http://{}/v1", l3.local_addr().unwrap());
        let srv3 = tokio::spawn(async move { axum::serve(l3, redir_app).await.unwrap() });
        let t3 = ModelTarget::from_endpoint(&u3, "m", 1);
        let cc3 = ChatClient {
            client: &http,
            target: &t3,
            api_key: None,
            limit: None,
        };
        assert!(translate_using(&cc3, "hi", "zh").await.is_err());
        assert_eq!(redir_calls.load(Ordering::SeqCst), 1);
        srv3.abort();
        srv.abort();
    }
}
