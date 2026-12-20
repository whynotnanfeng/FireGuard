//! JWT（HS256）认证与当前用户提取器。
//!
//! 为了保持与 Python 版 token 完全兼容且避免引入 C 依赖，这里直接实现
//! HS256 的签发与校验（格式与 PyJWT 一致）。

use axum::extract::FromRequestParts;
use axum::http::header::{AUTHORIZATION, COOKIE};
use axum::http::request::Parts;
use axum::http::HeaderMap;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{Duration, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::error::ApiError;
use fg_app::rbac::{Principal, Role};
use fg_app::state::AppState;
use fg_domain::time::now_epoch_ms;
use fg_store::models::UserRow;
use fg_store::repo::UserRepository;

type HmacSha256 = Hmac<Sha256>;

/// 媒体票据有效期：只够浏览器发起一次播放请求，避免长期 JWT 进入 URL。
pub const MEDIA_TICKET_TTL_SECONDS: i64 = 60;

const COOKIE_NAME: &str = "fg_token";

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    #[serde(default)]
    pub username: Option<String>,
    /// 短期票据用途标记（如 `ws`）；普通访问 token 为空。
    #[serde(default)]
    pub scope: Option<String>,
    /// 角色代码（snake_case）。旧 token 没有该字段时按 `viewer` 降级处理。
    #[serde(default)]
    pub roles: Vec<String>,
    /// 所属组织。旧 token 没有该字段时按空组织处理。
    #[serde(default)]
    pub org_id: Option<String>,
    pub exp: usize,
}

#[derive(Serialize)]
struct Header {
    alg: &'static str,
    typ: &'static str,
}

fn sign(secret: &str, signing_input: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(signing_input.as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

pub fn create_token(
    user_id: &str,
    username: &str,
    secret: &str,
    minutes: i64,
) -> Result<String, ApiError> {
    create_token_with_access(user_id, username, secret, minutes, &[], None)
}

/// 签发携带角色与组织的访问 token。
///
/// 登录与 `/auth/me` 使用；旧调用方（无角色信息）走 [`create_token`] 得到空角色，
/// 中间件以数据库中的用户行为权威来源，空角色按最小权限降级。
pub fn create_token_with_access(
    user_id: &str,
    username: &str,
    secret: &str,
    minutes: i64,
    roles: &[String],
    org_id: Option<&str>,
) -> Result<String, ApiError> {
    let claims = Claims {
        sub: user_id.to_string(),
        username: Some(username.to_string()),
        scope: None,
        roles: roles.to_vec(),
        org_id: org_id.map(str::to_string),
        exp: (Utc::now() + Duration::minutes(minutes)).timestamp() as usize,
    };
    encode_claims(&claims, secret)
}

/// 签发一次性 WebSocket 票据。
///
/// 浏览器无法给 WebSocket 设置 Authorization 头，长期 JWT 只能塞进 URL，
/// 容易进日志/历史记录。票据只允许 WS 握手使用，且默认 60 秒过期。
pub fn create_ws_ticket(user_id: &str, secret: &str, seconds: i64) -> Result<String, ApiError> {
    let claims = Claims {
        sub: user_id.to_string(),
        username: None,
        scope: Some("ws".to_string()),
        roles: Vec::new(),
        org_id: None,
        exp: (Utc::now() + Duration::seconds(seconds.max(1))).timestamp() as usize,
    };
    encode_claims(&claims, secret)
}

/// 签发一次性的媒体访问票据。
///
/// `<video>/<img>` 等媒体标签无法携带 Authorization，只能把凭证放进 URL；
/// 为限制泄露面，票据 scope 固定为 `media`，有效期 60 秒，且不能当访问 token 使用。
pub fn create_media_ticket(user_id: &str, secret: &str, seconds: i64) -> Result<String, ApiError> {
    let claims = Claims {
        sub: user_id.to_string(),
        username: None,
        scope: Some("media".to_string()),
        roles: Vec::new(),
        org_id: None,
        exp: (Utc::now() + Duration::seconds(seconds.max(1))).timestamp() as usize,
    };
    encode_claims(&claims, secret)
}

fn encode_claims(claims: &Claims, secret: &str) -> Result<String, ApiError> {
    let header = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&Header {
            alg: "HS256",
            typ: "JWT",
        })
        .map_err(|err| ApiError::internal(format!("序列化失败: {err}")))?,
    );
    let payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(claims)
            .map_err(|err| ApiError::internal(format!("序列化失败: {err}")))?,
    );
    let signing_input = format!("{header}.{payload}");
    let signature = sign(secret, &signing_input);
    Ok(format!("{signing_input}.{signature}"))
}

