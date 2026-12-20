//! User-scoped model registry, probing, and optional Lazycat MicroServer discovery.

use super::{AppError, AppResult, AppState, UserIdentity};
#[cfg(feature = "lazycat")]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use ferryman::model_api::{
    DEFAULT_REQUEST_TIMEOUT_SECONDS, MAX_CONCURRENCY, ModelTarget, PromptAdapter,
    normalize_base_url,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use uuid::Uuid;

const MAX_USER_CUSTOM_MODELS: usize = 128;

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct StoredModel {
    pub info: ModelInfo,
    pub api_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct ModelInfo {
    pub target: ModelTarget,
    pub source: String,
    pub category: String,
    pub deployment_status: String,
    pub runtime_status: String,
    pub available: bool,
    pub has_api_key: bool,
    pub devices: Vec<String>,
    #[serde(default)]
    pub server_max_active: Option<u32>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct ModelsResponse {
    pub models: Vec<ModelInfo>,
    pub discovery_enabled: bool,
    pub partial: bool,
    pub warnings: Vec<String>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct CustomModelRequest {
    pub id: Option<String>,
    pub name: String,
    pub base_url: String,
    pub model_id: String,
    pub api_key: Option<String>,
    pub adapter: PromptAdapter,
    pub context_length: u32,
    pub max_output_tokens: u32,
    pub concurrency: usize,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct ProbeRequest {
    pub base_url: String,
    pub api_key: Option<String>,
    pub id: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct ProbeResponse {
    pub models: Vec<String>,
    pub context_length: Option<u32>,
}

fn supported_info(m: &ModelInfo) -> bool {
    cfg!(feature = "lazycat") || m.source == "custom"
}

fn supported(m: &StoredModel) -> bool {
    supported_info(&m.info)
}

fn sorted(models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let mut out: Vec<_> = models.into_iter().filter(supported_info).collect();
    out.sort_by_key(|m| {
        (
            !m.available,
            m.category != "translation",
            m.target.name.clone(),
        )
    });
    out
}

async fn find_model(state: &AppState, owner: &str, id: &str) -> Result<Option<StoredModel>> {
    Ok(state
        .store
        .model(owner.into(), id.into())
        .await?
        .filter(supported))
}

fn effective_concurrency(m: &StoredModel) -> Result<usize> {
    let limit = if m.info.source == "discovered" {
        m.info
            .server_max_active
            .map(|v| (v as usize).min(MAX_CONCURRENCY))
            .context(
                "服务端未报告并发上限，请刷新发现；仍无法获取时请添加自定义 API 并指定请求并发",
            )?
    } else {
        m.info.target.concurrency
    };
    ensure!(limit > 0 && limit <= MAX_CONCURRENCY, "请求并发上限无效");
    Ok(limit)
}

pub(crate) async fn selected(state: &AppState, owner: &str, id: &str) -> Result<ModelTarget> {
    let m = find_model(state, owner, id)
        .await?
        .context("所选模型不存在，请刷新模型列表")?;
    ensure!(m.info.available, "所选模型当前不可用，请选择其他模型");
    let limit = effective_concurrency(&m)?;
    let mut target = m.info.target;
    target.concurrency = limit;
    Ok(target)
}

pub(crate) async fn resolve_execution(
    state: &AppState,
    owner: &str,
    target: &ModelTarget,
) -> Result<(String, usize, reqwest::Client, bool)> {
    let m = find_model(state, owner, &target.id)
        .await?
        .context("模型配置已移除，请重新选择模型并提交任务")?;
    ensure!(
        m.info.target.base_url == target.base_url,
        "模型 API 地址已更改，请重新提交任务"
    );
    let pinned = validate_destination(&target.base_url, true).await?;
    let client = if let Some((host, addrs)) = pinned {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECONDS))
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(&host, &addrs)
            .build()?
    } else {
        state.translation_client.clone()
    };
    Ok((
        m.api_key.clone(),
        effective_concurrency(&m)?,
        client,
        m.info.source == "custom",
    ))
}

pub(super) async fn list(State(s): State<AppState>, id: UserIdentity) -> AppResult {
    let models = s
        .store
        .model_infos(id.owner)
        .await
        .map_err(|_| AppError::internal("无法读取模型配置"))?;
    Ok(Json(ModelsResponse {
        models: sorted(models),
        discovery_enabled: cfg!(feature = "lazycat") && !s.config.discovery_url.is_empty(),
        partial: false,
        warnings: vec![],
    })
    .into_response())
}

pub(super) async fn save(
    State(s): State<AppState>,
    id: UserIdentity,
    Json(r): Json<CustomModelRequest>,
) -> AppResult {
    if r.concurrency == 0 {
        return Err(AppError::bad("请指定大于 0 的请求并发上限"));
    }
    let mid = r.id.unwrap_or_else(|| format!("custom:{}", Uuid::new_v4()));
    let Some(suffix) = mid.strip_prefix("custom:") else {
        return Err(AppError::bad("无效的自定义模型 ID"));
    };
    if suffix.is_empty()
        || mid.len() > 128
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(AppError::bad("无效的自定义模型 ID"));
    }
    let mut target = ModelTarget {
        id: mid,
        name: r.name,
        base_url: r.base_url,
        model_id: r.model_id,
        adapter: r.adapter,
        context_length: r.context_length,
        max_output_tokens: r.max_output_tokens,
        concurrency: r.concurrency,
    };
    target.validate().map_err(AppError::bad)?;
    validate_destination(&target.base_url, false)
        .await
        .map_err(AppError::bad)?;
    let api_key = match r.api_key {
        Some(key) => key,
        None => find_model(&s, &id.owner, &target.id)
            .await
            .map_err(|_| AppError::internal("无法读取模型配置"))?
            .filter(|m| m.info.target.base_url == target.base_url)
            .map(|m| m.api_key)
            .unwrap_or_default(),
    };
    if api_key.len() > 8192
        || reqwest::header::HeaderValue::from_str(&format!("Bearer {api_key}")).is_err()
    {
        return Err(AppError::bad("无效的 API Key"));
    }
    let model = StoredModel {
        info: ModelInfo {
            target,
            source: "custom".into(),
            category: "chat".into(),
            deployment_status: "custom".into(),
            runtime_status: "unknown".into(),
            available: true,
            has_api_key: !api_key.is_empty(),
            devices: vec![],
            server_max_active: None,
        },
        api_key,
    };
    let saved = s
        .store
        .save_custom_model(id.owner, model.clone(), MAX_USER_CUSTOM_MODELS)
        .await
        .map_err(|_| AppError::internal("无法保存模型配置"))?;
    if !saved {
        return Err(AppError::new(
            StatusCode::TOO_MANY_REQUESTS,
            format!("自定义模型数量已达上限（最多 {MAX_USER_CUSTOM_MODELS} 个）"),
        ));
    }
    Ok(Json(model.info).into_response())
}

pub(super) async fn delete(
    State(s): State<AppState>,
    id: UserIdentity,
    Path(mid): Path<String>,
) -> AppResult {
    if !mid.starts_with("custom:") {
        return Err(AppError::bad("仅可移除自定义 API 配置"));
    }
    s.store
        .delete_model(id.owner, mid)
        .await
        .map_err(|_| AppError::internal("无法删除模型配置"))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn is_blocked_v4(v4: std::net::Ipv4Addr) -> bool {
    v4.octets()[0] == 0 || v4.is_link_local() || v4 == std::net::Ipv4Addr::new(100, 100, 100, 200)
}

fn is_blocked_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_blocked_v4(v4),
        std::net::IpAddr::V6(v6) => {
            let segs = v6.segments();
            let nat64_v4 = (segs[0..6] == [0x0064, 0xff9b, 0, 0, 0, 0]).then(|| {
                std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    segs[6] as u8,
                    (segs[7] >> 8) as u8,
                    segs[7] as u8,
                )
            });
            v6.is_unspecified()
                || (segs[0] & 0xffc0) == 0xfe80
                || v6 == std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
                || v6.to_ipv4_mapped().is_some_and(is_blocked_v4)
                || v6.to_ipv4().is_some_and(is_blocked_v4)
                || nat64_v4.is_some_and(is_blocked_v4)
        }
    }
}

