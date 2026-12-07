import request from './request'
import type { Severity } from '@/types/contracts'

/** 告警状态：`new → acked → investigating → resolved`，`resolved` 为终态。 */
export type AlertStatus = 'new' | 'acked' | 'investigating' | 'resolved'

/** 告警查询结果条目，字段与 `fg-server::routes::alerts::alert_to_json` 一致。 */
export interface Alert {
  id: string
  dedupe_key: string
  rule_id: string
  task_id: string
  severity: Severity
  status: AlertStatus
  created_at_ms: number
  updated_at_ms: number
  escalation_level: number
  hit_count: number
  /** `evidence_json` 解析后的任意 JSON，通常为字符串数组。 */
  evidence: unknown
  acked_by: string | null
  resolved_at_ms: number | null
}

export interface AlertListQuery {
  status?: AlertStatus
  task_id?: string
  limit?: number
  offset?: number
}

export interface AlertListRes {
  alerts: Alert[]
  total: number
  limit: number
  offset: number
}

export const alertsApi = {
  list: (params?: AlertListQuery): Promise<AlertListRes> =>
    request.get('/alerts', { params }),

  ack: (id: string): Promise<Alert> =>
    request.post(`/alerts/${id}/ack`),

  investigate: (id: string): Promise<Alert> =>
    request.post(`/alerts/${id}/investigate`),

  resolve: (id: string): Promise<Alert> =>
    request.post(`/alerts/${id}/resolve`),
}