fn decode_claims(token: &str, secret: &str) -> Result<Claims, ApiError> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(ApiError::unauthorized("Could not validate credentials"));
    }
    let expected = sign(secret, &format!("{}.{}", parts[0], parts[1]));
    if !constant_time_eq(expected.as_bytes(), parts[2].as_bytes()) {
        return Err(ApiError::unauthorized("Could not validate credentials"));
    }
    let payload = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| ApiError::unauthorized("Could not validate credentials"))?;
    let claims: Claims = serde_json::from_slice(&payload)
        .map_err(|_| ApiError::unauthorized("Could not validate credentials"))?;
    if claims.exp < Utc::now().timestamp() as usize {
        return Err(ApiError::unauthorized("Could not validate credentials"));
    }
    Ok(claims)
}

pub fn decode_token(token: &str, secret: &str) -> Result<Claims, ApiError> {
    let claims = decode_claims(token, secret)?;
    // 短期票据不能当访问 token 使用。
    if claims.scope.is_some() {
        return Err(ApiError::unauthorized("Could not validate credentials"));
    }
    Ok(claims)
}

pub fn decode_ws_ticket(token: &str, secret: &str) -> Result<Claims, ApiError> {
    let claims = decode_claims(token, secret)?;
    if claims.scope.as_deref() != Some("ws") {
        return Err(ApiError::unauthorized("Invalid or missing ws ticket"));
    }
    Ok(claims)
}

/// 校验媒体票据；普通访问 token 与 WS 票据都会因 scope 不匹配被拒绝。
pub fn decode_media_ticket(token: &str, secret: &str) -> Result<Claims, ApiError> {
    let claims = decode_claims(token, secret)?;
    if claims.scope.as_deref() != Some("media") {
        return Err(ApiError::unauthorized("Invalid or missing media ticket"));
    }
    Ok(claims)
}

/// 从请求头提取访问 token：优先 `Authorization: Bearer`，其次登录 Cookie。
///
/// API 请求由 axios 带 Bearer；`<video>` 与 `fetch` 心跳只能依赖同源 Cookie，
/// 两条通道都必须支持，否则浏览器关闭/媒体播放会因缺少 Authorization 而失效。
pub fn extract_access_token(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(token) = value.strip_prefix("Bearer ") {
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    cookie_value(headers, COOKIE_NAME)
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookie = headers.get(COOKIE)?.to_str().ok()?;
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix(&format!("{name}=")) {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 已认证用户。
///
/// 正常情况下由 `middleware::auth_guard` 校验 token、加载用户行后放进请求
/// extensions，处理器通过提取器直接复用，避免每个 handler 再查一次库。
#[derive(Clone)]
pub struct AuthUser {
    pub user: UserRow,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(user) = parts.extensions.get::<AuthUser>() {
            return Ok(user.clone());
        }
        // 没有经过中间件时（如单独挂载的媒体路由）退回自行校验 Bearer/Cookie。
        let token = extract_access_token(&parts.headers)
            .ok_or_else(|| ApiError::unauthorized("Not authenticated"))?;
        let claims = decode_token(&token, &state.cfg.secret_key)?;
        let user = UserRepository::from_database(state.pool.clone())
            .find_by_id(&claims.sub)
            .await?
            .ok_or_else(|| ApiError::unauthorized("User not found"))?;
        Ok(AuthUser { user })
    }
}

/// 轻量当前用户提取器：与 [`AuthUser`] 同源，用于新处理器表达“只读当前身份”的意图。
#[derive(Clone)]
pub struct CurrentUser {
    pub user: UserRow,
}

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let AuthUser { user } = AuthUser::from_request_parts(parts, state).await?;
        Ok(CurrentUser { user })
    }
}