async fn validate_destination(
    base_url: &str,
    require_dns: bool,
) -> Result<Option<(String, Vec<std::net::SocketAddr>)>> {
    let url = reqwest::Url::parse(base_url)?;
    let host = url.host_str().context("API 地址缺少主机名")?;
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    ensure!(
        !matches!(
            host_lower.as_str(),
            "metadata.google.internal" | "metadata.goog" | "metadata"
        ),
        "禁止访问元数据服务地址"
    );
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        ensure!(!is_blocked_ip(ip), "禁止访问链路本地或未指定地址");
        return Ok(None);
    }
    let port = url.port_or_known_default().unwrap_or(80);
    match tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host, port)),
    )
    .await
    {
        Ok(Ok(addrs)) => {
            let resolved: Vec<std::net::SocketAddr> = addrs.collect();
            for addr in &resolved {
                ensure!(!is_blocked_ip(addr.ip()), "禁止访问链路本地或未指定地址");
            }
            if require_dns {
                ensure!(!resolved.is_empty(), "无法解析模型 API 主机名");
            }
            Ok((!resolved.is_empty()).then(|| (host.to_string(), resolved)))
        }
        Ok(Err(_)) | Err(_) if require_dns => anyhow::bail!("无法解析模型 API 主机名"),
        Ok(Err(_)) | Err(_) => Ok(None),
    }
}

