//! 逻辑调度器（M3）：worker 能力注册、任务分配、模型亲和、故障重调度与配额。
//!
//! ## 定位
//! 这是**纯逻辑调度器**：只在内存里维护 worker 注册表与任务归属，不发起网络请求、
//! 不启动推理，也不假设远端真的执行了任务。真实分发（把任务下发给
//! `fg-platformd` / worker、回收心跳与结果）属于 M3 之后的调度客户端；本模块只负责
//! “决策”，因此可以用模拟 worker 做缩比验证，而不必伪造远程执行。
//!
//! ## 与 K8s / MPS 的关系
//! - 结构对齐 K8s 调度器：**过滤**（feasible）→ **打分**（score）→ **选择**。选择是
//!   确定性排序（分数降序、worker_id 升序），同样的输入永远得到同样的决策，便于复现
//!   与单测。区别是本模块不实现 Pod 生命周期、亲和/反亲和 DSL、污点与驱逐，只覆盖
//!   与推理强相关的约束：GPU/EP、显存、已加载模型、同类任务槽位。
//! - MPS/MIG：算力与显存共享由运行时（M4-02）负责。这里只按 `vram_mb` 记账，不做
//!   MPS 进程组或 MIG 实例切分；`gpu_model` 目前只是注册信息与标签来源，不参与
//!   “整卡独占”判断（见未实现项）。
//!
//! ## 打分公式
//! ```text
//! score = 50 × 命中已加载模型数            // 模型亲和：同模型任务聚到同卡
//!       + 10 × 本次分配后剩余同类槽位      // bin-packing：剩余越多越高（warm 程度低优先）
//!       + min(100, 剩余显存 MiB / 256)     // 显存余量
//!       + 20 × 命中偏好标签数              // 标签匹配
//! ```
//!
//! ## 语义摘要
//! - **分配**：过滤 `Unhealthy` / `Draining` / 心跳超时 / EP、显存、槽位不足的 worker，
//!   再按上式打分。
//! - **故障重调度**（[`Scheduler::failover`]）：心跳超过 `heartbeat_timeout_ms` 的
//!   worker 置 `Unhealthy`，其任务按优先级从高到低重新分配；没有容量进入 Pending，
//!   下一次 `failover` 会继续重试（新 worker 上线后自动恢复）。
//! - **重派发去重**：每条决策带单调递增 `seq`；调用方用 [`Scheduler::reassignments_since`]
//!   只取游标之后新产生的重分配，避免同一决策被派发两次。派发失败用
//!   [`Scheduler::requeue`] 把任务放回 Pending，下一轮巡检自动重试。
//! - **优雅排水**：`drain` 置 `Draining` 后不再接新任务；已有任务等 `release` 自然
//!   结束，超过 `drain_grace_ms` 仍未结束时由 `failover` 强制 `Unhealthy` 并迁移。
//! - **配额**：按 `tenant` 统计**正在运行**的任务数（Pending 不计），
//!   `max_tasks_per_tenant = 0` 表示不限制。
//!
//! ## 未实现项（后续 wave 补齐）
//! - 真实任务分发与心跳采集（调度客户端 / worker 侧 agent）；
//! - 抢占（高优先级任务驱逐低优先级任务）——需要单独的开关与审计，当前不做；
//! - GPU 型号感知的 MIG 实例、MPS 进程组与显存超售策略（M4-02）。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

// ---------- 基础类型 ----------

/// worker 标识。用 newtype 而非裸 `String`，避免与 task_id、tenant 混用。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkerId(String);

impl WorkerId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for WorkerId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for WorkerId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// worker 生命周期状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    /// 正常接活。
    #[default]
    Ready,
    /// 排水：不再接新任务，已有任务跑完为止（受 `drain_grace_ms` 约束）。
    Draining,
    /// 心跳超时 / 排水超期：视为失联，任务会被重调度。
    Unhealthy,
}

/// worker 上报的能力画像。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerCapabilities {
    /// GPU 型号（如 `NVIDIA GeForce RTX 4090`）；CPU-only worker 为 `None`。
    pub gpu_model: Option<String>,
    /// 可用显存（MiB）。
    pub vram_mb: u64,
    /// ONNX Runtime 可用的 execution provider 名称。
    pub execution_providers: Vec<String>,
    /// 已加载（热）模型 id；用于模型亲和打分。
    pub loaded_models: Vec<String>,
    /// 可同时运行的视频流任务数。
    pub max_stream_tasks: usize,
    /// 可同时运行的文件任务数。
    pub max_file_tasks: usize,
    /// 自由标签，供点位/机房/租户等偏好匹配。
    pub labels: BTreeMap<String, String>,
}

impl WorkerCapabilities {
    /// 是否具备 GPU 执行能力。
    ///
    /// 只按 EP 名称识别，不依据 `vram_mb`：显存是资源量，EP 才代表能不能在 GPU 上跑。
    pub fn has_gpu_provider(&self) -> bool {
        self.execution_providers
            .iter()
            .any(|provider| is_gpu_provider(provider))
    }
}

/// worker 注册信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRegistration {
    pub worker_id: WorkerId,
    /// 调度客户端后续分发任务时使用的地址（本模块不连接）。
    pub address: String,
    pub capabilities: WorkerCapabilities,
    pub state: WorkerState,
    /// 最近一次心跳的注入时钟（毫秒）。
    pub last_heartbeat_ms: u64,
}

/// 任务类型：决定占用哪一类槽位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Stream,
    File,
}

/// 调度所需的单任务约束。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRequirement {
    pub task_id: String,
    pub kind: TaskKind,
    /// 任务用到的模型 id 列表；与 worker `loaded_models` 求交得到亲和分。
    pub models: Vec<String>,
    /// 是否必须落到有 GPU EP 的 worker。
    pub gpu_required: bool,
    /// 单个任务需要的显存（MiB）。
    pub vram_need_mb: u64,
    /// 数值越大越优先（用于故障重调度顺序）。
    pub priority: u8,
    /// 组织/点位归属，用于配额统计。
    pub tenant: String,
    /// 偏好标签：命中 worker 标签是加分项，不是硬过滤。
    #[serde(default)]
    pub preferred_labels: BTreeMap<String, String>,
}

