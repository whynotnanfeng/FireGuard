//! 模型管理接口：列表 / 上传 / 元数据解析 / 更新 / 删除。

use std::collections::HashMap;
use std::path::Path as FsPath;
use std::time::Duration;

use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::audit;
use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::model_guard::{self, ModelLimits, ModelReject};
use fg_app::rbac::{DataScope, Principal};
use fg_app::state::AppState;
use fg_domain::time::{ms_to_iso, now_epoch_ms};
use fg_store::models::ModelRow;
use fg_store::repo::{ModelRepository, TaskRepository, UserRepository};

const DEFAULT_MODEL_LOAD_TIMEOUT_SECS: u64 = 30;

/// 模型加载超时：可由 `MODEL_LOAD_TIMEOUT_SECS` 调整，避免损坏模型长期占住阻塞线程。
fn model_load_timeout() -> Duration {
    let secs = std::env::var("MODEL_LOAD_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_MODEL_LOAD_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

fn reject_to_api(reject: ModelReject) -> ApiError {
    let status = match reject {
        ModelReject::TooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        ModelReject::ExternalData
        | ModelReject::UnsupportedOps { .. }
        | ModelReject::TooManyNodes { .. }
        | ModelReject::TooDeep { .. }
        | ModelReject::InitializerTooLarge { .. } => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::BAD_REQUEST,
    };
    ApiError::new(status, reject.message())
}

/// 在阻塞线程池中解析模型元数据并限时；失败只把可读原因返回给前端，
/// 完整 ort 错误写日志，不暴露堆栈。
async fn inspect_model(
    state: &AppState,
    path: &FsPath,
) -> ApiResult<(Vec<String>, HashMap<String, String>)> {
    let engine = state.engine.clone();
    let display_path = path.to_path_buf();
    let load_path = path.to_path_buf();
    let handle = tokio::task::spawn_blocking(move || {
        let mut runtime = engine.runtime.lock();
        runtime
            .inspect(&load_path)
            .map(|(names, map, _)| (names, map))
    });
    match tokio::time::timeout(model_load_timeout(), handle).await {
        Err(_) => Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "模型解析超时（{} 秒），请确认运行环境后重试",
                model_load_timeout().as_secs()
            ),
        )),
        Ok(Err(join_err)) => Err(ApiError::internal(format!("模型解析任务异常: {join_err}"))),
        Ok(Ok(Err(err))) => {
            tracing::warn!("模型加载失败 {}: {err:#}", display_path.display());
            Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "模型加载失败：文件损坏或包含不支持的算子",
            ))
        }
        Ok(Ok(Ok(value))) => Ok(value),
    }
}

struct UploadedFile {
    filename: String,
    path: std::path::PathBuf,
}

async fn read_multipart(
    mut multipart: Multipart,
    temp_dir: &std::path::Path,
) -> ApiResult<(HashMap<String, String>, Option<UploadedFile>)> {
    let mut fields = HashMap::new();
    let mut file = None;
    let mut index = 0usize;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|err| ApiError::bad_request(format!("表单解析失败: {err}")))?
    {
        let name = field.name().unwrap_or_default().to_string();
        let filename = field.file_name().map(|f| f.to_string());
        if filename.is_some() || name == "file" {
            let filename = filename.unwrap_or_else(|| "upload.onnx".to_string());
            let safe = crate::routes::upload::sanitize_filename(&filename);
            let path = crate::routes::upload::stream_field_to_file(
                field,
                temp_dir,
                &index.to_string(),
                &safe,
            )
            .await?;
            index += 1;
            file = Some(UploadedFile {
                filename: safe,
                path,
            });
        } else {
            let value = field
                .text()
                .await
                .map_err(|err| ApiError::bad_request(format!("读取表单字段失败: {err}")))?;
            fields.insert(name, value);
        }
    }
    Ok((fields, file))
}