pub(super) async fn probe(
    State(s): State<AppState>,
    id: UserIdentity,
    Json(r): Json<ProbeRequest>,
) -> AppResult {
    let base_url = normalize_base_url(&r.base_url).map_err(AppError::bad)?;
    // Reject invalid URLs, metadata hosts, and blocked IPs with 400 Bad Request before upstream probe.
    let pinned = match validate_destination(&base_url, false).await {
        Ok(Some(resolved)) => Some(resolved),
        Ok(None) => validate_destination(&base_url, true)
            .await
            .map_err(|e| AppError::new(StatusCode::BAD_GATEWAY, e.to_string()))?,
        Err(e) => return Err(AppError::bad(e)),
    };
    let res: Result<ProbeResponse> = async {
        let probe_client = if let Some((host, addrs)) = pinned {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .resolve_to_addrs(&host, &addrs)
                .build()?
        } else {
            s.config.client.clone()
        };
        let mut key = r.api_key.clone().unwrap_or_default();
        if r.api_key.is_none()
            && let Some(mid) = &r.id
            && let Some(saved) = find_model(&s, &id.owner, mid)
                .await?
                .filter(|m| m.info.target.base_url == base_url)
        {
            key = saved.api_key;
        }
        let models_base = base_url
            .strip_suffix("/chat/completions")
            .unwrap_or(&base_url);
        let resp = authorized(probe_client.get(format!("{models_base}/models")), &key)
            .send()
            .await
            .context("无法连接模型 API")?;
        ensure!(
            resp.status().is_success(),
            "获取模型列表失败：HTTP {}",
            resp.status()
        );
        let val = read_json(resp).await?;
        let models = val["data"]
            .as_array()
            .context("API 未返回有效的模型列表")?
            .iter()
            .filter_map(|m| m["id"].as_str().map(str::to_string))
            .collect();
        let context_length = health_metadata(&probe_client, &base_url, &key)
            .await
            .ok()
            .and_then(|v| v["max_context"].as_u64())
            .filter(|n| (512..=2_000_000).contains(n))
            .map(|n| n as u32);
        Ok(ProbeResponse {
            models,
            context_length,
        })
    }
    .await;
    res.map(|v| Json(v).into_response())
        .map_err(|e| AppError::new(StatusCode::BAD_GATEWAY, e.to_string()))
}

fn authorized(req: reqwest::RequestBuilder, key: &str) -> reqwest::RequestBuilder {
    if key.is_empty() {
        req
    } else {
        req.bearer_auth(key)
    }
}

async fn health_metadata(client: &reqwest::Client, base_url: &str, key: &str) -> Result<Value> {
    let parsed = reqwest::Url::parse(base_url)?;
    let path = parsed.path().trim_end_matches('/');
    let same_scope = path.is_empty() || path == "/v1" || path == "/chat/completions";
    let health_key = if same_scope { key } else { "" };
    let resp = authorized(
        client
            .get(parsed.join("/health")?)
            .timeout(Duration::from_secs(3)),
        health_key,
    )
    .send()
    .await?;
    ensure!(resp.status().is_success(), "health unavailable");
    read_json(resp).await
}