/// 一次分配决策。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    pub task_id: String,
    pub worker_id: WorkerId,
    /// 打分结果，便于排查“为什么选了这台”。
    pub score: i64,
    /// 打分明细（亲和/槽位/显存/标签），只用于人读与日志。
    pub reason: String,
    /// 触发这次分配的完整约束；重派发时直接复用，无需回查任务表。
    pub requirement: TaskRequirement,
}

/// 调度器配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerConfig {
    /// 每 tenant 最大运行任务数；`0` 表示不限制。
    pub max_tasks_per_tenant: usize,
    /// 心跳超时（毫秒）；`0` 表示关闭超时检测。
    pub heartbeat_timeout_ms: u64,
    /// 排水宽限（毫秒）；`0` 表示不强制超期。
    pub drain_grace_ms: u64,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        // 便携版单机没有多租户，默认不限制配额；中心版按组织配置。
        Self {
            max_tasks_per_tenant: 0,
            heartbeat_timeout_ms: 30_000,
            drain_grace_ms: 60_000,
        }
    }
}

/// 分配失败原因。接口层需区分“配额超限（429/409）”与“暂无容量（503/排队）”。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleError {
    WorkerNotFound(WorkerId),
    QuotaExceeded { tenant: String, limit: usize },
    NoCapacity,
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WorkerNotFound(worker_id) => write!(f, "worker {worker_id} 未注册"),
            Self::QuotaExceeded { tenant, limit } => {
                write!(f, "租户 {tenant} 超过配额上限 {limit}")
            }
            Self::NoCapacity => write!(f, "没有满足约束的空闲 worker"),
        }
    }
}

impl std::error::Error for ScheduleError {}

/// 故障重调度的单任务结论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverDecision {
    /// 单调递增序号；调用方以它为游标做去重（见 [`Scheduler::reassignments_since`]）。
    pub seq: u64,
    pub task_id: String,
    /// 该任务的完整约束，重派发时用于决定角色与目标，不必回查任务表。
    pub requirement: TaskRequirement,
    /// 失败前的归属；从未分配过（本来就在 Pending）为 `None`。
    pub previous_worker: Option<WorkerId>,
    pub outcome: FailoverOutcome,
}

/// 故障重调度的结果分支。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverOutcome {
    /// 已重新分配。
    Reassigned(Assignment),
    /// 暂无容量，留在 Pending，等待下一次 `failover` 重试。
    Pending { reason: String },
}

// ---------- 内部状态 ----------

/// 单个 worker 的已用资源。
#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    stream: usize,
    file: usize,
    vram_mb: u64,
}

struct WorkerEntry {
    registration: WorkerRegistration,
    /// `drain` 的起始时钟；`None` 表示没有强制截止（`mark_draining`）。
    draining_since_ms: Option<u64>,
}

struct TaskSlot {
    assignment: Assignment,
    requirement: TaskRequirement,
}

struct PendingTask {
    requirement: TaskRequirement,
    previous_worker: Option<WorkerId>,
}

/// 一次重调度中待处理的“失联任务”。
struct DisplacedTask {
    requirement: TaskRequirement,
    previous_worker: Option<WorkerId>,
}

#[derive(Default)]
struct Inner {
    workers: BTreeMap<WorkerId, WorkerEntry>,
    tasks: BTreeMap<String, TaskSlot>,
    pending: BTreeMap<String, PendingTask>,
    /// 决策序号，从 1 开始单调递增。
    next_seq: u64,
    /// 最近的重分配决策（环形保留），供 `reassignments_since` 去重查询。
    reassignments: VecDeque<FailoverDecision>,
}

// ---------- 打分常量 ----------

/// 每个命中“已加载模型”的加分：同模型聚卡（M3-03）。
const MODEL_AFFINITY_BONUS: i64 = 50;
/// 每个命中偏好标签的加分。
const LABEL_MATCH_BONUS: i64 = 20;
/// 每多一个剩余同类槽位的加分（bin-packing，剩余越多越优先）。
const SLOT_HEADROOM_WEIGHT: i64 = 10;
/// 显存余量换算步长：每 256 MiB 记 1 分。
const VRAM_HEADROOM_STEP_MB: u64 = 256;
/// 显存分上限，避免大显存 worker 靠显存一项压过亲和。
const VRAM_HEADROOM_CAP: i64 = 100;
/// 重分配决策历史保留条数；超出后丢弃最旧的，避免长期运行无限增长。
const REASSIGNMENT_HISTORY_CAP: usize = 4_096;

// ---------- 调度器 ----------

/// 逻辑调度器：内部 `RwLock` 保护注册表与任务归属，可跨线程共享。
pub struct Scheduler {
    config: SchedulerConfig,
    inner: RwLock<Inner>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new(SchedulerConfig::default())
    }
}

impl Scheduler {
    pub fn new(config: SchedulerConfig) -> Self {
        Self {
            config,
            inner: RwLock::new(Inner::default()),
        }
    }

    /// 注册或更新 worker。
    ///
    /// 同 id 重复注册会整体替换注册信息并清除排水计时（视为重启过的同一节点）；
    /// 已有任务归属保持不变，若新状态非 `Ready` 会在下次 `failover` 中被迁移。
    pub fn register(&self, registration: WorkerRegistration) {
        let mut inner = self.inner.write();
        inner.workers.insert(
            registration.worker_id.clone(),
            WorkerEntry {
                registration,
                draining_since_ms: None,
            },
        );
    }

    /// 注销 worker：其正在运行的任务转入 Pending，等 `failover` 重新分配。
    pub fn unregister(&self, worker_id: &WorkerId) -> Option<WorkerRegistration> {
        let mut inner = self.inner.write();
        let entry = inner.workers.remove(worker_id)?;
        for task in inner.detach_tasks_of(std::slice::from_ref(worker_id)) {
            inner.park(task);
        }
        Some(entry.registration)
    }

