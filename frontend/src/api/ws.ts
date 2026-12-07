import type { TaskStatus } from '@/types/contracts'

/** 通知频道（`/ws/notifications`）实际会出现的状态；`deleted` 不在任务状态机内。 */
export type TaskNotificationStatus = TaskStatus | 'deleted'

/**
 * 任务状态推送（P-C08 契约类型）。
 *
 * 线上格式是扁平结构（见 `fg-app::engine::broadcast_status`）：
 * `{ type: "task_status_update", task_id, status, message }`。
 * 它与 `EventPayload::TaskStatus` 的 `{ type, data }` 信封不同，不要混用。
 */
export interface TaskStatusNotification {
  type: 'task_status_update'
  task_id: string
  status: TaskNotificationStatus
  message: string | null
}

const KNOWN_STATUSES: readonly string[] = [
  'pending',
  'queued',
  'initializing',
  'running',
  'completed',
  'failed',
  'exception',
  'deleted',
]

/**
 * 解析 WebSocket 原始文本。
 *
 * 非本频道消息（检测推送、心跳等）或字段不合法时返回 `null`，不抛异常：
 * 通知连接是长连接，解析失败不能中断后续消息。
 */
export function parseTaskStatusNotification(raw: string): TaskStatusNotification | null {
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch {
    return null
  }
  if (typeof parsed !== 'object' || parsed === null) return null
  const message = parsed as Record<string, unknown>
  if (message.type !== 'task_status_update') return null
  if (typeof message.task_id !== 'string' || typeof message.status !== 'string') return null
  if (!KNOWN_STATUSES.includes(message.status)) return null
  return {
    type: 'task_status_update',
    task_id: message.task_id,
    status: message.status as TaskNotificationStatus,
    message: typeof message.message === 'string' ? message.message : null,
  }
}