/// 模型可见性：属主本人，或按属主所属组织落在主体数据范围内。
///
/// 模型行没有组织列，因此用属主用户的 `org_id` 近似；`Own` 范围只能看自己。
async fn model_visible(state: &AppState, principal: &Principal, row: &ModelRow) -> ApiResult<bool> {
    if row.user_id == principal.user_id {
        return Ok(true);
    }
    let policy = crate::routes::organizations::load_policy(state).await?;
    if matches!(policy.data_scope(principal), DataScope::Own) {
        return Ok(false);
    }
    let Some(owner) = UserRepository::from_database(state.pool.clone())
        .find_by_id(&row.user_id)
        .await?
    else {
        return Ok(false);
    };
    let org = owner.org_id.trim();
    Ok(if org.is_empty() {
        matches!(policy.data_scope(principal), DataScope::All)
    } else {
        policy.can_see_task(principal, &row.user_id, Some(org))
    })
}

fn model_to_json(m: &ModelRow) -> Value {
    json!({
        "id": m.id,
        "name": m.name,
        "format": m.format,
        "input_types": serde_json::from_str::<Value>(&m.input_types).unwrap_or(json!([])),
        "description": m.description,
        "status": m.status,
        "label_config": m.label_config.as_ref().and_then(|s| serde_json::from_str::<Value>(s).ok()),
        "default_threshold": m.default_threshold,
        "class_names": serde_json::from_str::<Value>(&m.class_names).unwrap_or(json!([])),
        "created_at": ms_to_iso(m.created_at),
    })
}

#[derive(Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    pub skip: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
}

pub async fn list(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Query(query): Query<PageQuery>,
) -> ApiResult<Json<Value>> {
    let skip = query.skip.unwrap_or(0).max(0);
    let limit = query.limit.unwrap_or(20).clamp(1, 500);
    let principal = AuthUser { user }.principal();
    let owners = crate::routes::tasks::visible_owner_ids(&state, &principal).await?;
    let repo = ModelRepository::from_database(state.pool.clone());

    let (total, items) = if owners.len() == 1 {
        repo.list_models(&owners[0], skip, limit).await?
    } else {
        // 与任务列表同样按可见属主归并；模型行没有组织列，只能通过属主组织判定。
        let fetch = (skip + limit).clamp(1, 5000);
        let mut merged: Vec<ModelRow> = Vec::new();
        for owner in &owners {
            let (_, rows) = repo.list_models(owner, 0, fetch).await?;
            merged.extend(rows);
        }
        merged.sort_by_key(|row| std::cmp::Reverse(row.created_at));
        merged.dedup_by(|a, b| a.id == b.id);
        let total = merged.len() as i64;
        let page = merged
            .into_iter()
            .skip(skip as usize)
            .take(limit as usize)
            .collect();
        (total, page)
    };
    Ok(Json(json!({
        "total": total,
        "items": items.iter().map(model_to_json).collect::<Vec<_>>(),
    })))
}

pub async fn analyze(
    State(state): State<AppState>,
    AuthUser { user: _ }: AuthUser,
    multipart: Multipart,
) -> ApiResult<Json<Value>> {
    let temp = crate::routes::upload::temp_dir(&state.cfg.data_dir);
    let (_, file) = read_multipart(multipart, &temp.0).await?;
    let Some(file) = file else {
        return Err(ApiError::bad_request("缺少模型文件"));
    };
    let limits = ModelLimits::from_env();
    model_guard::validate_model_file(&file.path, &file.filename, &limits).map_err(reject_to_api)?;
    let (class_names, label_map) = inspect_model(&state, &file.path).await?;
    Ok(Json(json!({
        "label_config": label_map,
        "class_names": class_names,
        "default_threshold": 0.25,
    })))
}