    /// 心跳上报。已判定 `Unhealthy` 的 worker 收到心跳后恢复 `Ready`；
    /// `Draining` 是运维意图，不会被心跳覆盖。
    pub fn heartbeat(&self, worker_id: &WorkerId, now_ms: u64) -> Result<(), ScheduleError> {
        let mut inner = self.inner.write();
        let entry = inner
            .workers
            .get_mut(worker_id)
            .ok_or_else(|| ScheduleError::WorkerNotFound(worker_id.clone()))?;
        entry.registration.last_heartbeat_ms = now_ms;
        if entry.registration.state == WorkerState::Unhealthy {
            entry.registration.state = WorkerState::Ready;
            entry.draining_since_ms = None;
        }
        Ok(())
    }

    /// 开始排水但不设强制截止时间：不接新任务，已有任务自然跑完。
    pub fn mark_draining(&self, worker_id: &WorkerId) -> Result<(), ScheduleError> {
        let mut inner = self.inner.write();
        let entry = inner
            .workers
            .get_mut(worker_id)
            .ok_or_else(|| ScheduleError::WorkerNotFound(worker_id.clone()))?;
        entry.registration.state = WorkerState::Draining;
        entry.draining_since_ms = None;
        Ok(())
    }

    /// 带宽限期的优雅排水：超过 `drain_grace_ms` 后由 `failover` 强制 `Unhealthy`。
    pub fn drain(&self, worker_id: &WorkerId, now_ms: u64) -> Result<(), ScheduleError> {
        let mut inner = self.inner.write();
        let entry = inner
            .workers
            .get_mut(worker_id)
            .ok_or_else(|| ScheduleError::WorkerNotFound(worker_id.clone()))?;
        entry.registration.state = WorkerState::Draining;
        entry.draining_since_ms = Some(now_ms);
        Ok(())
    }

    /// 全部 worker 的注册信息（按 worker_id 升序）。
    pub fn workers(&self) -> Vec<WorkerRegistration> {
        self.inner
            .read()
            .workers
            .values()
            .map(|entry| entry.registration.clone())
            .collect()
    }

    /// 为任务选择 worker。
    ///
    /// 同一任务重复调用视为“迁移”：先摘下旧归属再评估，失败则还原旧归属。
    pub fn assign(
        &self,
        requirement: &TaskRequirement,
        now_ms: u64,
    ) -> Result<Assignment, ScheduleError> {
        let mut inner = self.inner.write();
        let previous = inner.tasks.remove(&requirement.task_id);
        let result = inner.place(&self.config, requirement, now_ms);
        match &result {
            // 分配成功：同一任务若还挂在 Pending，一并摘掉。
            Ok(_) => {
                inner.pending.remove(&requirement.task_id);
            }
            // 失败时还原旧归属；原本就在 Pending 的任务继续留在队列里。
            Err(_) => {
                if let Some(slot) = previous {
                    inner.tasks.insert(requirement.task_id.clone(), slot);
                }
            }
        }
        result
    }

    /// 任务结束（完成 / 停止 / 删除）：释放其占用。Pending 任务直接丢弃。
    pub fn release(&self, task_id: &str) -> Option<Assignment> {
        let mut inner = self.inner.write();
        let assignment = inner.tasks.remove(task_id).map(|slot| slot.assignment);
        if assignment.is_none() {
            inner.pending.remove(task_id);
        }
        assignment
    }

    /// 当前运行中的分配（按 task_id 升序）。
    pub fn assignments(&self) -> Vec<Assignment> {
        self.inner
            .read()
            .tasks
            .values()
            .map(|slot| slot.assignment.clone())
            .collect()
    }

    /// 当前排队等待容量（Pending）的任务。
    pub fn pending_tasks(&self) -> Vec<TaskRequirement> {
        self.inner
            .read()
            .pending
            .values()
            .map(|task| task.requirement.clone())
            .collect()
    }

    /// 任务当前的调度需求：运行中取运行表，排队中取 Pending，未登记为 `None`。
    pub fn requirement_for(&self, task_id: &str) -> Option<TaskRequirement> {
        let inner = self.inner.read();
        if let Some(slot) = inner.tasks.get(task_id) {
            return Some(slot.requirement.clone());
        }
        inner
            .pending
            .get(task_id)
            .map(|task| task.requirement.clone())
    }

    /// 派发失败回退：摘下运行归属并放回 Pending，等下一轮 `failover` 重新分配。
    ///
    /// 只改调度侧状态，不改数据库任务状态；调用方负责把失败原因写审计。
    pub fn requeue(&self, requirement: TaskRequirement, previous_worker: Option<WorkerId>) {
        let mut inner = self.inner.write();
        inner.tasks.remove(&requirement.task_id);
        inner.pending.insert(
            requirement.task_id.clone(),
            PendingTask {
                requirement,
                previous_worker,
            },
        );
    }

    /// 最近一次决策序号；调用方以此为初始去重游标。
    pub fn decision_seq(&self) -> u64 {
        self.inner.read().next_seq
    }

    /// 返回序号大于 `after_seq` 的“已重新分配”决策（不含 Pending 重试）。
    ///
    /// 调用方保存上次处理到的最大 `seq`，只派发本方法返回的新集合，即可保证
    /// 同一决策不会被重复派发。
    pub fn reassignments_since(&self, after_seq: u64) -> Vec<FailoverDecision> {
        self.inner
            .read()
            .reassignments
            .iter()
            .filter(|decision| decision.seq > after_seq)
            .cloned()
            .collect()
    }

