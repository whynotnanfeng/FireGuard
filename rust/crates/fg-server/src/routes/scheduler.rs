//! 调度 API（M3-01..M3-05）：把进程内逻辑调度器暴露为 worker 注册/心跳/排水与
//! 分配查询接口。
//!
//! ## 定位
//! 真正的调度**决策**在 [`fg_app::scheduler::Scheduler`] 内完成（过滤 → 打分 → 选择）；
//! 本模块只做三件事：
//! 1. 维护一个进程级全局 [`Scheduler`]（[`OnceLock`] + [`RwLock`]），从环境读取
//!    [`SchedulerConfig`]；
//! 2. 把注册表与分配结果以 JSON 暴露给调度客户端/运维；
//! 3. 写审计（`worker.register` / `worker.drain` / `worker.failover`）。
//!
//! 本模块**不**改变现有本地执行路径：任务仍由本机 `fg_app::engine` 执行。调度客户端
//! （后续 wave）调用这些接口拿到 worker 列表后自行决定把任务投递到哪里；这里没有
//! `POST /scheduler/assign` 之类的“代办分配”端点，避免与任务执行链路耦合。
//!
//! ## 环境变量
//! - `MAX_TASKS_PER_TENANT`：每租户最大运行任务数，`0` 表示不限制（默认 0）；
//! - `WORKER_HEARTBEAT_TIMEOUT_MS`：心跳超时（默认 30000，`0` 关闭）；
//! - `WORKER_DRAIN_GRACE_MS`：排水宽限（默认 60000，`0` 关闭）。

use std::sync::OnceLock;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::audit;
use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::scheduler::{
    Assignment, FailoverDecision, FailoverOutcome, ScheduleError, Scheduler, SchedulerConfig,
    TaskRequirement, WorkerCapabilities, WorkerId, WorkerRegistration, WorkerState,
};
use fg_app::state::AppState;
use fg_domain::time::now_epoch_ms;

/// 调度器配置只解析一次；环境变量在进程生命周期内视为只读。
static CONFIG: OnceLock<SchedulerConfig> = OnceLock::new();
/// 进程级调度器注册表。`Scheduler` 内部已是 `RwLock<Inner>`，这里的 `RwLock`
/// 只是把“全局单例的初始化”与“并发只读访问”表达清楚。
static SCHEDULER: OnceLock<RwLock<Scheduler>> = OnceLock::new();

fn env_parse<T>(key: &str, default: T) -> T
where
    T: std::str::FromStr,
{
    std::env::var(key)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn config() -> SchedulerConfig {
    let defaults = SchedulerConfig::default();
    *CONFIG.get_or_init(|| SchedulerConfig {
        max_tasks_per_tenant: env_parse("MAX_TASKS_PER_TENANT", defaults.max_tasks_per_tenant),
        heartbeat_timeout_ms: env_parse(
            "WORKER_HEARTBEAT_TIMEOUT_MS",
            defaults.heartbeat_timeout_ms,
        ),
        drain_grace_ms: env_parse("WORKER_DRAIN_GRACE_MS", defaults.drain_grace_ms),
    })
}

fn global() -> &'static RwLock<Scheduler> {
    SCHEDULER.get_or_init(|| RwLock::new(Scheduler::new(config())))
}

fn now_ms() -> u64 {
    now_epoch_ms().max(0) as u64
}

/// 供任务分发器选择 worker：按需求分配，成功时一并返回注册地址。
///
/// `Ok(None)` 表示当前没有满足约束的空闲 worker（调用方决定回退或 503）；
/// 配额超限等仍以 [`ScheduleError`] 返回，由调用方映射为明确的 409。
pub fn dispatch_target(
    requirement: &TaskRequirement,
    now_ms: u64,
) -> Result<Option<(Assignment, String)>, ScheduleError> {
    let scheduler = global().read();
    let assignment = match scheduler.assign(requirement, now_ms) {
        Ok(assignment) => assignment,
        Err(ScheduleError::NoCapacity) => return Ok(None),
        Err(err) => return Err(err),
    };
    let address = scheduler
        .workers()
        .into_iter()
        .find(|registration| registration.worker_id == assignment.worker_id)
        .map(|registration| registration.address)
        .filter(|address| !address.trim().is_empty());
    match address {
        Some(address) => Ok(Some((assignment, address))),
        // 注册表里存在分配却找不到地址说明注册信息被并发替换，视为暂无容量。
        None => Ok(None),
    }
}