pub async fn create(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = &auth.user;
    let model_dir = state.cfg.models_dir.join(&user.id);
    let temp = crate::routes::upload::temp_dir(&model_dir);
    let (fields, file) = read_multipart(multipart, &temp.0).await?;
    let Some(file) = file else {
        return Err(ApiError::bad_request("缺少模型文件"));
    };
    let name = fields
        .get("name")
        .cloned()
        .unwrap_or_else(|| "未命名模型".to_string());
    let input_types: Vec<String> = fields
        .get("input_types")
        .and_then(|v| serde_json::from_str(v).ok())
        .unwrap_or_else(|| vec!["rgb".to_string()]);
    if input_types.is_empty() || input_types.iter().any(|t| t != "rgb" && t != "ir") {
        return Err(ApiError::bad_request(
            "input_types must be JSON array of \"rgb\"/\"ir\"",
        ));
    }

    // 客户端上传幂等键：浏览器偶发在服务端成功落库后收不到响应（Network Error），
    // 自动/手动重试时带同一个 `upload_id`，这里直接返回已创建的模型，避免重复模型与重复文件。
    // 放在模型校验/解析之前：命中重复时无需再加载一次 ONNX。
    let repo = ModelRepository::from_database(state.pool.clone());
    let requested_id = fields
        .get("upload_id")
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok());
    let mut id = Uuid::new_v4().to_string();
    if let Some(requested) = requested_id {
        let key = requested.to_string();
        if let Some(existing) = repo.model(&key).await? {
            if existing.user_id == user.id {
                return Ok((StatusCode::OK, Json(model_to_json(&existing))));
            }
        } else {
            id = key;
        }
    }

    let limits = ModelLimits::from_env();
    // 先校验再加载：违规文件在落盘前就被拒绝，磁盘上不会留下半成品。
    model_guard::validate_model_file(&file.path, &file.filename, &limits).map_err(reject_to_api)?;
    let (class_names, label_map) = inspect_model(&state, &file.path).await?;
    tokio::fs::create_dir_all(&model_dir).await?;
    let file_path = model_dir.join(format!("{id}.onnx"));
    // 临时文件与目标同卷，rename 是原子操作，不会出现半个模型文件被加载。
    tokio::fs::rename(&file.path, &file_path).await?;

    let label_config = fields
        .get("label_config")
        .filter(|v| !v.is_empty() && *v != "null")
        .cloned()
        .or_else(|| {
            if label_map.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&label_map).unwrap_or_else(|_| "{}".to_string()))
            }
        });

    let created = now_epoch_ms();
    repo.insert_model(&fg_store::repo::NewModel {
        id: &id,
        user_id: &user.id,
        name: &name,
        input_types: &serde_json::to_string(&input_types).unwrap_or_else(|_| "[]".to_string()),
        file_path: &file_path.to_string_lossy(),
        description: &fields.get("description").cloned().unwrap_or_default(),
        label_config: label_config.as_deref(),
        class_names: &serde_json::to_string(&class_names).unwrap_or_else(|_| "[]".to_string()),
        created_at: created,
    })
    .await?;

    audit::record(
        &state,
        Some(&auth),
        "model.upload",
        &format!("model:{id}"),
        &format!("name={name}"),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    let row = repo
        .model(&id)
        .await?
        .ok_or_else(|| ApiError::not_found("Model not found"))?;
    Ok((StatusCode::CREATED, Json(model_to_json(&row))))
}