    /// 故障巡检：标记失联 / 排水超期的 worker，并重调度它们的任务。
    ///
    /// 返回本次处理过的每个任务的结论（含仍在 Pending 的重试结果），按优先级从高到低
    /// 处理，保证高优先级任务先拿到有限容量。
    pub fn failover(&self, now_ms: u64) -> Vec<FailoverDecision> {
        let mut inner = self.inner.write();

        for entry in inner.workers.values_mut() {
            if entry.registration.state == WorkerState::Unhealthy {
                continue;
            }
            let stale = self.config.heartbeat_timeout_ms > 0
                && now_ms.saturating_sub(entry.registration.last_heartbeat_ms)
                    > self.config.heartbeat_timeout_ms;
            let drain_expired = entry.registration.state == WorkerState::Draining
                && entry.draining_since_ms.is_some_and(|since| {
                    self.config.drain_grace_ms > 0
                        && now_ms.saturating_sub(since) >= self.config.drain_grace_ms
                });
            if stale || drain_expired {
                entry.registration.state = WorkerState::Unhealthy;
            }
        }

        let dead: Vec<WorkerId> = inner
            .workers
            .iter()
            .filter(|(_, entry)| entry.registration.state == WorkerState::Unhealthy)
            .map(|(id, _)| id.clone())
            .collect();

        let mut displaced = inner.detach_tasks_of(&dead);
        displaced.extend(inner.take_pending());
        displaced.sort_by(|a, b| {
            b.requirement
                .priority
                .cmp(&a.requirement.priority)
                .then_with(|| a.requirement.task_id.cmp(&b.requirement.task_id))
        });

        let mut decisions = Vec::with_capacity(displaced.len());
        for task in displaced {
            let task_id = task.requirement.task_id.clone();
            let requirement = task.requirement.clone();
            let previous_worker = task.previous_worker.clone();
            let seq = inner.bump_seq();
            match inner.place(&self.config, &task.requirement, now_ms) {
                Ok(assignment) => {
                    let decision = FailoverDecision {
                        seq,
                        task_id,
                        requirement,
                        previous_worker,
                        outcome: FailoverOutcome::Reassigned(assignment),
                    };
                    inner.record_reassignment(decision.clone());
                    decisions.push(decision);
                }
                Err(err) => {
                    inner.park(task);
                    decisions.push(FailoverDecision {
                        seq,
                        task_id,
                        requirement,
                        previous_worker,
                        outcome: FailoverOutcome::Pending {
                            reason: err.to_string(),
                        },
                    });
                }
            }
        }
        decisions
    }
}

impl Inner {
    /// 评估并落定一次分配；`Ok` 前不修改任务表（由调用方决定是否还原旧归属）。
    fn place(
        &mut self,
        config: &SchedulerConfig,
        requirement: &TaskRequirement,
        now_ms: u64,
    ) -> Result<Assignment, ScheduleError> {
        let running_for_tenant = self
            .tasks
            .values()
            .filter(|slot| slot.requirement.tenant == requirement.tenant)
            .count();
        if config.max_tasks_per_tenant > 0 && running_for_tenant >= config.max_tasks_per_tenant {
            return Err(ScheduleError::QuotaExceeded {
                tenant: requirement.tenant.clone(),
                limit: config.max_tasks_per_tenant,
            });
        }

        let usage = self.usage_by_worker();
        let mut best: Option<(i64, WorkerId, String)> = None;
        for (worker_id, entry) in &self.workers {
            let worker_usage = usage.get(worker_id).copied().unwrap_or_default();
            if !is_eligible(entry, &worker_usage, requirement, config, now_ms) {
                continue;
            }
            let (score, reason) = score_worker(entry, requirement, &worker_usage);
            // 确定性排序：分数降序，同分取 worker_id 升序。
            let better = match &best {
                None => true,
                Some((best_score, best_id, _)) => {
                    score > *best_score || (score == *best_score && worker_id < best_id)
                }
            };
            if better {
                best = Some((score, worker_id.clone(), reason));
            }
        }

        let Some((score, worker_id, reason)) = best else {
            return Err(ScheduleError::NoCapacity);
        };
        let assignment = Assignment {
            task_id: requirement.task_id.clone(),
            worker_id,
            score,
            reason,
            requirement: requirement.clone(),
        };
        self.tasks.insert(
            requirement.task_id.clone(),
            TaskSlot {
                assignment: assignment.clone(),
                requirement: requirement.clone(),
            },
        );
        Ok(assignment)
    }

    fn usage_by_worker(&self) -> BTreeMap<WorkerId, Usage> {
        let mut usage: BTreeMap<WorkerId, Usage> = BTreeMap::new();
        for slot in self.tasks.values() {
            let entry = usage.entry(slot.assignment.worker_id.clone()).or_default();
            match slot.requirement.kind {
                TaskKind::Stream => entry.stream += 1,
                TaskKind::File => entry.file += 1,
            }
            entry.vram_mb += slot.requirement.vram_need_mb;
        }
        usage
    }

