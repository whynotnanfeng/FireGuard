//! 任务生命周期：编辑、检测配置、删除、执行、停止与快照。

use std::collections::HashSet;
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::audit;
use crate::auth::AuthUser;
use crate::dispatch;
use crate::error::{ApiError, ApiResult};
use crate::routes::scheduler;
use fg_app::state::AppState;
use fg_domain::time::{fmt_db, naive_to_epoch_ms, now_beijing};
use fg_store::models::TaskRow;
use uuid::Uuid;

use super::{load_task, primary_model, record_abs_ms, record_iso, task_models_json, task_to_json};

/// 会话归属标识：`{profile}-{pid}`。
///
/// 同一进程内重入用同一个 owner（续存重跑可重新 claim）；另一个进程 pid
/// 不同，claim 失败即返回 409，避免跨节点双启。
fn session_owner(profile: &str) -> String {
    format!("{profile}-{}", std::process::id())
}

/// 流任务启动期间的会话租约守卫。
///
/// claim 成功后才创建；启动中途任何 `?` 提前返回都会在 Drop 里异步释放，
/// 避免任务被一个没真正跑起来的 owner 锁死。真正启动成功后调用 [`keep`]
/// 把归属交给运行中的会话。
struct SessionLease {
    pool: fg_store::Database,
    task_id: String,
    owner: String,
    held: bool,
}

impl SessionLease {
    fn keep(mut self) {
        self.held = false;
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        let pool = self.pool.clone();
        let task_id = self.task_id.clone();
        let owner = self.owner.clone();
        tokio::spawn(async move {
            let _ = fg_store::repo::TaskRepository::from_database(pool)
                .release_session(&task_id, &owner)
                .await;
        });
    }
}

/// 进程内 execute 互斥集合。
///
/// 只覆盖“启动/登记”关键区：流任务在 session 插入 `engine.streams` 后即释放，
/// 文件任务在 spawn 后释放。不能锁住整个运行期，否则 stop 无法进入，
/// 用户在任务运行中也永远点不动停止。
fn executing_tasks() -> &'static Mutex<HashSet<String>> {
    static EXECUTING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    EXECUTING.get_or_init(|| Mutex::new(HashSet::new()))
}

/// RAII：函数返回（含 `?` 提前返回）时自动释放任务占用。
struct ExecuteClaim {
    task_id: String,
}

impl Drop for ExecuteClaim {
    fn drop(&mut self) {
        let mut set = executing_tasks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set.remove(&self.task_id);
    }
}

/// 登记一次 execute；已有同任务在执行关键区时返回 `None`（并发双击不双启）。
fn claim_execute(task_id: &str) -> Option<ExecuteClaim> {
    let mut set = executing_tasks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if set.insert(task_id.to_string()) {
        Some(ExecuteClaim {
            task_id: task_id.to_string(),
        })
    } else {
        None
    }
}

#[derive(Deserialize)]
pub struct TaskUpdate {
    pub name: Option<String>,
    pub description: Option<String>,
}

pub async fn update(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
    Json(body): Json<TaskUpdate>,
) -> ApiResult<Json<Value>> {
    let row = load_task(&state, &task_id, &user.id).await?;
    if row.status != "pending" {
        return Err(ApiError::bad_request(
            "Can only edit tasks in pending status",
        ));
    }
    let name = body.name.unwrap_or(row.name);
    let description = body.description.unwrap_or(row.description);
    fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .update_name_desc(&task_id, &name, &description, &fmt_db(now_beijing()))
        .await?;
    let updated = load_task(&state, &task_id, &user.id).await?;
    let (model_id, model_name) = primary_model(&state, &task_id).await;
    let tms = task_models_json(&state, &task_id).await;
    Ok(Json(task_to_json(
        &state, &updated, &model_id, model_name, tms,
    )))
}

#[derive(Deserialize)]
pub struct DetectionConfigUpdate {
    pub detection_config: Value,
}