pub async fn get(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(model_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = ModelRepository::from_database(state.pool.clone())
        .model(&model_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Model not found"))?;
    let principal = AuthUser { user }.principal();
    if !model_visible(&state, &principal, &row).await? {
        return Err(ApiError::not_found("Model not found"));
    }
    Ok(Json(model_to_json(&row)))
}

#[derive(Deserialize)]
pub struct ModelUpdate {
    pub name: Option<String>,
    pub description: Option<String>,
    pub label_config: Option<Value>,
    /// 支持输入类型（rgb / ir）；缺省时保留原值。
    pub input_types: Option<Vec<String>>,
    /// 模型默认置信度阈值；缺省时保留原值。
    pub default_threshold: Option<f64>,
}

/// 输入类型只允许 rgb / ir，且至少一种。
fn validate_input_types(input_types: &[String]) -> ApiResult<()> {
    if input_types.is_empty() || input_types.iter().any(|t| t != "rgb" && t != "ir") {
        return Err(ApiError::bad_request(
            "input_types must be JSON array of \"rgb\"/\"ir\"",
        ));
    }
    Ok(())
}

pub async fn update(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(model_id): Path<String>,
    Json(body): Json<ModelUpdate>,
) -> ApiResult<Json<Value>> {
    let repo = ModelRepository::from_database(state.pool.clone());
    let row = repo
        .model(&model_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Model not found"))?;
    let principal = auth.principal();
    if !model_visible(&state, &principal, &row).await? {
        return Err(ApiError::not_found("Model not found"));
    }

    let name = body
        .name
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| row.name.clone());
    let input_types = body.input_types.unwrap_or_else(|| {
        serde_json::from_str::<Vec<String>>(&row.input_types).unwrap_or_else(|_| vec!["rgb".into()])
    });
    validate_input_types(&input_types)?;
    let default_threshold = body.default_threshold.unwrap_or(row.default_threshold);
    if !default_threshold.is_finite() || !(0.0..=1.0).contains(&default_threshold) {
        return Err(ApiError::bad_request(
            "default_threshold must be between 0 and 1",
        ));
    }
    // null 表示显式清空映射；缺省则保留原值。
    let label_config = match body.label_config {
        Some(Value::Null) => None,
        Some(value) => Some(serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())),
        None => row.label_config.clone(),
    };

    repo.update_model(
        &model_id,
        &name,
        &body.description.unwrap_or_else(|| row.description.clone()),
        &serde_json::to_string(&input_types).unwrap_or_else(|_| "[\"rgb\"]".to_string()),
        label_config.as_deref(),
        default_threshold,
    )
    .await?;

    // 模型的标签映射/阈值/输入类型参与检测计划构建；递增引用任务的配置版本，
    // 让正在运行的任务在 5 秒内热加载新配置（否则要 stop→execute 才生效）。
    match repo.tasks_referencing_model(&model_id).await {
        Ok(task_ids) => {
            for task_id in task_ids {
                if let Err(err) = TaskRepository::from_database(state.pool.clone())
                    .bump_config_version(&task_id)
                    .await
                {
                    tracing::warn!(
                        "[Model] 更新模型 {model_id} 后递增任务 {task_id} 配置版本失败: {err}"
                    );
                }
            }
        }
        Err(err) => tracing::warn!("[Model] 查询引用任务失败 model={model_id}: {err}"),
    }

    audit::record(
        &state,
        Some(&auth),
        "model.update",
        &format!("model:{model_id}"),
        &format!("name={name}"),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    let updated = repo
        .model(&model_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Model not found"))?;
    Ok(Json(model_to_json(&updated)))
}

pub async fn delete(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(model_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let repo = ModelRepository::from_database(state.pool.clone());
    let row = repo
        .model(&model_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Model not found"))?;
    if !model_visible(&state, &auth.principal(), &row).await? {
        return Err(ApiError::not_found("Model not found"));
    }

    let ids = repo.tasks_referencing_model(&model_id).await?;
    if !ids.is_empty() {
        return Err(ApiError::conflict(format!(
            "Cannot delete model: currently used by tasks {ids:?}"
        )));
    }

    if !row.file_path.is_empty() {
        let _ = std::fs::remove_file(&row.file_path);
    }
    state
        .engine
        .runtime
        .lock()
        .unload_model(std::path::Path::new(&row.file_path));
    repo.delete_model(&model_id).await?;

    audit::record(
        &state,
        Some(&auth),
        "model.delete",
        &format!("model:{model_id}"),
        &format!("name={}", row.name),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    Ok(Json(json!({ "message": "Model deleted" })))
}
