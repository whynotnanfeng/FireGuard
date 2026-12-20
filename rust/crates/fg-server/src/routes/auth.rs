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
use fg_domain::time::{ms_to_iso, now_epoch_ms};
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

    // 自助注册默认开放（新账号一律为操作员，由超级管理员在用户页调整组织与角色）；
    // 仅当运维显式设置 SECURITY_DISABLE_REGISTRATION=1 时关闭。
    // 内置超级管理员由启动流程预置，不依赖“首个注册者即管理员”。
    if registration_disabled() {
        crate::audit::record_actor(
            &state,
            "",
            &body.username,
            "register",
            "account",
            "self-registration disabled by configuration",
            &ip,
            "denied",
        )
        .await;
        return Err(ApiError::forbidden(
            "管理员已关闭自助注册，请联系系统管理员开通账号",
        ));
    }

    let username = body.username.trim();
    if username.chars().count() < 2 || username.chars().count() > 50 {
        return Err(ApiError::bad_request("用户名长度需为 2-50 个字符"));
    }
    if body.password.len() < 6 {
        return Err(ApiError::bad_request("密码至少需要 6 位"));
    }
    if username.eq_ignore_ascii_case(crate::auth::BUILTIN_ADMIN_USERNAME) {
        return Err(ApiError::conflict("用户名已存在"));
    }

    let repo = UserRepository::from_database(state.pool.clone());
    if repo.find_by_username(username).await?.is_some() {
        // 与组织/规则等创建接口保持一致：重复唯一键返回 409。
        return Err(ApiError::conflict("用户名已存在"));
    }

    let hash = tokio::task::spawn_blocking({
        let password = body.password.clone();
        move || bcrypt::hash(password, bcrypt::DEFAULT_COST)
    })
    .await
    .map_err(|_| ApiError::internal("密码哈希失败"))?
    .map_err(|err| ApiError::internal(format!("密码哈希失败: {err}")))?;

    let id = Uuid::new_v4().to_string();
    let created = now_epoch_ms();
    repo.insert(&id, username, &hash, created).await?;
    // 自助注册的新账号一律为「操作员」：可执行任务、查看与处置告警、查看规则；
    // 组织为空（未归属组织），由超级管理员后续在用户页分配组织与更高角色。
    repo.update_access(&id, "", "operator").await?;

    crate::audit::record_actor(
        &state,
        &id,
        username,
        "register",
        "account",
        "role=operator",
        &ip,
        "success",
    )
    .await;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "username": username,
            "roles": ["operator"],
            "created_at": ms_to_iso(created),
        })),
    ))
}

/// `SECURITY_DISABLE_REGISTRATION=1/true/yes/on` 时关闭自助注册（默认开放）。
pub(crate) fn registration_disabled() -> bool {
    std::env::var("SECURITY_DISABLE_REGISTRATION")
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
    let created = ms_to_iso(user.created_at);
    // 老客户端只保存了 localStorage token；首次 /auth/me 时补发媒体 Cookie，
    // 避免升级后必须重新登录才能播放 HLS/查看结果。
    let roles = normalised_role_codes(&user.roles);
    let org_id = org_id_of(&user);
    // 动作权限与角色名称随 /auth/me 下发：前端据此决定菜单/路由可见性，
    // 自定义角色也能立即生效，无需改前端角色白名单。
    let policy = crate::routes::organizations::load_policy(&state).await?;
    let principal = AuthUser { user: user.clone() }.principal();
    let permissions: Vec<&str> = fg_app::rbac::Action::ALL
        .iter()
        .filter(|action| policy.authorize(&principal, **action).is_allowed())
        .map(|action| action.code())
        .collect();
    let catalog = crate::routes::roles::load_catalog(&state)
        .await
        .unwrap_or_default();
    let role_names: serde_json::Map<String, Value> = catalog
        .iter()
        .map(|entry| (entry.code.clone(), json!(entry.name)))
        .collect();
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
            "permissions": permissions,
            "role_names": role_names,
            "created_at": created,
        })),
    ))
}
