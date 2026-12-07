//! ONVIF 设备发现与取流地址接口。

use std::time::Duration;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::audit;
use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::state::AppState;

/// 用户提交的设备地址是出站请求目标，必须过出口白名单：
/// 内网摄像头放行，loopback/link-local/云元数据地址拒绝。
async fn validate_xaddr(raw: &str) -> Result<(), String> {
    let url = raw.to_string();
    tokio::task::spawn_blocking(move || {
        fg_media::netguard::validate_outbound_url(&url, &fg_media::netguard::OutboundPolicy::web())
            .map(|_| ())
            .map_err(|err| err.to_string())
    })
    .await
    .unwrap_or_else(|err| Err(format!("设备地址校验任务异常: {err}")))
}

#[derive(Deserialize)]
pub struct DiscoverRequest {
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

pub async fn discover(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Json(body): Json<DiscoverRequest>,
) -> ApiResult<Json<Value>> {
    let timeout_ms = body.timeout_ms.unwrap_or(3000).clamp(500, 10_000);
    let ip = audit::client_ip(&headers);
    let outcome = tokio::task::spawn_blocking(move || {
        fg_media::onvif::discover(Duration::from_millis(timeout_ms))
    })
    .await
    .map_err(|err| ApiError::internal(format!("发现任务异常: {err}")))?
    .map_err(|err| ApiError::internal(format!("ONVIF 发现失败: {err:#}")));

    match outcome {
        Ok(devices) => {
            audit::record(
                &state,
                Some(&auth),
                "onvif.discover",
                "onvif",
                &format!("devices={}", devices.len()),
                &ip,
                "success",
            )
            .await;
            Ok(Json(
                json!({ "devices": devices, "timeout_ms": timeout_ms }),
            ))
        }
        Err(err) => {
            audit::record(
                &state,
                Some(&auth),
                "onvif.discover",
                "onvif",
                &format!("error={}", err.detail),
                &ip,
                "failure",
            )
            .await;
            Err(err)
        }
    }
}

#[derive(Deserialize)]
pub struct StreamUriRequest {
    pub xaddr: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub profile_token: Option<String>,
}

pub async fn stream_uri(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Json(body): Json<StreamUriRequest>,
) -> ApiResult<Json<Value>> {
    let ip = audit::client_ip(&headers);
    let xaddr = body.xaddr.trim().to_string();
    if xaddr.is_empty() {
        return Err(ApiError::bad_request("缺少设备地址 xaddr"));
    }
    if let Err(reason) = validate_xaddr(&xaddr).await {
        audit::record(
            &state,
            Some(&auth),
            "onvif.stream_uri",
            "onvif",
            &format!("xaddr={xaddr} rejected={reason}"),
            &ip,
            "failure",
        )
        .await;
        return Err(ApiError::bad_request(format!("设备地址被拒绝: {reason}")));
    }

    match fg_media::onvif::resolve_stream_uri(
        &xaddr,
        &body.username,
        &body.password,
        body.profile_token.as_deref(),
    )
    .await
    {
        Ok(stream) => {
            audit::record(
                &state,
                Some(&auth),
                "onvif.stream_uri",
                "onvif",
                &format!("xaddr={xaddr} profile={}", stream.profile_token),
                &ip,
                "success",
            )
            .await;
            Ok(Json(json!({
                "rtsp_url": stream.rtsp_url,
                "profile_token": stream.profile_token,
                "profile_name": stream.profile_name,
                "profile_count": stream.profile_count,
                "device": stream.device,
            })))
        }
        Err(err) => {
            let detail = format!("{err:#}");
            audit::record(
                &state,
                Some(&auth),
                "onvif.stream_uri",
                "onvif",
                &format!("xaddr={xaddr} error={detail}"),
                &ip,
                "failure",
            )
            .await;
            Err(ApiError::bad_request(format!(
                "获取 RTSP 地址失败: {detail}"
            )))
        }
    }
}