pub async fn update_detection_config(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(task_id): Path<String>,
    Json(body): Json<DetectionConfigUpdate>,
) -> ApiResult<Json<Value>> {
    let user = &auth.user;
    let row = load_task(&state, &task_id, &user.id).await?;
    // 运行中允许热更检测配置（阈值/融合参数），由流会话的配置版本 watcher 生效；
    // 任务类型、源地址等不可热更项不在本接口内。
    // 版本号由服务端写入，避免前端传入旧值导致配置指纹与算法不一致。
    let mut config = body.detection_config;
    if let Some(obj) = config.as_object_mut() {
        obj.insert(
            "fusion_profile_version".into(),
            json!(fg_contracts::runmeta::FUSION_PROFILE_VERSION),
        );
    }
    fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .update_detection_config(
            &task_id,
            &serde_json::to_string(&config).unwrap_or_else(|_| "{}".into()),
            &fmt_db(now_beijing()),
        )
        .await?;
    let version = fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .bump_config_version(&task_id)
        .await?;
    audit::record(
        &state,
        Some(&auth),
        "task.config.update",
        &format!("task:{task_id}"),
        &format!("name={} config_version={version}", row.name),
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    Ok(Json(json!({
        "message": "Detection config updated",
        "config_version": version,
    })))
}

/// 热变更请求：结构与创建任务时的 `model_ids` 一致。
#[derive(Deserialize)]
pub struct TaskModelsUpdate {
    pub model_ids: Vec<TaskModelBinding>,
    /// 可选：仅合并融合/阈值相关字段，保留保留策略等任务级配置。
    #[serde(default)]
    pub detection_config: Option<Value>,
}

#[derive(Deserialize)]
pub struct TaskModelBinding {
    pub model_id: String,
    #[serde(default)]
    pub weight: Option<f64>,
    #[serde(default)]
    pub per_class_thresholds: Option<Value>,
    #[serde(default)]
    pub enabled_classes: Option<Value>,
}

/// `PUT /api/tasks/{id}/models`：运行时增删模型分支、改权重/阈值。
///
/// 视频流任务允许在 running/initializing 状态下热更，引擎 watcher 在
/// `config_version` 变化后重建计划，无需 stop→execute。
/// 文件任务（图片/视频）没有可交换的推理会话，运行中修改会误导用户，
/// 因此明确返回 409 并要求重新执行。
pub async fn update_models(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(task_id): Path<String>,
    Json(body): Json<TaskModelsUpdate>,
) -> ApiResult<Json<Value>> {
    let user = &auth.user;
    let row = load_task(&state, &task_id, &user.id).await?;
    if row.task_type != "stream"
        && matches!(
            row.status.as_str(),
            "running" | "initializing" | "queued" | "creating"
        )
    {
        return Err(ApiError::conflict(
            "文件任务运行中不支持热变更模型，请停止后重新执行",
        ));
    }
    if body.model_ids.is_empty() {
        return Err(ApiError::bad_request("至少需要绑定一个模型"));
    }

    let repo = fg_store::repo::TaskRepository::from_database(state.pool.clone());
    // 先整体校验再落库：任一模型不存在或不属于当前用户时不修改任何绑定。
    let mut normalized: Vec<(String, f64, String, String)> = Vec::new();
    for binding in &body.model_ids {
        if repo
            .model_owned(&binding.model_id, &user.id)
            .await?
            .is_none()
        {
            return Err(ApiError::not_found(format!(
                "Model {} not found",
                binding.model_id
            )));
        }
        let per_class = binding
            .per_class_thresholds
            .clone()
            .unwrap_or_else(|| json!({}));
        let enabled = binding.enabled_classes.clone().unwrap_or_else(|| json!([]));
        normalized.push((
            binding.model_id.clone(),
            binding.weight.unwrap_or(1.0),
            serde_json::to_string(&per_class).unwrap_or_else(|_| "{}".into()),
            serde_json::to_string(&enabled).unwrap_or_else(|_| "[]".into()),
        ));
    }
    // 顺序即 order_index：第一条仍为主模型，与创建任务保持同一规则。
    let entries: Vec<fg_store::repo::TaskModelEntry<'_>> = normalized
        .iter()
        .enumerate()
        .map(
            |(idx, (model_id, weight, per_class, enabled))| fg_store::repo::TaskModelEntry {
                model_id: model_id.as_str(),
                weight: *weight,
                per_class_thresholds: per_class.as_str(),
                enabled_classes: enabled.as_str(),
                order_index: idx as i64,
            },
        )
        .collect();
    repo.replace_task_models(&task_id, &entries).await?;

    if let Some(Value::Object(patch)) = body.detection_config {
        let mut config: serde_json::Map<String, Value> =
            serde_json::from_str(&row.detection_config).unwrap_or_default();
        for key in ["global_threshold", "fusion_config", "categories"] {
            if let Some(value) = patch.get(key) {
                config.insert(key.to_string(), value.clone());
            }
        }
        config.insert(
            "fusion_profile_version".into(),
            json!(fg_contracts::runmeta::FUSION_PROFILE_VERSION),
        );
        repo.update_detection_config(
            &task_id,
            &serde_json::to_string(&config).unwrap_or_else(|_| "{}".into()),
            &fmt_db(now_beijing()),
        )
        .await?;
    }

    let version = repo.bump_config_version(&task_id).await?;
    let model_ids = normalized
        .iter()
        .map(|(id, _, _, _)| id.as_str())
        .collect::<Vec<_>>()
        .join(",");
    audit::record(
        &state,
        Some(&auth),
        "task.models.update",
        &format!("task:{task_id}"),
        &format!(
            "name={} config_version={version} models={model_ids}",
            row.name
        ),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    let updated = load_task(&state, &task_id, &user.id).await?;
    let (model_id, model_name) = primary_model(&state, &task_id).await;
    let tms = task_models_json(&state, &task_id).await;
    Ok(Json(task_to_json(
        &state, &updated, &model_id, model_name, tms,
    )))
}

pub async fn delete(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = &auth.user;
    let row = load_task(&state, &task_id, &user.id).await?;
    // 停止/取消可能 join 采集与编码线程，统一放到阻塞线程池。
    let engine = state.engine.clone();
    let tid = task_id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        engine.stop_stream(&tid);
        engine.cancel_file_task(&tid);
        engine.finish_file_task(&tid);
    })
    .await;
    state.engine.broadcast_status(&task_id, "deleted", "");

    // 删除前释放会话归属；cascade 会删掉行，但先清空可避免其他进程短暂读到
    // “已被持有”的死会话（多节点部署时尤其明显）。
    let _ = fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .release_session(&task_id, &session_owner(state.cfg.profile.as_str()))
        .await;

    // 多表删除放在一个事务里，避免中途失败留下半个任务。
    fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .delete_cascade(&task_id)
        .await?;
    // 广播通道与 recent 缓存按 topic 常驻，删除任务时必须一并释放。
    state.bus.forget_task(&task_id);

    // 目录删除是阻塞 IO，移出 async worker。
    let mut dirs = Vec::new();
    if row.source_type == "upload" && !row.source_path.is_empty() {
        dirs.push(PathBuf::from(&row.source_path));
    }
    dirs.push(state.cfg.results_dir.join(&user.id).join(&task_id));
    dirs.push(state.cfg.video_storage_dir.join(&task_id));
    let _ = tokio::task::spawn_blocking(move || {
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    })
    .await;

    audit::record(
        &state,
        Some(&auth),
        "task.delete",
        &format!("task:{task_id}"),
        &format!("name={}", row.name),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    Ok(Json(json!({ "message": "Task deleted" })))
}

/// 执行本机任务的核心逻辑（不含鉴权与互斥）。
///
/// control 的本地路径、worker 内部 API 与分发失败回退共用这一份实现，避免会话
/// 抢占、续存编号与状态广播在两条链路上出现漂移。
pub async fn execute_local(state: &AppState, row: &TaskRow) -> ApiResult<Json<Value>> {
    let task_id = row.id.clone();
    if row.task_type == "stream" {
        let plans = fg_app::plans::build_plans(&state.pool, row, state.cfg.gpu_auto).await?;
        let run_hash = fg_contracts::runmeta::run_config_hash(
            &row.task_type,
            &row.input_types,
            &row.detection_config,
            &plans,
        );

        // M2-05：在停机前抢占会话归属。其他进程持有时直接 409，不能先把本地
        // 画面停掉再发现抢不到；同一进程重入（续存重跑）允许 claim 成功。
        let owner = session_owner(state.cfg.profile.as_str());
        let session_id = Uuid::new_v4().to_string();
        let claimed = fg_store::repo::TaskRepository::from_database(state.pool.clone())
            .claim_session(&task_id, &owner, &session_id)
            .await?;
        if !claimed {
            return Err(ApiError::conflict("任务已被其他节点持有，无法重复启动"));
        }
        let lease = SessionLease {
            pool: state.pool.clone(),
            task_id: task_id.clone(),
            owner: owner.clone(),
            held: true,
        };

        // stop_stream 会 join 采集/编码线程，必须放到阻塞线程池，避免卡住 async worker。
        let engine = state.engine.clone();
        let tid = task_id.clone();
        let _ = tokio::task::spawn_blocking(move || engine.stop_stream(&tid)).await;
        // 停止旧 session 后槽位已释放，再为新 session 申请并发配额。
        let permit = state
            .engine
            .stream_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                ApiError::bad_request(format!(
                    "同时运行的视频流任务已达上限（{}），请先停止其他流任务",
                    state.cfg.max_stream_tasks
                ))
            })?;
        let (_, video_retention_hours) =
            fg_contracts::config::retention_from_config(&row.detection_config);

        let output_dir = state.cfg.video_storage_dir.join(&task_id);
        let has_segments = std::fs::read_dir(&output_dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .any(|e| e.file_name().to_string_lossy().ends_with(".ts"))
            })
            .unwrap_or(false);

        let now = now_beijing();
        let now_db = fmt_db(now);
        fg_store::repo::TaskRepository::from_database(state.pool.clone())
            .begin_stream_session(&task_id, &now_db, &now_db)
            .await?;

        let sources: Vec<String> = row.source_path.split(';').map(|s| s.to_string()).collect();
        let session_start_ms = naive_to_epoch_ms(now);
        // 续存时从历史最大 track_id 之后继续编号，避免新旧会话 ID 冲突。
        let max_track_id = fg_store::repo::TaskRepository::from_database(state.pool.clone())
            .max_track_id(&task_id)
            .await
            .unwrap_or(0);
        let track_start_id = (max_track_id.max(0) + 1).min(u32::MAX as i64) as u32;
        // 会话启动时把当前配置版本一起快照进去：热更 watcher 只在版本变化时重建。
        let config_version = fg_store::repo::TaskRepository::from_database(state.pool.clone())
            .config_version(&task_id)
            .await?;
        let run_plans = fg_app::plans::RunPlans::from_task(row, plans, config_version);
        let engine = state.engine.clone();
        let task_id_for_start = task_id.clone();

        let result = tokio::task::spawn_blocking(move || {
            fg_app::engine::stream::StreamSession::start(
                engine.clone(),
                task_id_for_start,
                sources,
                output_dir,
                has_segments,
                run_plans,
                session_start_ms,
                track_start_id,
                video_retention_hours,
                Some(permit),
            )
        })
        .await
        .map_err(|_| ApiError::internal("启动流任务失败"))?;

        match result {
            Ok(session) => {
                state
                    .engine
                    .streams
                    .lock()
                    .insert(task_id.clone(), session.clone());
                {
                    let pool = state.pool.clone();
                    let id = task_id.clone();
                    let timestamp = fmt_db(now_beijing());
                    state.engine.tokio.spawn(async move {
                        let _ = fg_store::repo::TaskRepository::from_database(pool)
                            .mark_stream_running(&id, &timestamp, &timestamp)
                            .await;
                    });
                }
                session.publish_status("running", "");
                state.engine.broadcast_status(&task_id, "running", "");
                state.engine.publish_run_meta(&task_id, &run_hash);
                // 会话已经进入 engine.streams，归属交给运行期，由 stop/delete
                // 或进程启动时的 reconcile 释放。
                lease.keep();
                Ok(Json(
                    json!({ "message": "Stream execution started", "position": 0 }),
                ))
            }
            Err(err) => {
                let message = format!("{err:#}");
                fg_store::repo::TaskRepository::from_database(state.pool.clone())
                    .mark_stream_exception(&task_id, &message, &fmt_db(now_beijing()))
                    .await?;
                state
                    .engine
                    .broadcast_status(&task_id, "exception", &message);
                Err(ApiError::internal(message))
            }
        }
    } else {
        fg_store::repo::TaskRepository::from_database(state.pool.clone())
            .queue_file_task(&task_id, &fmt_db(now_beijing()))
            .await?;
        let plans = fg_app::plans::build_plans(&state.pool, row, state.cfg.gpu_auto).await?;
        let run_hash = fg_contracts::runmeta::run_config_hash(
            &row.task_type,
            &row.input_types,
            &row.detection_config,
            &plans,
        );
        let engine = state.engine.clone();
        let id = task_id.clone();
        let user_id = row.user_id.clone();
        // 取消标志必须在 spawn 之前登记：排队期间用户就可能点停止。
        let cancel = state.engine.begin_file_task(&task_id);
        state.engine.tokio.spawn(async move {
            // 先排队取执行槽位：并发视频任务会各自拉起解码 + 编码 + 推理，
            // 无限并发等于把 CPU 打满，这里按 MAX_TOTAL_WORKERS 限流。
            let permit = engine.file_slots.clone().acquire_owned().await;
            if cancel.load(Ordering::Relaxed) {
                fg_app::engine::file_task::discard_result(&engine, &user_id, &id).await;
                engine.finish_file_task(&id);
                return;
            }
            let _ = fg_store::repo::TaskRepository::from_database(engine.pool.clone())
                .mark_file_running(&id, &fmt_db(now_beijing()))
                .await;
            engine.broadcast_status(&id, "running", "");
            engine.publish_run_meta(&id, &run_hash);
            if let Err(err) = fg_app::engine::file_task::run_file_task(
                engine.clone(),
                id.clone(),
                plans,
                cancel.clone(),
            )
            .await
            {
                // 停止导致的退出由 pause 负责回退，不能覆盖成 failed。
                if !cancel.load(Ordering::Relaxed) {
                    let message = format!("{err:#}");
                    let _ = fg_store::repo::TaskRepository::from_database(engine.pool.clone())
                        .mark_file_failed(&id, &message, &fmt_db(now_beijing()))
                        .await;
                    engine.broadcast_status(&id, "failed", &message);
                }
            }
            engine.finish_file_task(&id);
            drop(permit);
        });
        Ok(Json(
            json!({ "message": "Task queued for execution", "position": 0 }),
        ))
    }
}

