//! 认证接口：注册 / 登录 / 当前用户 / 短期票据。

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::{
    create_media_ticket, create_token_with_access, create_ws_ticket, normalised_role_codes,
    org_id_of, AuthUser, MEDIA_TICKET_TTL_SECONDS,
};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit;
use fg_app::state::AppState;
use fg_domain::time::{fmt_db, fmt_iso, now_beijing, parse_dt};
use fg_store::repo::UserRepository;

#[derive(Deserialize)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

pub async fn register(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Credentials>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let ip = crate::audit::client_ip(&headers);

    // 注册频率限制放在最前面：未通过也不做任何哈希/查库，避免被刷爆 CPU。
    if let Some(retry) = ratelimit::global().check_register(&ip) {
        crate::audit::record_actor(
            &state,
            "",
            &body.username,
            "register",
            "account",
            "rate limited",
            &ip,
            "denied",
        )
        .await;
        return Err(ApiError::too_many(
            "注册尝试过于频繁，请稍后再试",
            retry.as_secs().max(1),
        ));
    }

    // P-A02：只有空库（首启管理员初始化）或显式放开时才允许注册。
    let has_users = users_exist(&state).await?;
    if has_users && !registration_env_allowed() {
        crate::audit::record_actor(
            &state,
            "",
            &body.username,
            "register",
            "account",
            "anonymous registration disabled",
            &ip,
            "denied",
        )
        .await;
        return Err(ApiError::forbidden(
            "Registration is disabled; an administrator account must be provisioned",
        ));
    }

    if body.username.chars().count() < 2 || body.username.chars().count() > 50 {
        return Err(ApiError::bad_request("Username must be 2-50 characters"));
    }
    if body.password.len() < 6 {
        return Err(ApiError::bad_request(
            "Password must be at least 6 characters",
        ));
    }

    let repo = UserRepository::from_database(state.pool.clone());
    if repo.find_by_username(&body.username).await?.is_some() {
        return Err(ApiError::bad_request("Username already taken"));
    }

    let hash = tokio::task::spawn_blocking({
        let password = body.password.clone();
        move || bcrypt::hash(password, bcrypt::DEFAULT_COST)
    })
    .await
    .map_err(|_| ApiError::internal("密码哈希失败"))?
    .map_err(|err| ApiError::internal(format!("密码哈希失败: {err}")))?;

    let id = Uuid::new_v4().to_string();
    let created = now_beijing();
    repo.insert(&id, &body.username, &hash, &fmt_db(created))
        .await?;
    // 首启用户由迁移默认值得到 system_admin；其余新账号默认 viewer，
    // 组织为空，由管理员后续在用户/组织页分配。
    if has_users {
        repo.update_access(&id, "", "viewer").await?;
    }

    crate::audit::record_actor(
        &state,
        &id,
        &body.username,
        "register",
        "account",
        "",
        &ip,
        "success",
    )
    .await;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "username": body.username,
            "created_at": fmt_iso(created),
        })),
    ))
}

/// 数据库里是否已有用户。
///
/// SQL 收敛在 `fg-store` 的 `UserRepository`，接口层不再直连数据库。
async fn users_exist(state: &AppState) -> ApiResult<bool> {
    Ok(!UserRepository::from_database(state.pool.clone())
        .is_empty()
        .await?)
}

