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
//! - `WORKER_DRAIN_GRACE_MS`：排水宽限（默认 60000，`0` 关闭）；
//! - `SCHEDULER_FAILOVER_INTERVAL_SECS`：自动故障巡检间隔（默认 10，`0` 关闭）。
//!
//! ## 自动重派发（M3-04）
//! `build_router` 幂等启动一个巡检循环，周期调用 [`run_failover_cycle`]：
//! ① `scheduler.failover` 产出重分配决策；② 仅 `FIREGUARD_DISPATCH_MODE=worker`
//! 时把 `Reassigned` 决策投递到新 worker；③ 派发失败用 `scheduler.requeue` 放回
//! Pending，等下一轮重试。local 模式只做状态扫描，不发起网络请求。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::audit;
use crate::auth::AuthUser;
use crate::dispatch::{self, DispatchConfig, DispatchMode, DispatchOutcome, DispatchRole};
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

/// 查询 worker 的注册地址；重派发时据此拼目标 URL。
pub fn worker_address(worker_id: &WorkerId) -> Option<String> {
    global()
        .read()
        .workers()
        .into_iter()
        .find(|registration| &registration.worker_id == worker_id)
        .map(|registration| registration.address)
        .filter(|address| !address.trim().is_empty())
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

// ---------- 自动重派发（M3-04） ----------

/// 单次重派发的结果，直接回给手动触发接口并写审计。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RedispatchOutcome {
    pub task_id: String,
    /// 失败前的归属，从未分配过为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_worker: Option<String>,
    pub to_worker: String,
    pub role: String,
    /// `accepted` / `already_held` / `failed`。
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RedispatchOutcome {
    fn failed(&self) -> bool {
        self.result == "failed"
    }
}

/// 一轮巡检的完整结果：调度决策 + （worker 模式下的）重派发明细。
pub struct FailoverRun {
    pub decisions: Vec<FailoverDecision>,
    pub dispatches: Vec<RedispatchOutcome>,
}

/// 巡检与手动触发共用一把锁：避免周期循环和接口同时处理同一批决策。
fn cycle_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// 已派发到的最大决策序号；即使 `failover` 返回旧决策也不会重复派发。
static LAST_DISPATCH_SEQ: AtomicU64 = AtomicU64::new(0);

/// 重派发失败日志限频窗口（毫秒）。
const REDISPATCH_WARN_WINDOW_MS: i64 = 60_000;

/// 同一任务的重派发失败 warn 限频：窗口内只打一条。
fn warn_throttled(task_id: &str, detail: &str) {
    static WARN: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    let now = now_epoch_ms();
    let mut seen = WARN.get_or_init(Default::default).lock();
    if let Some(last) = seen.get(task_id) {
        if now.saturating_sub(*last) < REDISPATCH_WARN_WINDOW_MS {
            return;
        }
    }
    seen.insert(task_id.to_string(), now);
    // 顺带清理过期键，避免长期运行后 map 无界增长。
    seen.retain(|_, last| now.saturating_sub(*last) < REDISPATCH_WARN_WINDOW_MS);
    tracing::warn!("[Scheduler] task={task_id} 重派发失败（{detail}），已放回 pending");
}

/// 一轮故障巡检：先产出决策，再按分发模式决定是否真正重派发。
///
/// - local 模式：只扫描状态（标记失联/排水超期并重分配），不发起网络请求；
/// - worker 模式：对每条新的 `Reassigned` 决策调用 worker 的 execute，失败则 requeue。
pub async fn run_failover_cycle(state: &AppState, now: u64) -> FailoverRun {
    let _guard = cycle_lock().lock().await;
    let decisions = global().read().failover(now);
    let mut dispatches = Vec::new();
    if decisions.is_empty() {
        return FailoverRun {
            decisions,
            dispatches,
        };
    }

    let config = match DispatchConfig::from_env() {
        Ok(config) => config,
        Err(err) => {
            tracing::warn!("[Scheduler] 分发配置非法（{err}），本轮只做状态扫描");
            return FailoverRun {
                decisions,
                dispatches,
            };
        }
    };
    if config.mode != DispatchMode::Worker {
        return FailoverRun {
            decisions,
            dispatches,
        };
    }

    for decision in &decisions {
        let FailoverOutcome::Reassigned(assignment) = &decision.outcome else {
            continue;
        };
        // 去重：同一序号只派发一次（周期性巡检与手动触发共享游标）。
        if decision.seq <= LAST_DISPATCH_SEQ.load(Ordering::Relaxed) {
            continue;
        }
        let outcome = redispatch(state, &config, decision, assignment).await;
        LAST_DISPATCH_SEQ.store(
            LAST_DISPATCH_SEQ.load(Ordering::Relaxed).max(decision.seq),
            Ordering::Relaxed,
        );
        dispatches.push(outcome);
    }
    FailoverRun {
        decisions,
        dispatches,
    }
}

async fn redispatch(
    state: &AppState,
    config: &DispatchConfig,
    decision: &FailoverDecision,
    assignment: &Assignment,
) -> RedispatchOutcome {
    let role = DispatchRole::for_task_kind(decision.requirement.kind);
    let from_worker = decision
        .previous_worker
        .as_ref()
        .map(|worker| worker.as_str().to_string());
    let to_worker = assignment.worker_id.as_str().to_string();
    let resource = format!("task:{}", decision.task_id);

    let mut outcome = RedispatchOutcome {
        task_id: decision.task_id.clone(),
        from_worker: from_worker.clone(),
        to_worker: to_worker.clone(),
        role: role.as_str().to_string(),
        result: "failed".to_string(),
        error: None,
    };

    let Some(address) = worker_address(&assignment.worker_id) else {
        // 注册信息在决策与派发之间被替换：当作派发失败，等下一轮重新选择。
        let error = "worker 地址缺失".to_string();
        global().read().requeue(
            decision.requirement.clone(),
            decision.previous_worker.clone(),
        );
        outcome.error = Some(error.clone());
        audit_redispatch(state, &resource, &outcome, 0).await;
        warn_throttled(&decision.task_id, &error);
        return outcome;
    };

    let started = Instant::now();
    // 死节点可能留下 running / session_owner：文件任务会被状态校验拒绝，
    // 流任务会被会话租约拒绝。重派发前统一退回 pending 并清空归属。
    let repo = fg_store::repo::TaskRepository::from_database(state.pool.clone());
    match repo
        .reset_for_redispatch(&decision.task_id, fg_domain::time::now_epoch_ms())
        .await
    {
        Ok(true) => tracing::info!(
            "[Scheduler] task={} 已清理死节点运行态，准备重派发到 {}",
            decision.task_id,
            to_worker
        ),
        Ok(false) => {}
        Err(err) => {
            global().read().requeue(
                decision.requirement.clone(),
                decision.previous_worker.clone(),
            );
            let message = format!("重置任务状态失败: {err}");
            tracing::warn!("[Scheduler] task={} {message}", decision.task_id);
            outcome.error = Some(message);
            audit_redispatch(state, &resource, &outcome, 0).await;
            return outcome;
        }
    }
    let result = dispatch::dispatch_execute_with(config, &address, &decision.task_id, role).await;
    let elapsed_ms = started.elapsed().as_millis();
    match result {
        Ok(DispatchOutcome::Accepted) => outcome.result = "accepted".to_string(),
        Ok(DispatchOutcome::AlreadyHeld) => outcome.result = "already_held".to_string(),
        Err(err) => {
            global().read().requeue(
                decision.requirement.clone(),
                decision.previous_worker.clone(),
            );
            warn_throttled(&decision.task_id, &err.to_string());
            outcome.error = Some(err.to_string());
        }
    }

    audit_redispatch(state, &resource, &outcome, elapsed_ms).await;
    outcome
}

async fn audit_redispatch(
    state: &AppState,
    resource: &str,
    outcome: &RedispatchOutcome,
    elapsed_ms: u128,
) {
    let detail = format!(
        "from={} to={} role={} result={} elapsed_ms={elapsed_ms}",
        outcome.from_worker.as_deref().unwrap_or("-"),
        outcome.to_worker,
        outcome.role,
        outcome.result,
    );
    let result = if outcome.failed() {
        "failed"
    } else {
        "success"
    };
    audit::record_actor(
        state,
        "",
        "",
        "task.redispatch",
        resource,
        &detail,
        "system",
        result,
    )
    .await;
}

/// 由 `build_router` 调用：按 `SCHEDULER_FAILOVER_INTERVAL_SECS` 周期巡检，
/// 进程内只启动一次。`0` 表示关闭（不设置 `SPAWNED`，允许测试/运维后再开启）。
pub fn spawn_failover_loop(state: AppState) {
    let secs = env_parse("SCHEDULER_FAILOVER_INTERVAL_SECS", 10u64);
    if secs == 0 {
        tracing::info!("[Scheduler] SCHEDULER_FAILOVER_INTERVAL_SECS=0，自动故障巡检未启动");
        return;
    }
    static SPAWNED: OnceLock<()> = OnceLock::new();
    if SPAWNED.set(()).is_err() {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::warn!("[Scheduler] 当前没有 tokio 运行时，自动故障巡检未启动");
        return;
    };
    let interval = Duration::from_secs(secs);
    handle.spawn(async move {
        // 首跳延后一个间隔，避免启动瞬间就把“刚注册还没心跳”的 worker 判失联。
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        loop {
            ticker.tick().await;
            let run = run_failover_cycle(&state, now_ms()).await;
            if !run.decisions.is_empty() {
                tracing::debug!(
                    "[Scheduler] 巡检：decisions={} dispatched={}",
                    run.decisions.len(),
                    run.dispatches.len()
                );
            }
        }
    });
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

/// `POST /api/scheduler/failover`：手动触发一次故障巡检并执行重派发。
///
/// 与周期巡检共用 [`run_failover_cycle`]：worker 模式下会真正投递新决策，响应里的
/// `dispatches` 给出每个任务的目标 worker 与结果；local 模式只返回状态扫描结果。
pub async fn failover(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let run = run_failover_cycle(&state, now_ms()).await;
    let total = run.decisions.len();
    let reassigned = run
        .decisions
        .iter()
        .filter(|decision| matches!(decision.outcome, FailoverOutcome::Reassigned(_)))
        .count();
    let pending = total - reassigned;
    let dispatched = run.dispatches.len();
    let dispatch_failed = run.dispatches.iter().filter(|item| item.failed()).count();

    audit::record(
        &state,
        Some(&auth),
        "worker.failover",
        "scheduler",
        &format!(
            "total={total} reassigned={reassigned} pending={pending} dispatched={dispatched} dispatch_failed={dispatch_failed}"
        ),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    Ok(Json(json!({
        "decisions": run.decisions,
        "reassigned": reassigned,
        "pending": pending,
        "total": total,
        "dispatched": dispatched,
        "dispatch_failed": dispatch_failed,
        "dispatches": run.dispatches,
    })))
}