/// 任务结束/派发失败时释放调度归属，保持槽位与配额统计准确。
pub fn release_assignment(task_id: &str) {
    let _ = global().read().release(task_id);
}

/// 查询任务当前的远端归属（worker_id + 地址），供 stop 转发使用。
pub fn find_assignment(task_id: &str) -> Option<(String, String)> {
    let scheduler = global().read();
    let assignment = scheduler
        .assignments()
        .into_iter()
        .find(|assignment| assignment.task_id == task_id)?;
    let address = scheduler
        .workers()
        .into_iter()
        .find(|registration| registration.worker_id == assignment.worker_id)
        .map(|registration| registration.address)?;
    Some((assignment.worker_id.as_str().to_string(), address))
}

/// 在线判定：未被判失联，且心跳仍在超时窗口内（`0` 表示不检测超时）。
fn is_online(registration: &WorkerRegistration, now: u64, cfg: &SchedulerConfig) -> bool {
    registration.state != WorkerState::Unhealthy
        && (cfg.heartbeat_timeout_ms == 0
            || now.saturating_sub(registration.last_heartbeat_ms) <= cfg.heartbeat_timeout_ms)
}

fn worker_to_json(registration: &WorkerRegistration, now: u64, cfg: &SchedulerConfig) -> Value {
    json!({
        "worker_id": registration.worker_id.as_str(),
        "address": registration.address,
        "state": registration.state,
        "online": is_online(registration, now, cfg),
        "last_heartbeat_ms": registration.last_heartbeat_ms,
        "heartbeat_age_ms": now.saturating_sub(registration.last_heartbeat_ms),
        "capabilities": registration.capabilities,
    })
}

/// 调度错误 → API 错误：未知 worker 404，配额/容量冲突 409。
fn map_schedule_error(err: ScheduleError) -> ApiError {
    match err {
        ScheduleError::WorkerNotFound(worker_id) => {
            ApiError::not_found(format!("worker {worker_id} 未注册"))
        }
        ScheduleError::QuotaExceeded { tenant, limit } => {
            ApiError::conflict(format!("租户 {tenant} 超过配额上限 {limit}"))
        }
        ScheduleError::NoCapacity => ApiError::conflict("没有满足约束的空闲 worker"),
    }
}

/// 注册请求体。语义等价于 `WorkerRegistration`，但 `state`/心跳时间可省略：
/// 注册即视为此刻上线，服务端以当前时钟填充 `last_heartbeat_ms`。
#[derive(Debug, Deserialize)]
pub struct RegisterWorkerRequest {
    pub worker_id: String,
    pub address: String,
    #[serde(default)]
    pub capabilities: WorkerCapabilities,
    #[serde(default)]
    pub state: Option<WorkerState>,
}

