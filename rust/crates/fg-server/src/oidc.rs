//! OIDC（OAuth2 Authorization Code）最小可用 SSO 接入（M5-03）。
//!
//! 配置（全部通过环境变量，未配置时 `/auth/oidc/start` 返回 501）：
//! - `OIDC_ISSUER`：IdP issuer，用于 `/.well-known/openid-configuration` discovery；
//! - `OIDC_CLIENT_ID` / `OIDC_CLIENT_SECRET`：客户端凭据；
//! - `OIDC_REDIRECT_URI`：本地回调地址（必须与 IdP 注册值一致）；
//! - `OIDC_AUTO_PROVISION`：可选，`1/true/yes/on` 时未知用户按 viewer 自动创建。
//!
//! 安全边界（明确说明，避免误认为已做完整 OIDC 校验）：
//! - `state` 在服务端内存保存 60 秒且一次性消费，防 CSRF；
//! - `nonce` 仅随授权请求下发，当前实现不校验 id_token 中的 nonce；
//! - **id_token 签名不校验**：优先使用 userinfo endpoint 获取身份；只有 IdP 未提供
//!   userinfo 时才解析 id_token 的 payload（base64 解码，无签名验证）。生产接入
//!   需要补 JWKS 签名、`iss`/`aud`/`exp` 校验，见未解决项；
//! - token/secret 不写日志、不出现在错误响应中，错误只返回稳定错误码。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::{create_token_with_access, normalised_role_codes, org_id_of};
use crate::error::{ApiError, ApiResult};
use crate::routes::auth::{auth_cookie, is_secure_request};
use fg_app::state::AppState;
use fg_domain::time::{fmt_db, now_beijing};
use fg_store::repo::UserRepository;

/// state 有效期：只覆盖一次浏览器往返，过期即作废。
const STATE_TTL: Duration = Duration::from_secs(60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const OIDC_SCOPE: &str = "openid email profile";

#[derive(Debug, Clone)]
struct OidcConfig {
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    auto_provision: bool,
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn config_from_env() -> Option<OidcConfig> {
    let auto_provision = env_non_empty("OIDC_AUTO_PROVISION")
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    Some(OidcConfig {
        issuer: env_non_empty("OIDC_ISSUER")?
            .trim_end_matches('/')
            .to_string(),
        client_id: env_non_empty("OIDC_CLIENT_ID")?,
        client_secret: env_non_empty("OIDC_CLIENT_SECRET")?,
        redirect_uri: env_non_empty("OIDC_REDIRECT_URI")?,
        auto_provision,
    })
}

#[derive(Debug, Deserialize)]
struct Discovery {
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Option<Vec<String>>,
}

fn http_client() -> Result<reqwest::Client, ApiError> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|err| {
            tracing::error!("[OIDC] 创建 HTTP 客户端失败: {err}");
            ApiError::internal("oidc_client_init_failed")
        })
}

async fn discover(cfg: &OidcConfig) -> ApiResult<Discovery> {
    let url = format!("{}/.well-known/openid-configuration", cfg.issuer);
    let resp = http_client()?.get(&url).send().await.map_err(|err| {
        tracing::warn!("[OIDC] discovery 请求失败: {err}");
        ApiError::new(axum::http::StatusCode::BAD_GATEWAY, "oidc_discovery_failed")
    })?;
    if !resp.status().is_success() {
        tracing::warn!("[OIDC] discovery 返回 {}", resp.status());
        return Err(ApiError::new(
            axum::http::StatusCode::BAD_GATEWAY,
            "oidc_discovery_failed",
        ));
    }
    resp.json::<Discovery>().await.map_err(|err| {
        tracing::warn!("[OIDC] discovery 响应解析失败: {err}");
        ApiError::new(
            axum::http::StatusCode::BAD_GATEWAY,
            "oidc_discovery_invalid",
        )
    })
}

// ------------------------------------------------------------ state/nonce 存储

static PENDING_STATES: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn states() -> &'static Mutex<HashMap<String, Instant>> {
    PENDING_STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn purge_expired(map: &mut HashMap<String, Instant>) {
    let now = Instant::now();
    map.retain(|_, created| now.duration_since(*created) <= STATE_TTL);
}