impl AuthUser {
    /// 当前用户对应的 RBAC 主体。
    ///
    /// 角色以数据库中的 `users.roles` 为准（token 只用于携带快照）；空角色或
    /// 全部无法解析时按 `viewer` 降级，保证“旧库升级后仍有最小读权限”。
    pub fn principal(&self) -> Principal {
        let role_codes = normalised_role_codes(&self.user.roles);
        let roles: Vec<Role> = role_codes
            .iter()
            .filter_map(|code| Role::parse(code))
            .collect();
        Principal {
            user_id: self.user.id.clone(),
            tenant_id: None,
            org_id: org_id_of(&self.user),
            roles,
            role_codes,
        }
    }
}

/// 组织 id：空字符串视为未绑定。
pub fn org_id_of(user: &UserRow) -> Option<String> {
    let org = user.org_id.trim();
    (!org.is_empty()).then(|| org.to_string())
}

/// 角色代码数组：优先按 JSON 数组解析，兼容逗号分隔的历史值。
pub fn role_codes(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(values) = serde_json::from_str::<Vec<String>>(trimmed) {
        return values;
    }
    trimmed
        .split(',')
        .map(|item| item.trim().trim_matches('"').to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

/// 把数据库角色代码解析成 [`Role`]；未知代码只记录 warn 并忽略。
pub fn parse_roles(raw: &str) -> Vec<Role> {
    let mut roles = Vec::new();
    for code in role_codes(raw) {
        match Role::parse(&code) {
            Some(role) => {
                if !roles.contains(&role) {
                    roles.push(role);
                }
            }
            None => tracing::warn!("[RBAC] 忽略未知角色代码: {code}"),
        }
    }
    if roles.is_empty() {
        // 降级策略：旧 token / 未分配角色的账号按 viewer 处理。
        roles.push(Role::Viewer);
    }
    roles
}

/// 规范化的角色代码列表（保留内置与自定义角色代码，小写去重），供签发 token / 权限求值；
/// 空结果降级为 `viewer`。
pub fn normalised_role_codes(raw: &str) -> Vec<String> {
    let mut codes: Vec<String> = Vec::new();
    for code in role_codes(raw) {
        let normalized = code.trim().to_ascii_lowercase();
        if !normalized.is_empty() && !codes.contains(&normalized) {
            codes.push(normalized);
        }
    }
    if codes.is_empty() {
        codes.push(Role::Viewer.code().to_string());
    }
    codes
}

/// 内置超级管理员账号与初始密码（首次启动自动创建，登录后应在用户页自行修改权限/口令）。
pub const BUILTIN_ADMIN_USERNAME: &str = "fireadmin";
pub const BUILTIN_ADMIN_PASSWORD: &str = "fireadmin";
/// `bcrypt("fireadmin", cost=10)` 的预计算摘要：启动时无需再付一次哈希耗时。
const BUILTIN_ADMIN_HASH: &str = "$2b$10$DJjeVsg3PlKGHF9yGgivkeh0uKJsQGUC4Vrsmoncr6OgiDu0B5M0q";
pub const BUILTIN_ADMIN_ID: &str = "builtin-fireadmin";

/// 确保内置超级管理员 `fireadmin / fireadmin` 存在。
///
/// 只在缺失时创建，不覆盖已有账号（管理员改过密码/权限后不会被启动流程重置）。
/// 账号已存在但角色为空时补成系统管理员，避免旧库升级后锁死。
pub async fn ensure_builtin_admin(state: &AppState) -> bool {
    let repo = UserRepository::from_database(state.pool.clone());
    match repo.find_by_username(BUILTIN_ADMIN_USERNAME).await {
        Ok(Some(user)) => {
            if role_codes(&user.roles).is_empty() {
                let _ = repo
                    .update_access(&user.id, &user.org_id, "system_admin")
                    .await;
            }
            false
        }
        Ok(None) => {
            if let Err(err) = repo
                .insert(
                    BUILTIN_ADMIN_ID,
                    BUILTIN_ADMIN_USERNAME,
                    BUILTIN_ADMIN_HASH,
                    now_epoch_ms(),
                )
                .await
            {
                tracing::warn!("[Auth] 创建内置管理员失败: {err}");
                return false;
            }
            let _ = repo
                .update_access(BUILTIN_ADMIN_ID, "", "system_admin")
                .await;
            tracing::warn!(
                "[Auth] 已创建内置超级管理员 {BUILTIN_ADMIN_USERNAME}（初始密码 {BUILTIN_ADMIN_PASSWORD}），请登录后尽快修改密码"
            );
            true
        }
        Err(err) => {
            tracing::warn!("[Auth] 查询内置管理员失败: {err}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_roundtrip() {
        let token = create_token("user-1", "alice", "secret", 60).unwrap();
        let claims = decode_token(&token, "secret").unwrap();
        assert_eq!(claims.sub, "user-1");
        assert_eq!(claims.username.as_deref(), Some("alice"));
    }

    #[test]
    fn rejects_tampered_token() {
        let token = create_token("user-1", "alice", "secret", 60).unwrap();
        assert!(decode_token(&token, "another-secret").is_err());
        let mut parts: Vec<String> = token.split('.').map(|s| s.to_string()).collect();
        parts[1] = format!("{}x", parts[1]);
        assert!(decode_token(&parts.join("."), "secret").is_err());
    }

    #[test]
    fn rejects_expired_token() {
        let token = create_token("user-1", "alice", "secret", -1).unwrap();
        assert!(decode_token(&token, "secret").is_err());
    }

    #[test]
    fn ws_ticket_roundtrip_and_scope_isolation() {
        let ticket = create_ws_ticket("user-1", "secret", 60).unwrap();
        assert_eq!(decode_ws_ticket(&ticket, "secret").unwrap().sub, "user-1");
        // 票据不能当普通访问 token 使用。
        assert!(decode_token(&ticket, "secret").is_err());
        // 普通 token 也不能当票据使用。
        let token = create_token("user-1", "alice", "secret", 60).unwrap();
        assert!(decode_ws_ticket(&token, "secret").is_err());
    }

    #[test]
    fn rejects_expired_ws_ticket() {
        // create_ws_ticket 会兜底最小 1 秒，这里直接构造已过期 claims 验证校验逻辑。
        let claims = Claims {
            sub: "user-1".to_string(),
            username: None,
            scope: Some("ws".to_string()),
            roles: Vec::new(),
            org_id: None,
            exp: (Utc::now() - Duration::seconds(5)).timestamp() as usize,
        };
        let ticket = encode_claims(&claims, "secret").unwrap();
        assert!(decode_ws_ticket(&ticket, "secret").is_err());
    }

    #[test]
    fn media_ticket_roundtrip_and_scope_isolation() {
        let ticket = create_media_ticket("user-1", "secret", MEDIA_TICKET_TTL_SECONDS).unwrap();
        assert_eq!(
            decode_media_ticket(&ticket, "secret").unwrap().sub,
            "user-1"
        );

        // 媒体票据不能当访问 token 或 WS 票据使用。
        assert!(decode_token(&ticket, "secret").is_err());
        assert!(decode_ws_ticket(&ticket, "secret").is_err());

        // 访问 token 也不能当媒体票据使用。
        let token = create_token("user-1", "alice", "secret", 60).unwrap();
        assert!(decode_media_ticket(&token, "secret").is_err());
        assert!(decode_ws_ticket(&token, "secret").is_err());
    }

    #[test]
    fn rejects_expired_media_ticket() {
        let claims = Claims {
            sub: "user-1".to_string(),
            username: None,
            scope: Some("media".to_string()),
            roles: Vec::new(),
            org_id: None,
            exp: (Utc::now() - Duration::seconds(5)).timestamp() as usize,
        };
        let ticket = encode_claims(&claims, "secret").unwrap();
        assert!(decode_media_ticket(&ticket, "secret").is_err());
    }

    #[test]
    fn extract_access_token_prefers_bearer_then_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer abc".parse().unwrap());
        assert_eq!(extract_access_token(&headers).as_deref(), Some("abc"));

        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, "other=1; fg_token=xyz; x=2".parse().unwrap());
        assert_eq!(extract_access_token(&headers).as_deref(), Some("xyz"));

        assert!(extract_access_token(&HeaderMap::new()).is_none());
    }
}