    /// 把这些 worker 上的任务从运行表摘下（不落 Pending，由调用方决定去向）。
    fn detach_tasks_of(&mut self, workers: &[WorkerId]) -> Vec<DisplacedTask> {
        let ids: Vec<String> = self
            .tasks
            .iter()
            .filter(|(_, slot)| workers.contains(&slot.assignment.worker_id))
            .map(|(task_id, _)| task_id.clone())
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for task_id in ids {
            if let Some(slot) = self.tasks.remove(&task_id) {
                out.push(DisplacedTask {
                    requirement: slot.requirement,
                    previous_worker: Some(slot.assignment.worker_id),
                });
            }
        }
        out
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn record_reassignment(&mut self, decision: FailoverDecision) {
        if self.reassignments.len() >= REASSIGNMENT_HISTORY_CAP {
            self.reassignments.pop_front();
        }
        self.reassignments.push_back(decision);
    }

    /// 把任务放进 Pending 队列，等待下一次 `failover` 重试。
    fn park(&mut self, task: DisplacedTask) {
        self.pending.insert(
            task.requirement.task_id.clone(),
            PendingTask {
                requirement: task.requirement,
                previous_worker: task.previous_worker,
            },
        );
    }

    /// 取出全部 Pending 任务，交给本轮 `failover` 重试。
    fn take_pending(&mut self) -> Vec<DisplacedTask> {
        std::mem::take(&mut self.pending)
            .into_values()
            .map(|task| DisplacedTask {
                requirement: task.requirement,
                previous_worker: task.previous_worker,
            })
            .collect()
    }
}

/// 过滤：worker 能不能接这个任务。
fn is_eligible(
    entry: &WorkerEntry,
    usage: &Usage,
    requirement: &TaskRequirement,
    config: &SchedulerConfig,
    now_ms: u64,
) -> bool {
    if entry.registration.state != WorkerState::Ready {
        return false;
    }
    // 心跳已超时但还没被 failover 扫到的 worker 也不派活，避免往死节点上送任务。
    if config.heartbeat_timeout_ms > 0
        && now_ms.saturating_sub(entry.registration.last_heartbeat_ms) > config.heartbeat_timeout_ms
    {
        return false;
    }
    let caps = &entry.registration.capabilities;
    if requirement.gpu_required && !caps.has_gpu_provider() {
        return false;
    }
    if usage.vram_mb.saturating_add(requirement.vram_need_mb) > caps.vram_mb {
        return false;
    }
    match requirement.kind {
        TaskKind::Stream => usage.stream < caps.max_stream_tasks,
        TaskKind::File => usage.file < caps.max_file_tasks,
    }
}

/// 打分：亲和 + 剩余槽位 + 显存余量 + 标签匹配，见模块文档的公式。
fn score_worker(
    entry: &WorkerEntry,
    requirement: &TaskRequirement,
    usage: &Usage,
) -> (i64, String) {
    let caps = &entry.registration.capabilities;
    let loaded: BTreeSet<&str> = caps.loaded_models.iter().map(String::as_str).collect();
    let affinity_hits = requirement
        .models
        .iter()
        .filter(|model| loaded.contains(model.as_str()))
        .count();
    let (capacity, used) = match requirement.kind {
        TaskKind::Stream => (caps.max_stream_tasks, usage.stream),
        TaskKind::File => (caps.max_file_tasks, usage.file),
    };
    // 本次分配之后还剩多少同类槽位：越多说明这台机器后续越从容。
    let slot_headroom = capacity.saturating_sub(used).saturating_sub(1);
    let vram_headroom = caps
        .vram_mb
        .saturating_sub(usage.vram_mb.saturating_add(requirement.vram_need_mb));
    let vram_points = ((vram_headroom / VRAM_HEADROOM_STEP_MB) as i64).min(VRAM_HEADROOM_CAP);
    let label_hits = requirement
        .preferred_labels
        .iter()
        .filter(|(key, value)| caps.labels.get(*key) == Some(*value))
        .count() as i64;

    let score = affinity_hits as i64 * MODEL_AFFINITY_BONUS
        + slot_headroom as i64 * SLOT_HEADROOM_WEIGHT
        + vram_points
        + label_hits * LABEL_MATCH_BONUS;
    let reason = format!(
        "affinity={affinity_hits}/{}, slots_left={slot_headroom}, vram_headroom={vram_headroom}MB, labels={label_hits}",
        requirement.models.len()
    );
    (score, reason)
}

/// 识别 GPU 型 execution provider（大小写不敏感）。
fn is_gpu_provider(provider: &str) -> bool {
    let name = provider.to_ascii_lowercase();
    ["cuda", "directml", "tensorrt", "rocm", "migraphx"]
        .iter()
        .any(|marker| name.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_000;

    fn worker(id: &str, capabilities: WorkerCapabilities) -> WorkerRegistration {
        WorkerRegistration {
            worker_id: WorkerId::new(id),
            address: format!("127.0.0.1:9000/{id}"),
            capabilities,
            state: WorkerState::Ready,
            last_heartbeat_ms: T0,
        }
    }

    fn gpu_caps(vram_mb: u64, stream: usize, file: usize, models: &[&str]) -> WorkerCapabilities {
        WorkerCapabilities {
            gpu_model: Some("NVIDIA GeForce RTX 4090".into()),
            vram_mb,
            execution_providers: vec!["CUDAExecutionProvider".into()],
            loaded_models: models.iter().map(|m| m.to_string()).collect(),
            max_stream_tasks: stream,
            max_file_tasks: file,
            labels: BTreeMap::new(),
        }
    }

    fn cpu_caps(stream: usize, file: usize) -> WorkerCapabilities {
        WorkerCapabilities {
            execution_providers: vec!["CPUExecutionProvider".into()],
            max_stream_tasks: stream,
            max_file_tasks: file,
            ..WorkerCapabilities::default()
        }
    }

    fn stream_task(id: &str) -> TaskRequirement {
        TaskRequirement {
            task_id: id.into(),
            kind: TaskKind::Stream,
            models: vec!["fire-v1".into()],
            gpu_required: false,
            vram_need_mb: 0,
            priority: 5,
            tenant: "tenant-a".into(),
            preferred_labels: BTreeMap::new(),
        }
    }

    fn file_task(id: &str) -> TaskRequirement {
        TaskRequirement {
            kind: TaskKind::File,
            ..stream_task(id)
        }
    }

    fn worker_id(id: &str) -> WorkerId {
        WorkerId::new(id)
    }

    #[test]
    fn register_list_heartbeat_and_unregister() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("worker-b", cpu_caps(2, 2)));
        scheduler.register(worker("worker-a", cpu_caps(2, 2)));

        let ids: Vec<String> = scheduler
            .workers()
            .into_iter()
            .map(|w| w.worker_id.as_str().to_string())
            .collect();
        assert_eq!(ids, vec!["worker-a", "worker-b"], "worker 列表应按 id 升序");

        scheduler.heartbeat(&worker_id("worker-b"), 5_000).unwrap();
        let heartbeat = scheduler
            .workers()
            .into_iter()
            .find(|w| w.worker_id == worker_id("worker-b"))
            .unwrap()
            .last_heartbeat_ms;
        assert_eq!(heartbeat, 5_000);

        assert!(scheduler.unregister(&worker_id("worker-a")).is_some());
        assert_eq!(scheduler.workers().len(), 1);
        assert_eq!(
            scheduler.heartbeat(&worker_id("worker-a"), 9_000),
            Err(ScheduleError::WorkerNotFound(worker_id("worker-a")))
        );
    }

    #[test]
    fn unhealthy_worker_is_not_selected() {
        let scheduler = Scheduler::default();
        let mut registration = worker("w1", cpu_caps(4, 4));
        registration.state = WorkerState::Unhealthy;
        scheduler.register(registration);

        assert_eq!(
            scheduler.assign(&stream_task("t1"), T0),
            Err(ScheduleError::NoCapacity)
        );
    }