/// `POST /api/workers`：注册或更新 worker（同 id 重复注册视为节点重启）。
pub async fn register(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Json(req): Json<RegisterWorkerRequest>,
) -> ApiResult<Json<Value>> {
    let worker_id = req.worker_id.trim();
    if worker_id.is_empty() {
        return Err(ApiError::bad_request("worker_id 不能为空"));
    }
    if req.address.trim().is_empty() {
        return Err(ApiError::bad_request("address 不能为空"));
    }
    let now = now_ms();
    let registration = WorkerRegistration {
        worker_id: WorkerId::new(worker_id),
        address: req.address,
        capabilities: req.capabilities,
        state: req.state.unwrap_or(WorkerState::Ready),
        last_heartbeat_ms: now,
    };
    global().read().register(registration.clone());

    audit::record(
        &state,
        Some(&auth),
        "worker.register",
        &format!("worker:{worker_id}"),
        &format!(
            "address={} state={:?}",
            registration.address, registration.state
        ),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    Ok(Json(worker_to_json(&registration, now, &config())))
}

/// `POST /api/workers/{id}/heartbeat`：刷新最近心跳；未知 worker 返回 404。
pub async fn heartbeat(
    _state: State<AppState>,
    _auth: AuthUser,
    Path(worker_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let worker_id = WorkerId::new(worker_id);
    let now = now_ms();
    global()
        .read()
        .heartbeat(&worker_id, now)
        .map_err(map_schedule_error)?;
    Ok(Json(json!({
        "ok": true,
        "worker_id": worker_id.as_str(),
        "last_heartbeat_ms": now,
    })))
}

/// `GET /api/workers`：worker 列表（含在线/状态/最近心跳）。
pub async fn list(_state: State<AppState>, _auth: AuthUser) -> ApiResult<Json<Value>> {
    let now = now_ms();
    let cfg = config();
    let workers = global().read().workers();
    let items: Vec<Value> = workers
        .iter()
        .map(|registration| worker_to_json(registration, now, &cfg))
        .collect();
    Ok(Json(json!({
        "workers": items,
        "total": items.len(),
    })))
}

/// 排水请求体；`force=true` 走带宽限的强制排水（超期由 failover 迁移），
/// 缺省为自然排水（只停止接新任务，已有任务跑完为止）。
#[derive(Debug, Default, Deserialize)]
pub struct DrainRequest {
    #[serde(default)]
    pub force: Option<bool>,
}

/// `POST /api/workers/{id}/drain`：置为 `Draining`；未知 worker 返回 404。
pub async fn drain(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(worker_id): Path<String>,
    body: Option<Json<DrainRequest>>,
) -> ApiResult<Json<Value>> {
    let force = body
        .and_then(|Json(request)| request.force)
        .unwrap_or(false);
    let worker_id = WorkerId::new(worker_id);
    let now = now_ms();
    {
        let scheduler = global().read();
        let result = if force {
            scheduler.drain(&worker_id, now)
        } else {
            scheduler.mark_draining(&worker_id)
        };
        result.map_err(map_schedule_error)?;
    }

    audit::record(
        &state,
        Some(&auth),
        "worker.drain",
        &format!("worker:{worker_id}"),
        &format!("force={force}"),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    Ok(Json(json!({
        "ok": true,
        "worker_id": worker_id.as_str(),
        "state": WorkerState::Draining,
        "force": force,
    })))
}

/// `GET /api/scheduler/assignments`：当前运行中的分配（按 task_id 升序）。
pub async fn assignments(_state: State<AppState>, _auth: AuthUser) -> ApiResult<Json<Value>> {
    let list = global().read().assignments();
    Ok(Json(json!({
        "assignments": list,
        "total": list.len(),
    })))
}

/// `GET /api/scheduler/pending`：等待容量的任务需求（按 task_id 升序）。
pub async fn pending(_state: State<AppState>, _auth: AuthUser) -> ApiResult<Json<Value>> {
    let list = global().read().pending_tasks();
    Ok(Json(json!({
        "pending": list,
        "total": list.len(),
    })))
}

/// `POST /api/scheduler/failover`：手动触发一次故障巡检并返回决策。
pub async fn failover(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let now = now_ms();
    let decisions: Vec<FailoverDecision> = global().read().failover(now);
    let reassigned = decisions
        .iter()
        .filter(|decision| matches!(decision.outcome, FailoverOutcome::Reassigned(_)))
        .count();
    let pending = decisions.len() - reassigned;

    audit::record(
        &state,
        Some(&auth),
        "worker.failover",
        "scheduler",
        &format!(
            "total={} reassigned={} pending={}",
            decisions.len(),
            reassigned,
            pending
        ),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    Ok(Json(json!({
        "decisions": decisions,
        "reassigned": reassigned,
        "pending": pending,
        "total": decisions.len(),
    })))
}