/// 校验任务当前是否可执行；execute 与 worker 内部 API 共用同一套状态规则。
fn validate_executable(row: &TaskRow) -> ApiResult<()> {
    if row.status == "running" && row.task_type != "stream" {
        return Err(ApiError::bad_request("Task is already running"));
    }
    let allowed = ["pending", "failed", "exception", "running"];
    if !allowed.contains(&row.status.as_str()) {
        return Err(ApiError::bad_request(format!(
            "Cannot execute task in '{}' status",
            row.status
        )));
    }
    Ok(())
}

/// worker 内部 API 入口：按任务 id 执行（无属主校验，来源由分发签名保证）。
pub async fn execute_task(state: &AppState, task_id: &str) -> ApiResult<Json<Value>> {
    let row = fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .find(task_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Task not found"))?;
    validate_executable(&row)?;
    // worker 侧同样是启动关键区互斥；claim_session 还会挡住跨节点重复执行。
    let _claim =
        claim_execute(task_id).ok_or_else(|| ApiError::conflict("任务正在启动，请勿重复执行"))?;
    execute_local(state, &row).await
}

/// `POST /tasks/{id}/execute`。
///
/// `local` 模式与旧行为一致；`worker` 模式先按调度约束选 worker 并派发，只有
/// 显式允许回退（`FIREGUARD_DISPATCH_ALLOW_LOCAL_FALLBACK`）时才在本机执行。
pub async fn execute(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> ApiResult<Response> {
    let row = load_task(&state, &task_id, &user.id).await?;
    validate_executable(&row)?;

    // 关键区互斥：并发双击只会有一个请求真正启动/派发，另一个立即 409。
    let _claim =
        claim_execute(&task_id).ok_or_else(|| ApiError::conflict("任务正在启动，请勿重复执行"))?;

    let dispatch_cfg =
        dispatch::DispatchConfig::from_env().map_err(|err| ApiError::internal(err.to_string()))?;
    if dispatch_cfg.mode == dispatch::DispatchMode::Worker {
        let role = dispatch::DispatchRole::for_task_type(&row.task_type);
        match dispatch::select_worker(&state, &row).await {
            Ok(Some(target)) => {
                let started = Instant::now();
                let outcome = dispatch::dispatch_execute(&target.address, &task_id, role).await;
                let elapsed_ms = started.elapsed().as_millis();
                let ip = audit::client_ip(&headers);
                match outcome {
                    Ok(dispatch::DispatchOutcome::Accepted) => {
                        audit::record_actor(
                            &state,
                            &user.id,
                            &user.username,
                            "task.dispatch",
                            &format!("task:{task_id}"),
                            &format!(
                                "worker={} role={} result=accepted elapsed_ms={elapsed_ms}",
                                target.worker_id,
                                role.as_str()
                            ),
                            &ip,
                            "success",
                        )
                        .await;
                        return Ok((
                            StatusCode::ACCEPTED,
                            Json(json!({
                                "message": "Task dispatched to worker",
                                "worker_id": target.worker_id,
                                "position": 0,
                            })),
                        )
                            .into_response());
                    }
                    Ok(dispatch::DispatchOutcome::AlreadyHeld) => {
                        scheduler::release_assignment(&task_id);
                        audit::record_actor(
                            &state,
                            &user.id,
                            &user.username,
                            "task.dispatch",
                            &format!("task:{task_id}"),
                            &format!(
                                "worker={} role={} result=already_held elapsed_ms={elapsed_ms}",
                                target.worker_id,
                                role.as_str()
                            ),
                            &ip,
                            "failed",
                        )
                        .await;
                        return Err(ApiError::conflict("任务已被 worker 持有，无法重复启动"));
                    }
                    Err(err) => {
                        scheduler::release_assignment(&task_id);
                        audit::record_actor(
                            &state,
                            &user.id,
                            &user.username,
                            "task.dispatch",
                            &format!("task:{task_id}"),
                            &format!(
                                "worker={} role={} result=error error={err} elapsed_ms={elapsed_ms}",
                                target.worker_id,
                                role.as_str()
                            ),
                            &ip,
                            "failed",
                        )
                        .await;
                        if !dispatch_cfg.allow_local_fallback {
                            return Err(ApiError::new(
                                StatusCode::BAD_GATEWAY,
                                format!("任务分发失败：{err}"),
                            ));
                        }
                        tracing::warn!(
                            "[Dispatch] task={task_id} 派发到 {} 失败（{err}），回退本地执行",
                            target.worker_id
                        );
                    }
                }
            }
            Ok(None) => {
                if !dispatch_cfg.allow_local_fallback {
                    return Err(ApiError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "没有可用的 worker 承接任务",
                    ));
                }
                tracing::warn!("[Dispatch] task={task_id} 没有可用 worker，回退本地执行");
            }
            Err(err) => {
                if !dispatch_cfg.allow_local_fallback {
                    return Err(ApiError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!("worker 选择失败：{err}"),
                    ));
                }
                tracing::warn!("[Dispatch] task={task_id} 选择 worker 失败（{err}），回退本地执行");
            }
        }
    }

    Ok(execute_local(&state, &row).await?.into_response())
}

