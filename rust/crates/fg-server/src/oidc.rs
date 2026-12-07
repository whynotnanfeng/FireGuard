//! OIDC（OAuth2 Authorization Code）最小可用 SSO 接入（M5-03）。
//!
//! 配置（全部通过环境变量，未配置时 `/auth/oidc/start` 返回 501）：
//! - `OIDC_ISSUER`：IdP issuer，用于 `/.well-known/openid-configuration` discovery；
//! - `OIDC_CLIENT_ID` / `OIDC_CLIENT_SECRET`：客户端凭据；
//! - `OIDC_REDIRECT_URI`：本地回调地址（必须与 IdP 注册值一致）；
//! - `OIDC_AUTO_PROVISION`：可选，`1/true/yes/on` 时未知用户按 viewer 自动创建；
//! - `OIDC_REQUIRE_ID_TOKEN`：可选，`1/true/yes/on` 时强制要求 token 响应携带 id_token。
//!
//! 安全边界：
//! - `state` 在服务端内存保存 60 秒且一次性消费，防 CSRF；
//! - `nonce` 与 `state` 一起保存，回调时校验 id_token 中的 `nonce` 必须一致；
//! - token 响应含 `id_token` 时按 discovery 的 `jwks_uri` 拉取 JWKS 并验签
//!   （仅 RS256），校验 `kid`/签名/`iss`/`aud`/`exp`（60s skew）/`nonce`；
//!   任何一步失败都返回稳定的 `oidc_invalid_id_token`，具体原因只写日志与审计；
//! - 无 `id_token` 时降级为 userinfo：token 端点由 client_secret 认证、userinfo 走 TLS，
//!   因此只接受“IdP 不签发 id_token”的 IdP；需要强制验签时设置 `OIDC_REQUIRE_ID_TOKEN=1`；
//! - token/secret 不写日志、不出现在错误响应中，错误只返回稳定错误码。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use jsonwebtoken::jwk::{Jwk, JwkSet};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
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
/// JWKS 缓存有效期：10 分钟内不重复拉取；轮换后的即时生效尚未实现（见未解决项）。
const JWKS_TTL: Duration = Duration::from_secs(600);
/// id_token 过期/生效时间允许的时钟偏差。
const CLOCK_SKEW_SECS: u64 = 60;
const OIDC_SCOPE: &str = "openid email profile";