fn registration_env_allowed() -> bool {
    std::env::var("SECURITY_ALLOW_REGISTRATION")
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// HTTPS 场景给登录 Cookie 加 `Secure`。
///
/// 当前进程不直接终结 TLS，只有反向代理会通过 `X-Forwarded-Proto` 告知原始协议；
/// 未部署代理时保持普通 Cookie，避免本地 HTTP 访问因 Secure 被浏览器丢弃。
pub(crate) fn is_secure_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(',').next().unwrap_or("").trim())
        .map(|value| value.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

pub(crate) fn auth_cookie(token: &str, minutes: i64, secure: bool) -> ApiResult<HeaderMap> {
    let mut cookie = format!(
        "fg_token={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        minutes.max(1) * 60
    );
    if secure {
        cookie.push_str("; Secure");
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(|_| ApiError::internal("生成登录 Cookie 失败"))?,
    );
    Ok(headers)
}

pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Credentials>,
) -> ApiResult<(HeaderMap, Json<Value>)> {
    let ip = crate::audit::client_ip(&headers);
    let limiter = ratelimit::global();

    if let Some(retry) = limiter.check_login(&ip, &body.username) {
        crate::audit::record_actor(
            &state,
            "",
            &body.username,
            "login",
            "session",
            "account locked",
            &ip,
            "denied",
        )
        .await;
        return Err(ApiError::locked(
            "账号因多次登录失败已临时锁定，请稍后再试",
            retry.as_secs().max(1),
        ));
    }

    let user = UserRepository::from_database(state.pool.clone())
        .find_by_username(&body.username)
        .await?;
    let Some(user) = user else {
        limiter.record_login_failure(&ip, &body.username);
        crate::audit::record_actor(
            &state,
            "",
            &body.username,
            "login",
            "session",
            "unknown user",
            &ip,
            "failure",
        )
        .await;
        return Err(ApiError::unauthorized("Incorrect username or password"));
    };

    let hash = user.password_hash.clone();
    let password = body.password.clone();
    let valid = tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash))
        .await
        .map_err(|_| ApiError::internal("密码校验失败"))?
        .unwrap_or(false);
    if !valid {
        limiter.record_login_failure(&ip, &body.username);
        crate::audit::record_actor(
            &state,
            "",
            &body.username,
            "login",
            "session",
            "invalid password",
            &ip,
            "failure",
        )
        .await;
        return Err(ApiError::unauthorized("Incorrect username or password"));
    }
    limiter.reset_login(&ip, &body.username);

    let token = create_token_with_access(
        &user.id,
        &user.username,
        &state.cfg.secret_key,
        state.cfg.token_expire_minutes,
        &normalised_role_codes(&user.roles),
        org_id_of(&user).as_deref(),
    )?;
    // 媒体资源（HLS/结果文件）由 <video>/<img> 直接请求，无法附带 Authorization。
    // 登录时下发 HttpOnly Cookie，同源请求自动携带，供 /storage、/results 校验。
    let response_headers = auth_cookie(
        &token,
        state.cfg.token_expire_minutes,
        is_secure_request(&headers),
    )?;

    let actor = AuthUser { user };
    crate::audit::record(&state, Some(&actor), "login", "session", "", &ip, "success").await;

    Ok((
        response_headers,
        Json(json!({ "access_token": token, "token_type": "bearer" })),
    ))
}

/// 为 WebSocket 握手签发短期票据，避免长期 JWT 出现在 URL 中。
pub async fn ws_ticket(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
) -> ApiResult<Json<Value>> {
    const TICKET_TTL_SECONDS: i64 = 60;
    let ticket = create_ws_ticket(&user.id, &state.cfg.secret_key, TICKET_TTL_SECONDS)?;
    Ok(Json(json!({
        "ticket": ticket,
        "expires_in": TICKET_TTL_SECONDS,
    })))
}

/// 为媒体标签/跨端场景签发 60 秒票据；`?token=` 只接受这种票据。
pub async fn media_ticket(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
) -> ApiResult<Json<Value>> {
    let ticket = create_media_ticket(&user.id, &state.cfg.secret_key, MEDIA_TICKET_TTL_SECONDS)?;
    Ok(Json(json!({
        "ticket": ticket,
        "expires_in": MEDIA_TICKET_TTL_SECONDS,
    })))
}

pub async fn me(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    headers: HeaderMap,
) -> ApiResult<(HeaderMap, Json<Value>)> {
    let created = user
        .created_at
        .as_deref()
        .and_then(parse_dt)
        .map(fmt_iso)
        .unwrap_or_default();
    // 老客户端只保存了 localStorage token；首次 /auth/me 时补发媒体 Cookie，
    // 避免升级后必须重新登录才能播放 HLS/查看结果。
    let roles = normalised_role_codes(&user.roles);
    let org_id = org_id_of(&user);
    let token = create_token_with_access(
        &user.id,
        &user.username,
        &state.cfg.secret_key,
        state.cfg.token_expire_minutes,
        &roles,
        org_id.as_deref(),
    )?;
    let response_headers = auth_cookie(
        &token,
        state.cfg.token_expire_minutes,
        is_secure_request(&headers),
    )?;
    Ok((
        response_headers,
        Json(json!({
            "id": user.id,
            "username": user.username,
            "org_id": org_id,
            "roles": roles,
            "created_at": created,
        })),
    ))
}