    #[test]
    fn draining_worker_is_not_selected() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(4, 4)));
        scheduler.mark_draining(&worker_id("w1")).unwrap();

        assert_eq!(
            scheduler.assign(&stream_task("t1"), T0),
            Err(ScheduleError::NoCapacity)
        );
    }

    #[test]
    fn gpu_task_needs_gpu_execution_provider() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("cpu-only", cpu_caps(4, 4)));

        let mut requirement = stream_task("t1");
        requirement.gpu_required = true;
        assert_eq!(
            scheduler.assign(&requirement, T0),
            Err(ScheduleError::NoCapacity),
            "CPU EP 的 worker 不能接 GPU 任务"
        );

        scheduler.register(worker("gpu", gpu_caps(4_096, 4, 4, &[])));
        let assignment = scheduler.assign(&requirement, T0).unwrap();
        assert_eq!(assignment.worker_id.as_str(), "gpu");
    }

    #[test]
    fn vram_requirement_filters_worker() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("small", gpu_caps(4_096, 2, 2, &[])));

        let mut requirement = stream_task("t1");
        requirement.gpu_required = true;
        requirement.vram_need_mb = 6_000;
        assert_eq!(
            scheduler.assign(&requirement, T0),
            Err(ScheduleError::NoCapacity),
            "显存不足的 worker 必须被过滤"
        );

        scheduler.register(worker("big", gpu_caps(8_192, 2, 2, &[])));
        let assignment = scheduler.assign(&requirement, T0).unwrap();
        assert_eq!(assignment.worker_id.as_str(), "big");
    }

    #[test]
    fn stream_slot_limit_is_enforced() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(1, 4)));

        scheduler.assign(&stream_task("t1"), T0).unwrap();
        assert_eq!(
            scheduler.assign(&stream_task("t2"), T0),
            Err(ScheduleError::NoCapacity),
            "max_stream_tasks=1 时第二路流任务无容量"
        );
    }

    #[test]
    fn file_task_uses_file_slots() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(4, 0)));

        assert_eq!(
            scheduler.assign(&file_task("t1"), T0),
            Err(ScheduleError::NoCapacity),
            "max_file_tasks=0 时文件任务无容量"
        );
    }

    #[test]
    fn bin_packing_prefers_worker_with_more_free_slots() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w-tight", cpu_caps(2, 2)));
        scheduler.register(worker("w-roomy", cpu_caps(4, 4)));

        let assignment = scheduler.assign(&stream_task("t1"), T0).unwrap();
        assert_eq!(
            assignment.worker_id.as_str(),
            "w-roomy",
            "剩余槽位越多分数越高，应优先选择宽裕的 worker"
        );
        // (4-0-1)=3 槽 × 10 = 30；tight 为 (2-0-1)=1 × 10 = 10。
        assert_eq!(assignment.score, 30);
    }

    #[test]
    fn vram_headroom_breaks_tie() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w-small", gpu_caps(2_048, 2, 2, &[])));
        scheduler.register(worker("w-big", gpu_caps(8_192, 2, 2, &[])));

        let assignment = scheduler.assign(&stream_task("t1"), T0).unwrap();
        assert_eq!(assignment.worker_id.as_str(), "w-big");
        // 2×10 槽位分（2 槽 - 0 用 - 1）+ 8192/256=32 显存分。
        assert_eq!(assignment.score, 42);
    }

    #[test]
    fn equal_scores_break_ties_by_worker_id() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("worker-b", cpu_caps(2, 2)));
        scheduler.register(worker("worker-a", cpu_caps(2, 2)));

        for round in 0..3 {
            let task_id = format!("t{round}");
            let assignment = scheduler.assign(&stream_task(&task_id), T0).unwrap();
            assert_eq!(
                assignment.worker_id.as_str(),
                "worker-a",
                "同分必须按 worker_id 升序，结果确定"
            );
            scheduler.release(&task_id);
        }
    }

    #[test]
    fn model_affinity_wins_over_empty_worker() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w-cold", cpu_caps(2, 2)));
        scheduler.register(worker("w-warm", cpu_caps(2, 2)));
        // 让 w-warm 预加载 fire-v1：重新注册为带模型的版本。
        scheduler.register(worker("w-warm", {
            let mut caps = cpu_caps(2, 2);
            caps.loaded_models = vec!["fire-v1".into()];
            caps
        }));

        let assignment = scheduler.assign(&stream_task("t1"), T0).unwrap();
        assert_eq!(
            assignment.worker_id.as_str(),
            "w-warm",
            "已加载同模型的 worker 应获得亲和加分"
        );
        assert!(assignment.reason.contains("affinity=1/1"));
        // 槽位分 10 + 亲和 50。
        assert_eq!(assignment.score, 60);
    }

    #[test]
    fn preferred_labels_add_score() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w-plain", cpu_caps(2, 2)));
        scheduler.register(worker("w-labeled", {
            let mut caps = cpu_caps(2, 2);
            caps.labels.insert("site".into(), "east".into());
            caps
        }));

        let mut requirement = stream_task("t1");
        requirement
            .preferred_labels
            .insert("site".into(), "east".into());

        let assignment = scheduler.assign(&requirement, T0).unwrap();
        assert_eq!(assignment.worker_id.as_str(), "w-labeled");
        assert_eq!(assignment.score, 30, "槽位分 10 + 标签 20");
        scheduler.release("t1");

        // 标签值不匹配时不计分，退回确定性的 id 升序。
        let mut mismatch = stream_task("t2");
        mismatch
            .preferred_labels
            .insert("site".into(), "west".into());
        let assignment = scheduler.assign(&mismatch, T0).unwrap();
        assert_eq!(assignment.worker_id.as_str(), "w-labeled", "同分取 id 升序");
        assert_eq!(assignment.score, 10, "只有槽位分，标签不匹配不计分");
    }

    #[test]
    fn tenant_quota_is_enforced() {
        let scheduler = Scheduler::new(SchedulerConfig {
            max_tasks_per_tenant: 1,
            ..SchedulerConfig::default()
        });
        scheduler.register(worker("w1", cpu_caps(4, 4)));

        scheduler.assign(&stream_task("t1"), T0).unwrap();
        assert_eq!(
            scheduler.assign(&stream_task("t2"), T0),
            Err(ScheduleError::QuotaExceeded {
                tenant: "tenant-a".into(),
                limit: 1,
            })
        );

        let mut other_tenant = stream_task("t3");
        other_tenant.tenant = "tenant-b".into();
        assert!(
            scheduler.assign(&other_tenant, T0).is_ok(),
            "配额按 tenant 独立计算"
        );
        assert_eq!(scheduler.assignments().len(), 2);
    }

    #[test]
    fn stale_worker_is_skipped_before_failover_sweep() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(2, 2)));

        assert_eq!(
            scheduler.assign(&stream_task("t1"), 100_000),
            Err(ScheduleError::NoCapacity),
            "心跳超时的 worker 即使状态还是 Ready 也不派活"
        );
    }

    #[test]
    fn heartbeat_timeout_triggers_failover_reassignment() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w-dead", cpu_caps(4, 4)));
        scheduler.register(worker("w-live", cpu_caps(4, 4)));

        let assignment = scheduler.assign(&stream_task("t1"), T0).unwrap();
        assert_eq!(assignment.worker_id.as_str(), "w-dead", "同分取 id 升序");

        scheduler.heartbeat(&worker_id("w-live"), 100_000).unwrap();
        let decisions = scheduler.failover(100_000);
        assert_eq!(decisions.len(), 1);
        match &decisions[0].outcome {
            FailoverOutcome::Reassigned(new_assignment) => {
                assert_eq!(new_assignment.worker_id.as_str(), "w-live");
            }
            other => panic!("应重新分配，实际 {other:?}"),
        }
        assert_eq!(
            scheduler
                .workers()
                .into_iter()
                .find(|w| w.worker_id == worker_id("w-dead"))
                .unwrap()
                .state,
            WorkerState::Unhealthy
        );
        assert_eq!(scheduler.assignments()[0].worker_id.as_str(), "w-live");
    }

    #[test]
    fn failover_without_capacity_marks_pending_then_recovers() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(2, 2)));
        scheduler.assign(&stream_task("t1"), T0).unwrap();

        let decisions = scheduler.failover(100_000);
        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            decisions[0].outcome,
            FailoverOutcome::Pending { .. }
        ));
        assert!(scheduler.assignments().is_empty(), "Pending 不算运行中");
        assert_eq!(scheduler.pending_tasks().len(), 1);

        // 新 worker 上线，下一次巡检自动恢复。
        scheduler.register(worker("w2", cpu_caps(2, 2)));
        scheduler.heartbeat(&worker_id("w2"), 100_000).unwrap();
        let decisions = scheduler.failover(100_000);
        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            decisions[0].outcome,
            FailoverOutcome::Reassigned(_)
        ));
        assert!(scheduler.pending_tasks().is_empty());
        assert_eq!(scheduler.assignments()[0].worker_id.as_str(), "w2");
    }

    #[test]
    fn unregistered_worker_tasks_enter_failover() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(2, 2)));
        scheduler.register(worker("w2", cpu_caps(2, 2)));
        let assignment = scheduler.assign(&stream_task("t1"), T0).unwrap();
        assert_eq!(assignment.worker_id.as_str(), "w1");

        scheduler.unregister(&worker_id("w1"));
        let decisions = scheduler.failover(T0 + 1);
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].previous_worker, Some(worker_id("w1")));
        match &decisions[0].outcome {
            FailoverOutcome::Reassigned(new_assignment) => {
                assert_eq!(new_assignment.worker_id.as_str(), "w2");
            }
            other => panic!("应重新分配，实际 {other:?}"),
        }
    }

    #[test]
    fn drain_keeps_running_tasks_until_grace_expires() {
        let scheduler = Scheduler::new(SchedulerConfig {
            drain_grace_ms: 10_000,
            ..SchedulerConfig::default()
        });
        scheduler.register(worker("w1", cpu_caps(4, 4)));
        scheduler.register(worker("w2", cpu_caps(4, 4)));
        scheduler.assign(&stream_task("t1"), T0).unwrap();
        assert_eq!(scheduler.assignments()[0].worker_id.as_str(), "w1");

        scheduler.drain(&worker_id("w1"), 2_000).unwrap();
        // 排水期间不接新任务。
        let assignment = scheduler.assign(&stream_task("t2"), 2_000).unwrap();
        assert_eq!(assignment.worker_id.as_str(), "w2");

        // 宽限期内任务保持不动。
        assert!(scheduler.failover(5_000).is_empty());
        assert_eq!(scheduler.assignments().len(), 2);

        // 超过宽限期：强制 Unhealthy 并迁移。
        let decisions = scheduler.failover(20_000);
        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            decisions[0].outcome,
            FailoverOutcome::Reassigned(_)
        ));
        let owners: Vec<String> = scheduler
            .assignments()
            .into_iter()
            .map(|a| a.worker_id.as_str().to_string())
            .collect();
        assert_eq!(owners, vec!["w2", "w2"], "w1 的任务应迁移到 w2");
    }

    #[test]
    fn priority_orders_failover_reassignment() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w-dead", cpu_caps(4, 4)));
        scheduler.register(worker("w-live", cpu_caps(1, 1)));

        let mut high = stream_task("t-high");
        high.priority = 9;
        let mut low = stream_task("t-low");
        low.priority = 1;
        scheduler.assign(&high, T0).unwrap();
        scheduler.assign(&low, T0).unwrap();
        assert!(
            scheduler
                .assignments()
                .iter()
                .all(|a| a.worker_id.as_str() == "w-dead"),
            "两台初始状态下 w-dead 槽位更多，两个任务都应先落上去"
        );

        scheduler.heartbeat(&worker_id("w-live"), 100_000).unwrap();
        let decisions = scheduler.failover(100_000);
        let high_decision = decisions
            .iter()
            .find(|d| d.task_id == "t-high")
            .expect("应有 t-high 的结论");
        let low_decision = decisions
            .iter()
            .find(|d| d.task_id == "t-low")
            .expect("应有 t-low 的结论");
        assert!(matches!(
            high_decision.outcome,
            FailoverOutcome::Reassigned(_)
        ));
        assert!(matches!(
            low_decision.outcome,
            FailoverOutcome::Pending { .. }
        ));
        assert_eq!(scheduler.assignments().len(), 1);
        assert_eq!(scheduler.assignments()[0].task_id, "t-high");
    }

    #[test]
    fn heartbeat_recovers_unhealthy_worker() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(2, 2)));
        scheduler.assign(&stream_task("t1"), T0).unwrap();

        assert_eq!(scheduler.failover(100_000).len(), 1);
        assert_eq!(scheduler.workers()[0].state, WorkerState::Unhealthy);

        scheduler.heartbeat(&worker_id("w1"), 200_000).unwrap();
        assert_eq!(scheduler.workers()[0].state, WorkerState::Ready);

        let assignment = scheduler.assign(&stream_task("t2"), 200_000).unwrap();
        assert_eq!(assignment.worker_id.as_str(), "w1");

        // 恢复后巡检会把 Pending 的 t1 一并接回。
        let decisions = scheduler.failover(200_000);
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].task_id, "t1");
        assert!(scheduler.pending_tasks().is_empty());
    }

    #[test]
    fn release_frees_capacity() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(1, 1)));

        let assignment = scheduler.assign(&stream_task("t1"), T0).unwrap();
        assert_eq!(scheduler.release("t1"), Some(assignment));
        assert!(scheduler.release("t1").is_none());

        assert!(
            scheduler.assign(&stream_task("t2"), T0).is_ok(),
            "释放后槽位应重新可用"
        );
        assert_eq!(
            scheduler.assign(&stream_task("t3"), T0),
            Err(ScheduleError::NoCapacity)
        );
    }

    #[test]
    fn serde_roundtrip_and_forward_compatible_requirement() {
        let registration = worker("w1", gpu_caps(8_192, 2, 2, &["fire-v1"]));
        let json = serde_json::to_string(&registration).unwrap();
        let decoded: WorkerRegistration = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, registration);
        assert!(
            json.contains("\"worker_id\":\"w1\""),
            "worker_id 应内联为字符串: {json}"
        );

        // 旧 JSON 缺少 `preferred_labels` 也必须能读。
        let requirement: TaskRequirement = serde_json::from_str(
            r#"{"task_id":"t1","kind":"stream","models":[],"gpu_required":false,
                "vram_need_mb":0,"priority":3,"tenant":"tenant-a"}"#,
        )
        .unwrap();
        assert!(requirement.preferred_labels.is_empty());
        assert_eq!(requirement.kind, TaskKind::Stream);
        assert_eq!(requirement.priority, 3);
    }

    #[test]
    fn failover_decision_carries_requirement_and_monotonic_seq() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w-dead", cpu_caps(2, 2)));
        scheduler.register(worker("w-live", cpu_caps(2, 2)));
        scheduler.assign(&stream_task("t1"), T0).unwrap();

        scheduler.heartbeat(&worker_id("w-live"), 100_000).unwrap();
        let decisions = scheduler.failover(100_000);
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].requirement.task_id, "t1");
        assert_eq!(decisions[0].requirement.kind, TaskKind::Stream);
        assert!(decisions[0].seq > 0);

        // 节点下线触发第二次重分配，序号必须继续递增，供调用方去重。
        scheduler.register(worker("w-live2", cpu_caps(2, 2)));
        scheduler.heartbeat(&worker_id("w-live2"), 300_000).unwrap();
        scheduler.unregister(&worker_id("w-live"));
        let again = scheduler.failover(300_000);
        assert_eq!(again.len(), 1);
        assert!(again[0].seq > decisions[0].seq);
    }

    #[test]
    fn reassignments_since_excludes_already_seen_decisions() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w-dead", cpu_caps(2, 2)));
        scheduler.register(worker("w-live", cpu_caps(2, 2)));
        scheduler.assign(&stream_task("t1"), T0).unwrap();
        scheduler.heartbeat(&worker_id("w-live"), 100_000).unwrap();

        let cursor = scheduler.decision_seq();
        let decisions = scheduler.failover(100_000);
        assert_eq!(decisions.len(), 1);

        let fresh = scheduler.reassignments_since(cursor);
        assert_eq!(fresh.len(), 1, "游标之后的重分配应只返回一次");
        assert_eq!(fresh[0].task_id, "t1");

        // 用返回的最大序号作为新游标，再次查询应为空（同一决策不重复派发）。
        let next_cursor = fresh.iter().map(|decision| decision.seq).max().unwrap();
        assert!(
            scheduler.reassignments_since(next_cursor).is_empty(),
            "同一决策不能被重复处理"
        );
    }

    #[test]
    fn reassignments_since_skips_pending_retries() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(1, 1)));
        scheduler.assign(&stream_task("t1"), T0).unwrap();

        let cursor = scheduler.decision_seq();
        let decisions = scheduler.failover(100_000);
        assert!(matches!(
            decisions[0].outcome,
            FailoverOutcome::Pending { .. }
        ));
        // Pending 只表达“暂无容量”，不是重分配，不能出现在去重集合里。
        assert!(scheduler.reassignments_since(cursor).is_empty());
    }

    #[test]
    fn requeue_parks_task_and_next_failover_retries() {
        let scheduler = Scheduler::default();
        scheduler.register(worker("w1", cpu_caps(2, 2)));
        let requirement = stream_task("t1");
        scheduler.assign(&requirement, T0).unwrap();

        // 模拟派发失败：摘下分配，回到 Pending。
        scheduler.requeue(requirement.clone(), Some(worker_id("w1")));
        assert!(scheduler.assignments().is_empty());
        assert_eq!(scheduler.pending_tasks().len(), 1);
        assert_eq!(
            scheduler.requirement_for("t1"),
            Some(requirement),
            "Pending 任务也应能取到需求"
        );

        // 下一轮巡检按新序号重新分配并返回 Reassigned。
        scheduler.heartbeat(&worker_id("w1"), 200_000).unwrap();
        let decisions = scheduler.failover(200_000);
        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            decisions[0].outcome,
            FailoverOutcome::Reassigned(_)
        ));
        assert_eq!(decisions[0].previous_worker, Some(worker_id("w1")));
        assert!(scheduler.pending_tasks().is_empty());
    }

    #[test]
    fn requirement_for_is_none_for_unregistered_tasks() {
        let scheduler = Scheduler::default();
        assert!(scheduler.requirement_for("ghost").is_none());
        assert_eq!(scheduler.decision_seq(), 0);
    }
}