/// 停止本机任务的核心逻辑（不含鉴权与分发转发）。
///
/// - 流任务：回到 pending，保留 HLS 历史与检测记录，可重新执行（续存）。
/// - 文件任务：中途停止等同丢弃本次半成品（源文件保留），不存在暂停/继续。
pub async fn stop_local(state: &AppState, row: &TaskRow) -> ApiResult<Json<Value>> {
    let task_id = row.id.clone();
    let now = fmt_db(now_beijing());

    if row.task_type == "stream" {
        // stop_stream 会 join 采集/编码线程，放到阻塞线程池，避免卡住 async worker。
        let engine = state.engine.clone();
        let tid = task_id.clone();
        let _ = tokio::task::spawn_blocking(move || engine.stop_stream(&tid)).await;

        // 正常停止即冻结本次会话证据：分片全部落盘后再生成清单，避免读到半截文件。
        let evidence_dir = state.cfg.video_storage_dir.join(&task_id);
        if evidence_dir.is_dir() {
            match fg_app::engine::write_stream_evidence_manifest(
                &evidence_dir,
                &task_id,
                &row.session_id,
            ) {
                Ok(manifest) => tracing::info!(
                    "[Evidence] task={task_id} 证据清单已生成：{} 段，chain_root={}",
                    manifest.segments.len(),
                    manifest.chain_root
                ),
                Err(err) => tracing::warn!("[Evidence] task={task_id} 生成证据清单失败: {err:#}"),
            }
        }

        fg_store::repo::TaskRepository::from_database(state.pool.clone())
            .stop_stream(&task_id, &now)
            .await?;
        let _ = fg_store::repo::TaskRepository::from_database(state.pool.clone())
            .release_session(&task_id, &session_owner(state.cfg.profile.as_str()))
            .await;
        state.engine.broadcast_status(&task_id, "pending", "");
        return Ok(Json(json!({ "message": "Task stopped, history kept" })));
    }

    // 文件任务：取消 + 回退 + 删除本次运行产物；上传源保留以便再次执行。
    if !["queued", "initializing", "running"].contains(&row.status.as_str()) {
        return Err(ApiError::bad_request("Task is not running"));
    }
    let has_worker = state.engine.cancel_file_task(&task_id);
    if !has_worker {
        fg_app::engine::file_task::discard_result(&state.engine, &row.user_id, &task_id).await;
    }
    fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .stop_file_task(&task_id, &now)
        .await?;
    state.engine.broadcast_status(&task_id, "pending", "");
    Ok(Json(
        json!({ "message": "Task stopped, partial results removed" }),
    ))
}