#[derive(Debug, Clone)]
struct OidcConfig {
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    auto_provision: bool,
    require_id_token: bool,
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_flag(key: &str) -> bool {
    env_non_empty(key)
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn config_from_env() -> Option<OidcConfig> {
    Some(OidcConfig {
        issuer: env_non_empty("OIDC_ISSUER")?
            .trim_end_matches('/')
            .to_string(),
        client_id: env_non_empty("OIDC_CLIENT_ID")?,
        client_secret: env_non_empty("OIDC_CLIENT_SECRET")?,
        redirect_uri: env_non_empty("OIDC_REDIRECT_URI")?,
        auto_provision: env_flag("OIDC_AUTO_PROVISION"),
        require_id_token: env_flag("OIDC_REQUIRE_ID_TOKEN"),
    })
}

#[derive(Debug, Deserialize)]
struct Discovery {
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    jwks_uri: Option<String>,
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

/// 一次尚未完成的 SSO 往返：state 与授权时下发的 nonce 绑定，60 秒过期。
struct PendingLogin {
    created: Instant,
    nonce: String,
}

static PENDING_STATES: OnceLock<Mutex<HashMap<String, PendingLogin>>> = OnceLock::new();

fn states() -> &'static Mutex<HashMap<String, PendingLogin>> {
    PENDING_STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn purge_expired(map: &mut HashMap<String, PendingLogin>) {
    let now = Instant::now();
    map.retain(|_, pending| now.duration_since(pending.created) <= STATE_TTL);
}

/// 生成 state 并同时生成 nonce；返回 `(state, nonce)`。
fn issue_state() -> (String, String) {
    let state = Uuid::new_v4().to_string();
    let nonce = Uuid::new_v4().to_string();
    let mut map = states().lock().unwrap_or_else(|err| err.into_inner());
    purge_expired(&mut map);
    map.insert(
        state.clone(),
        PendingLogin {
            created: Instant::now(),
            nonce: nonce.clone(),
        },
    );
    (state, nonce)
}

/// 一次性消费 state，返回授权时绑定到该 state 的 nonce；不存在或过期都失败。
fn consume_state(state: &str) -> Option<String> {
    let mut map = states().lock().unwrap_or_else(|err| err.into_inner());
    purge_expired(&mut map);
    map.remove(state).map(|pending| pending.nonce)
}

// ---------------------------------------------------------------- id_token 验签

#[derive(Clone)]
struct CachedJwks {
    fetched: Instant,
    keys: Vec<Jwk>,
}

static JWKS_CACHE: OnceLock<Mutex<HashMap<String, CachedJwks>>> = OnceLock::new();

fn jwks_cache() -> &'static Mutex<HashMap<String, CachedJwks>> {
    JWKS_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// id_token payload 中本系统需要的身份字段与 nonce。
#[derive(Debug, Deserialize)]
struct IdTokenClaims {
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    nonce: Option<String>,
}

impl IdTokenClaims {
    fn into_identity(self) -> Identity {
        Identity {
            sub: self.sub,
            email: self.email,
            preferred_username: self.preferred_username,
        }
    }
}

/// 拉取并缓存 JWKS（按 issuer 分键，10 分钟过期）。
///
/// 返回 `Err` 时只携带内部原因类别，调用方负责把它写日志而不暴露给客户端。
async fn load_jwks(cfg: &OidcConfig, discovery: &Discovery) -> Result<Vec<Jwk>, &'static str> {
    {
        let cache = jwks_cache().lock().unwrap_or_else(|err| err.into_inner());
        if let Some(cached) = cache.get(&cfg.issuer) {
            if cached.fetched.elapsed() <= JWKS_TTL {
                return Ok(cached.keys.clone());
            }
        }
    }

    let uri = discovery.jwks_uri.as_deref().ok_or("jwks_unavailable")?;
    let client = http_client().map_err(|_| "jwks_unavailable")?;
    let resp = client.get(uri).send().await.map_err(|err| {
        tracing::warn!("[OIDC] JWKS 请求失败: {err}");
        "jwks_unavailable"
    })?;
    if !resp.status().is_success() {
        tracing::warn!("[OIDC] JWKS 返回 {}", resp.status());
        return Err("jwks_unavailable");
    }
    let set = resp.json::<JwkSet>().await.map_err(|err| {
        tracing::warn!("[OIDC] JWKS 解析失败: {err}");
        "jwks_unavailable"
    })?;
    if set.keys.is_empty() {
        return Err("jwks_unavailable");
    }

    let keys = set.keys;
    let mut cache = jwks_cache().lock().unwrap_or_else(|err| err.into_inner());
    cache.insert(
        cfg.issuer.clone(),
        CachedJwks {
            fetched: Instant::now(),
            keys: keys.clone(),
        },
    );
    Ok(keys)
}

/// 把 jsonwebtoken 的错误归类为可写日志的原因类别。
fn classify_id_token_error(kind: &jsonwebtoken::errors::ErrorKind) -> &'static str {
    use jsonwebtoken::errors::ErrorKind;
    match kind {
        ErrorKind::ExpiredSignature => "expired",
        ErrorKind::InvalidSignature => "signature",
        ErrorKind::InvalidAudience => "audience",
        ErrorKind::InvalidIssuer => "issuer",
        ErrorKind::MissingRequiredClaim(_) => "missing_claim",
        _ => "invalid",
    }
}

/// 验签并校验 id_token，成功返回身份字段（`sub`/`email`/`preferred_username`）。
///
/// 仅接受 RS256；`kid` 必须能在 JWKS 中匹配；校验签名、`iss`、`aud`、`exp`
/// （允许 60s 时钟偏差）以及 `nonce`。失败结果只返回原因类别，不含任何 token 内容。
async fn verify_id_token(
    cfg: &OidcConfig,
    discovery: &Discovery,
    id_token: &str,
    expected_nonce: &str,
) -> Result<Identity, &'static str> {
    let header = decode_header(id_token).map_err(|_| "malformed")?;
    if header.alg != Algorithm::RS256 {
        return Err("unsupported_alg");
    }
    let kid = header
        .kid
        .as_deref()
        .filter(|kid| !kid.is_empty())
        .ok_or("missing_kid")?;