fn issue_state() -> String {
    let state = Uuid::new_v4().to_string();
    let mut map = states().lock().unwrap_or_else(|err| err.into_inner());
    purge_expired(&mut map);
    map.insert(state.clone(), Instant::now());
    state
}

/// 一次性消费 state；不存在或过期都会失败（不区分原因，避免探测）。
fn consume_state(state: &str) -> bool {
    let mut map = states().lock().unwrap_or_else(|err| err.into_inner());
    purge_expired(&mut map);
    map.remove(state).is_some()
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------- 授权端点

pub async fn start(State(state): State<AppState>) -> ApiResult<Response> {
    let _ = &state;
    let Some(cfg) = config_from_env() else {
        return Err(ApiError::not_implemented(
            "OIDC 未配置：请设置 OIDC_ISSUER / OIDC_CLIENT_ID / OIDC_CLIENT_SECRET / OIDC_REDIRECT_URI",
        ));
    };
    let discovery = discover(&cfg).await?;

    let state_param = issue_state();
    let nonce = Uuid::new_v4().to_string();
    let url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}",
        discovery.authorization_endpoint,
        percent_encode(&cfg.client_id),
        percent_encode(&cfg.redirect_uri),
        percent_encode(OIDC_SCOPE),
        percent_encode(&state_param),
        percent_encode(&nonce),
    );
    // 规范要求 302 重定向到授权端点；不用 Redirect::temporary（307 会保留方法语义）。
    Ok((StatusCode::FOUND, [(header::LOCATION, url)]).into_response())
}

// ---------------------------------------------------------------- 回调端点

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct TokenResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct Identity {
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
}

impl Identity {
    /// 本地用户名映射顺序：email → preferred_username → sub。
    fn local_username(&self) -> Option<&str> {
        self.email
            .as_deref()
            .or(self.preferred_username.as_deref())
            .or(self.sub.as_deref())
    }
}

fn decode_id_token_payload(id_token: &str) -> Option<Identity> {
    let payload = id_token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn exchange_code(
    cfg: &OidcConfig,
    discovery: &Discovery,
    code: &str,
) -> ApiResult<TokenResponse> {
    let form: Vec<(&str, String)> = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code.to_string()),
        ("redirect_uri", cfg.redirect_uri.clone()),
        ("client_id", cfg.client_id.clone()),
    ];
    let methods = discovery
        .token_endpoint_auth_methods_supported
        .clone()
        .unwrap_or_default();
    let basic = methods.iter().any(|m| m == "client_secret_basic")
        && !methods.iter().any(|m| m == "client_secret_post");

    let client = http_client()?;
    let request = if basic {
        let raw = format!("{}:{}", cfg.client_id, cfg.client_secret);
        let encoded = STANDARD.encode(raw.as_bytes());
        client
            .post(&discovery.token_endpoint)
            .form(&form)
            .header(header::AUTHORIZATION, format!("Basic {encoded}"))
    } else {
        // 默认 client_secret_post（多数 IdP 的默认方式）。
        client.post(&discovery.token_endpoint).form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", cfg.redirect_uri.as_str()),
            ("client_id", cfg.client_id.as_str()),
            ("client_secret", cfg.client_secret.as_str()),
        ])
    };

    let resp = request.send().await.map_err(|err| {
        tracing::warn!("[OIDC] token 交换请求失败: {err}");
        ApiError::new(
            axum::http::StatusCode::BAD_GATEWAY,
            "oidc_token_exchange_failed",
        )
    })?;
    if !resp.status().is_success() {
        tracing::warn!("[OIDC] token 交换返回 {}", resp.status());
        return Err(ApiError::unauthorized("oidc_token_exchange_failed"));
    }
    resp.json::<TokenResponse>().await.map_err(|err| {
        tracing::warn!("[OIDC] token 响应解析失败: {err}");
        ApiError::new(axum::http::StatusCode::BAD_GATEWAY, "oidc_token_invalid")
    })
}

