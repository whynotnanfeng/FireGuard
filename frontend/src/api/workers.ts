import request from './request'

/** worker 生命周期状态，与 `fg_app::scheduler::WorkerState` 一致。 */
export type WorkerState = 'ready' | 'draining' | 'unhealthy'

/** worker 上报的能力画像，与 `fg_app::scheduler::WorkerCapabilities` 一致。 */
export interface WorkerCapabilities {
  gpu_model: string | null
  vram_mb: number
  execution_providers: string[]
  loaded_models: string[]
  max_stream_tasks: number
  max_file_tasks: number
  labels: Record<string, string>
}

/** `GET /api/workers` 返回的 worker 视图（含在线判定与心跳年龄）。 */
export interface WorkerView {
  worker_id: string
  address: string
  state: WorkerState
  online: boolean
  last_heartbeat_ms: number
  heartbeat_age_ms: number
  capabilities: WorkerCapabilities
}

export interface WorkerListRes {
  workers: WorkerView[]
  total: number
}

/** 注册请求体；`state` 省略时服务端按 `ready` 处理并刷新心跳时间。 */
export interface WorkerRegistration {
  worker_id: string
  address: string
  capabilities?: Partial<WorkerCapabilities>
  state?: WorkerState
}

/** 一次分配决策，与 `fg_app::scheduler::Assignment` 一致。 */
export interface Assignment {
  task_id: string
  worker_id: string
  score: number
  reason: string
}

export interface AssignmentListRes {
  assignments: Assignment[]
  total: number
}

export type TaskKind = 'stream' | 'file'

/** 等待容量的任务需求，与 `fg_app::scheduler::TaskRequirement` 一致。 */
export interface TaskRequirement {
  task_id: string
  kind: TaskKind
  models: string[]
  gpu_required: boolean
  vram_need_mb: number
  priority: number
  tenant: string
  preferred_labels: Record<string, string>
}

export interface PendingListRes {
  pending: TaskRequirement[]
  total: number
}

/** 故障重调度结果分支（serde 外部标签：`{ reassigned: ... }` / `{ pending: ... }`）。 */
export type FailoverOutcome =
  | { reassigned: Assignment }
  | { pending: { reason: string } }

export interface FailoverDecision {
  task_id: string
  previous_worker: string | null
  outcome: FailoverOutcome
}

export interface FailoverResult {
  decisions: FailoverDecision[]
  reassigned: number
  pending: number
  total: number
}

export const workersApi = {
  list: (): Promise<WorkerListRes> =>
    request.get('/workers'),

  register: (body: WorkerRegistration): Promise<WorkerView> =>
    request.post('/workers', body),

  heartbeat: (id: string): Promise<{ ok: boolean; worker_id: string; last_heartbeat_ms: number }> =>
    request.post(`/workers/${id}/heartbeat`),

  /** `force=true` 走带宽限强制排水，超期由 failover 迁移。 */
  drain: (id: string, force = false): Promise<{ ok: boolean; worker_id: string; state: WorkerState; force: boolean }> =>
    request.post(`/workers/${id}/drain`, { force }),

  assignments: (): Promise<AssignmentListRes> =>
    request.get('/scheduler/assignments'),

  pending: (): Promise<PendingListRes> =>
    request.get('/scheduler/pending'),

  failover: (): Promise<FailoverResult> =>
    request.post('/scheduler/failover'),
}