    let keys = load_jwks(cfg, discovery).await?;
    let jwk = keys
        .iter()
        .find(|jwk| jwk.common.key_id.as_deref() == Some(kid))
        .ok_or("unknown_kid")?;
    let key = DecodingKey::from_jwk(jwk).map_err(|_| "invalid_jwk")?;

    let mut validation = Validation::new(Algorithm::RS256);
    validation.leeway = CLOCK_SKEW_SECS;
    validation.set_issuer(&[cfg.issuer.as_str()]);
    validation.set_audience(&[cfg.client_id.as_str()]);
    let data = decode::<IdTokenClaims>(id_token, &key, &validation)
        .map_err(|err| classify_id_token_error(err.kind()))?;

    let claims = data.claims;
    if claims.nonce.as_deref() != Some(expected_nonce) {
        return Err("nonce");
    }
    Ok(claims.into_identity())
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

    let (state_param, nonce) = issue_state();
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

/// 降级身份来源：IdP 不签发 id_token 时，token 端点已用 client_secret 认证，
/// userinfo 走 TLS，因此可以把它作为身份来源；无法验签，所以只在没有 id_token 时使用。
async fn fetch_identity(
    discovery: &Discovery,
    tokens: &TokenResponse,
) -> ApiResult<Option<Identity>> {
    let (Some(access_token), Some(userinfo)) = (
        tokens.access_token.as_deref(),
        discovery.userinfo_endpoint.as_deref(),
    ) else {
        return Ok(None);
    };
    let client = http_client()?;
    let resp = client
        .get(userinfo)
        .header(header::AUTHORIZATION, format!("Bearer {access_token}"))
        .send()
        .await;
    match resp {
        Ok(resp) if resp.status().is_success() => match resp.json::<Identity>().await {
            Ok(identity) => Ok(Some(identity)),
            Err(err) => {
                tracing::warn!("[OIDC] userinfo 响应解析失败: {err}");
                Ok(None)
            }
        },
        Ok(resp) => {
            tracing::warn!("[OIDC] userinfo 返回 {}", resp.status());
            Ok(None)
        }
        Err(err) => {
            tracing::warn!("[OIDC] userinfo 请求失败: {err}");
            Ok(None)
        }
    }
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

/// 记录一次 SSO 拒绝；具体原因只进审计/日志，不返回给客户端。
async fn deny_sso(state: &AppState, ip: &str, detail: &str) {
    crate::audit::record_actor(state, "", "", "login", "session", detail, ip, "sso_denied").await;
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
    let expected_nonce = match consume_state(state_param) {
        Some(nonce) => nonce,
        None => {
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
    };
    let code = q
        .code
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("missing_code"))?;

    let discovery = discover(&cfg).await?;
    let tokens = exchange_code(&cfg, &discovery, code).await?;
    let identity =
        if let Some(id_token) = tokens.id_token.as_deref().filter(|value| !value.is_empty()) {
            match verify_id_token(&cfg, &discovery, id_token, &expected_nonce).await {
                Ok(identity) => Some(identity),
                Err(reason) => {
                    tracing::warn!("[OIDC] id_token 校验失败: {reason}");
                    deny_sso(&state, &ip, &format!("sso_denied reason={reason}")).await;
                    return Err(ApiError::unauthorized("oidc_invalid_id_token"));
                }
            }
        } else if cfg.require_id_token {
            tracing::warn!("[OIDC] OIDC_REQUIRE_ID_TOKEN=1 但 token 响应缺少 id_token");
            deny_sso(&state, &ip, "sso_denied reason=missing_id_token").await;
            return Err(ApiError::unauthorized("oidc_invalid_id_token"));
        } else {
            // 降级：IdP 不签发 id_token 时才允许依赖 userinfo（见模块文档）。
            fetch_identity(&discovery, &tokens).await?
        };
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