async fn fetch_identity(
    discovery: &Discovery,
    tokens: &TokenResponse,
) -> ApiResult<Option<Identity>> {
    if let (Some(access_token), Some(userinfo)) = (
        tokens.access_token.as_deref(),
        discovery.userinfo_endpoint.as_deref(),
    ) {
        let client = http_client()?;
        if let Ok(resp) = client
            .get(userinfo)
            .header(header::AUTHORIZATION, format!("Bearer {access_token}"))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(identity) = resp.json::<Identity>().await {
                    return Ok(Some(identity));
                }
            }
        }
        tracing::warn!("[OIDC] userinfo 获取失败，尝试解析 id_token payload");
    }
    // 最小实现：不校验签名（见模块文档的安全边界）。
    Ok(tokens.id_token.as_deref().and_then(decode_id_token_payload))
}

async fn provision_user(state: &AppState, username: &str) -> ApiResult<fg_store::models::UserRow> {
    let id = Uuid::new_v4().to_string();
    // 外部账号不需要本地密码；写入不可用的随机哈希，禁止密码登录。
    let random = Uuid::new_v4().to_string();
    let hash = tokio::task::spawn_blocking(move || bcrypt::hash(random, bcrypt::DEFAULT_COST))
        .await
        .map_err(|_| ApiError::internal("oidc_provision_failed"))?
        .map_err(|_| ApiError::internal("oidc_provision_failed"))?;
    let repo = UserRepository::from_database(state.pool.clone());
    repo.insert(&id, username, &hash, &fmt_db(now_beijing()))
        .await?;
    // 外部账号按最小权限落地：viewer + 空组织，管理员后续分配。
    repo.update_access(&id, "", "viewer").await?;
    repo.find_by_id(&id)
        .await?
        .ok_or_else(|| ApiError::internal("oidc_provision_failed"))
}

pub async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> ApiResult<(HeaderMap, Json<Value>)> {
    let ip = crate::audit::client_ip(&headers);
    let Some(cfg) = config_from_env() else {
        return Err(ApiError::not_implemented("OIDC 未配置"));
    };

    if let Some(error) = q.error.as_deref() {
        crate::audit::record_actor(
            &state,
            "",
            "",
            "login",
            "session",
            &format!("sso error={error}"),
            &ip,
            "failure",
        )
        .await;
        return Err(ApiError::unauthorized("oidc_authorization_failed"));
    }

    let state_param = q
        .state
        .as_deref()
        .ok_or_else(|| ApiError::bad_request("missing_state"))?;
    if !consume_state(state_param) {
        crate::audit::record_actor(
            &state,
            "",
            "",
            "login",
            "session",
            "sso invalid state",
            &ip,
            "denied",
        )
        .await;
        return Err(ApiError::bad_request("invalid_state"));
    }
    let code = q
        .code
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("missing_code"))?;

    let discovery = discover(&cfg).await?;
    let tokens = exchange_code(&cfg, &discovery, code).await?;
    let identity = fetch_identity(&discovery, &tokens).await?;
    let username = identity
        .as_ref()
        .and_then(Identity::local_username)
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 100)
        .ok_or_else(|| ApiError::unauthorized("oidc_identity_missing"))?
        .to_string();

    let repo = UserRepository::from_database(state.pool.clone());
    let user = match repo.find_by_username(&username).await? {
        Some(user) => user,
        None if cfg.auto_provision => provision_user(&state, &username).await?,
        None => {
            crate::audit::record_actor(
                &state,
                "",
                &username,
                "login",
                "session",
                "sso user not provisioned",
                &ip,
                "failure",
            )
            .await;
            return Err(ApiError::unauthorized("oidc_user_not_provisioned"));
        }
    };

    let token = create_token_with_access(
        &user.id,
        &user.username,
        &state.cfg.secret_key,
        state.cfg.token_expire_minutes,
        &normalised_role_codes(&user.roles),
        org_id_of(&user).as_deref(),
    )?;
    let response_headers = auth_cookie(
        &token,
        state.cfg.token_expire_minutes,
        is_secure_request(&headers),
    )?;

    crate::audit::record_actor(
        &state,
        &user.id,
        &user.username,
        "login",
        "session",
        "sso",
        &ip,
        "success",
    )
    .await;

    Ok((
        response_headers,
        Json(json!({
            "access_token": token,
            "token_type": "bearer",
            "username": user.username,
            "result": "sso",
        })),
    ))
}