async fn read_json(mut resp: reqwest::Response) -> Result<Value> {
    let status = resp.status();
    let html = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    let mut bytes = Vec::new();
    while let Some(c) = resp.chunk().await? {
        ensure!(
            bytes.len() + c.len() <= 2 * 1024 * 1024,
            "模型服务响应超过 2 MiB"
        );
        bytes.extend_from_slice(&c);
    }
    ensure!(
        !bytes.iter().all(u8::is_ascii_whitespace),
        "模型服务返回空响应（HTTP {status}），请检查 API 地址与网关域名路由"
    );
    ensure!(
        !html,
        "模型服务返回网页而非 JSON（HTTP {status}），请检查登录授权或 API 地址"
    );
    serde_json::from_slice(&bytes).context("模型服务未返回有效的 JSON 数据")
}

#[cfg(feature = "lazycat")]
pub(super) async fn discover(
    State(s): State<AppState>,
    id: UserIdentity,
    h: axum::http::HeaderMap,
) -> AppResult {
    discover_models(&s, &id, &h)
        .await
        .map(|v| Json(v).into_response())
        .map_err(|e| AppError::new(StatusCode::BAD_GATEWAY, e.to_string()))
}

#[cfg(feature = "lazycat")]
async fn discover_models(
    state: &AppState,
    id: &UserIdentity,
    headers: &axum::http::HeaderMap,
) -> Result<ModelsResponse> {
    ensure!(
        !state.config.discovery_url.is_empty(),
        "自动发现未启用，请添加自定义 API"
    );
    let req = match tokio::fs::read(state.config.data_dir.join("discovery-api-auth.json")).await {
        Ok(b) => {
            let v: Value = serde_json::from_slice(&b).context("模型发现调试配置格式无效")?;
            if v["uid"].as_str() == Some(id.uid.as_str()) {
                let url = reqwest::Url::parse(v["url"].as_str().unwrap_or(""))
                    .context("模型发现调试地址无效")?;
                ensure!(
                    url.scheme() == "https"
                        && url.host_str().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none(),
                    "模型发现调试地址必须是无内嵌凭据的 HTTPS 地址"
                );
                let tok_s = v["api_auth_token"].as_str().unwrap_or("");
                ensure!(!tok_s.trim().is_empty(), "模型发现调试凭据为空");
                let mut tok =
                    axum::http::HeaderValue::from_str(tok_s).context("模型发现调试凭据格式无效")?;
                tok.set_sensitive(true);
                Some(
                    state
                        .config
                        .client
                        .get(url)
                        .header("Lzc-Api-Auth-Token", tok),
                )
            } else {
                None
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => bail!("无法读取模型发现调试配置"),
    };
    let req = match req {
        Some(r) => r,
        None => {
            let url =
                reqwest::Url::parse(&state.config.discovery_url).context("模型发现地址无效")?;
            let mut r = state.config.client.get(url.clone());
            if url
                .host_str()
                .is_some_and(|h| h.starts_with("app.") && h.ends_with(".lzcx"))
            {
                let ticket = match headers
                    .get("x-hc-user-ticket")
                    .filter(|v| v.to_str().is_ok_and(|s| !s.trim().is_empty()))
                    .cloned()
                {
                    Some(t) => t,
                    None => state
                        .delegate_tickets
                        .lock()
                        .await
                        .get(&id.owner)
                        .filter(|(_, t)| t.elapsed() < Duration::from_secs(900))
                        .map(|(v, _)| v.clone())
                        .context(
                            "尚未获得微服用户授权，请通过懒猫客户端重新打开应用，或配置自定义 API",
                        )?,
                };
                r = r.header("X-HC-USER-TICKET", ticket);
            }
            r
        }
    };
    let resp = req.send().await.context("无法连接模型发现服务")?;
    if matches!(
        resp.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        state.delegate_tickets.lock().await.remove(&id.owner);
        bail!("模型发现服务尚未授权，请检查微服应用间访问授权和发现地址；也可以添加自定义 API");
    }
    ensure!(
        resp.status().is_success(),
        "模型发现服务返回 HTTP {}",
        resp.status()
    );
    let disc = read_json(resp).await?;
    let ver = disc["version"].as_u64().context("模型发现响应格式无效")?;
    ensure!(ver == 1, "不支持的模型发现协议版本 {ver}");
    let deps = disc["deployments"]
        .as_array()
        .context("模型发现响应格式无效")?;

    let mut warnings: Vec<String> = disc["warnings"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    let mut invalid = deps.len() > 256;
    if invalid {
        warnings.push("部署记录超过 256 条，本次仅处理前 256 条并保留历史记录".into());
    }
    let mut models = Vec::new();
    for d in deps.iter().take(256) {
        let (key, name, model_id, base_url, api_key) = (
            d["key"].as_str().unwrap_or(""),
            d["name"].as_str().unwrap_or(""),
            d["modelId"].as_str().unwrap_or(""),
            d["api"]["baseUrl"].as_str().unwrap_or(""),
            d["api"]["apiKey"].as_str().unwrap_or(""),
        );
        if key.is_empty() || model_id.is_empty() || base_url.is_empty() {
            continue;
        }
        let adapter = if model_id
            .to_ascii_lowercase()
            .rsplit('/')
            .next()
            .unwrap_or("")
            .starts_with("index-translate-")
        {
            PromptAdapter::IndexTranslate
        } else {
            PromptAdapter::Generic
        };
        let mut target = ModelTarget {
            id: format!("discovered:{key}"),
            name: name.into(),
            base_url: base_url.into(),
            model_id: model_id.into(),
            adapter,
            context_length: 2048,
            max_output_tokens: 768,
            concurrency: 1,
        };
        if target.validate().is_err() {
            invalid = true;
            warnings.push(format!("{name} 的模型调用配置无效，已保留之前的发现记录"));
            continue;
        }
        let (dep_st, run_st) = (
            d["deploymentStatus"].as_str().unwrap_or(""),
            d["runtimeStatus"].as_str().unwrap_or(""),
        );
        let devs = d["devices"].as_array();
        let available = dep_st == "succeeded"
            && d["apiAccessible"].as_bool() != Some(false)
            && !matches!(run_st, "stopped" | "offline" | "failed")
            && devs.is_none_or(|a| {
                a.is_empty() || a.iter().any(|x| x["online"].as_bool() == Some(true))
            });
        models.push(StoredModel {
            info: ModelInfo {
                target,
                source: "discovered".into(),
                category: d["category"].as_str().unwrap_or("").into(),
                deployment_status: dep_st.into(),
                runtime_status: run_st.into(),
                available,
                has_api_key: !api_key.is_empty(),
                server_max_active: None,
                devices: devs
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x["name"].as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            api_key: api_key.into(),
        });
    }
    use futures::{StreamExt, stream};
    let client = &state.config.client;
    let models: Vec<_> = stream::iter(models)
        .map(|mut m| async move {
            if m.info.available {
                let probed = if validate_destination(&m.info.target.base_url, true)
                    .await
                    .is_ok()
                {
                    health_metadata(client, &m.info.target.base_url, &m.api_key)
                        .await
                        .ok()
                } else {
                    None
                };
                if let Some(h) = probed {
                    m.info.server_max_active = h
                        .pointer("/scheduler/max_active")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                        .filter(|&v| v > 0 && (v as usize) <= tokio::sync::Semaphore::MAX_PERMITS);
                    if let Some(lim) = m.info.server_max_active {
                        let lim_usize = (lim as usize).min(MAX_CONCURRENCY);
                        m.info.target.concurrency = lim_usize;
                        state.request_limits.for_scoped_model(
                            "discovered",
                            &m.info.target,
                            lim_usize,
                        );
                    }
                    if let Some(ctx) = h["max_context"]
                        .as_u64()
                        .filter(|n| (512..=2_000_000).contains(n))
                    {
                        m.info.target.context_length = ctx as u32;
                        m.info.target.max_output_tokens = (ctx as u32 / 2).min(8192);
                    }
                }
                if m.info.server_max_active.is_none() {
                    m.info.available = false;
                }
            }
            m
        })
        .buffer_unordered(4)
        .collect()
        .await;
    let partial = disc["partial"].as_bool().unwrap_or(false) || invalid;
    state
        .store
        .save_models(id.owner.clone(), models, true, !partial)
        .await?;
    Ok(ModelsResponse {
        models: sorted(state.store.model_infos(id.owner.clone()).await?),
        discovery_enabled: true,
        partial,
        warnings,
    })
}