/// worker 内部 API 入口：按任务 id 停止（无属主校验，来源由分发签名保证）。
pub async fn stop_task(state: &AppState, task_id: &str) -> ApiResult<Json<Value>> {
    let row = fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .find(task_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Task not found"))?;
    stop_local(state, &row).await
}

/// `POST /tasks/{id}/stop`。
///
/// worker 模式下若任务当前归属某个远端 worker，则转发 stop；找不到归属或转发失败
/// 时退回本地停止（控制面自身也可能运行过回退任务）。
pub async fn stop(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = load_task(&state, &task_id, &user.id).await?;

    let dispatch_cfg =
        dispatch::DispatchConfig::from_env().map_err(|err| ApiError::internal(err.to_string()))?;
    if dispatch_cfg.mode == dispatch::DispatchMode::Worker {
        if let Some((worker_id, address)) = scheduler::find_assignment(&task_id) {
            let started = Instant::now();
            match dispatch::dispatch_stop(&address, &task_id).await {
                Ok(outcome) => {
                    scheduler::release_assignment(&task_id);
                    let result = match outcome {
                        dispatch::DispatchOutcome::Accepted => "accepted",
                        dispatch::DispatchOutcome::AlreadyHeld => "already_stopped",
                    };
                    audit::record_actor(
                        &state,
                        &user.id,
                        &user.username,
                        "task.dispatch",
                        &format!("task:{task_id}"),
                        &format!(
                            "action=stop worker={worker_id} result={result} elapsed_ms={}",
                            started.elapsed().as_millis()
                        ),
                        &audit::client_ip(&headers),
                        "success",
                    )
                    .await;
                    return Ok(Json(json!({
                        "message": "Task stop dispatched to worker",
                        "worker_id": worker_id,
                    })));
                }
                Err(err) => {
                    scheduler::release_assignment(&task_id);
                    tracing::warn!(
                        "[Dispatch] task={task_id} 停止指令转发失败（{err}），回退本地停止"
                    );
                }
            }
        }
    }

    let result = stop_local(&state, &row).await?;
    scheduler::release_assignment(&task_id);
    Ok(result)
}

pub async fn snapshot(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = load_task(&state, &task_id, &user.id).await?;
    let (model_id, model_name) = primary_model(&state, &task_id).await;
    let tms = task_models_json(&state, &task_id).await;
    let task_json = task_to_json(&state, &row, &model_id, model_name, tms);

    let recent_detections = state.bus.recent(&format!("detections:{task_id}"));
    let last_status = state.bus.get_status(&format!("status:{task_id}"));

    let records = fg_store::repo::RecordRepository::from_database(state.pool.clone())
        .recent_records(&task_id, 50)
        .await
        .unwrap_or_default();
    let recent_records: Vec<Value> = records
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "class_name": r.class_name,
                "confidence": r.confidence,
                "box": serde_json::from_str::<Value>(&r.bbox).unwrap_or(json!([])),
                "detected_at": record_iso(r),
                "timestamp_ms": record_abs_ms(r),
                "media_pts_ms": r.media_pts_ms,
            })
        })
        .collect();

    let task_dir = state.cfg.video_storage_dir.join(&task_id);
    let raw_ts = count_files(&task_dir, "stream_rgb", ".ts");
    let annotated_ts = count_files(&task_dir, "stream_annotated", ".ts");
    let hls_ready = state.engine.is_streaming(&task_id) || raw_ts > 0 || annotated_ts > 0;
    // 默认只录标注流，历史判定以 annotated 为准（raw 仅作可选开关）。
    let m3u8_exists = task_dir.join("stream_annotated.m3u8").exists()
        || task_dir.join("stream_rgb.m3u8").exists();
    let has_history = (m3u8_exists && !state.engine.is_streaming(&task_id))
        || (row.has_history != 0 && row.status != "running");

    Ok(Json(json!({
        "task": task_json,
        "last_status": last_status,
        "recent_detections": if hls_ready { recent_detections } else { Vec::<Value>::new() },
        "recent_records": recent_records,
        "hls_ready": hls_ready,
        "has_history": has_history,
        "server_time": fg_domain::time::now_epoch_ms(),
        "ntp_offset_ms": 0.0,
        "ntp_avg_offset_ms": 0.0,
        "ntp_synced": false,
        "ntp_offset_stats": Value::Null,
    })))
}

fn count_files(dir: &FsPath, prefix: &str, suffix: &str) -> usize {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    name.starts_with(prefix) && name.ends_with(suffix)
                })
                .count()
        })
        .unwrap_or(0)
}
