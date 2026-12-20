import request from './request'
import type { Severity } from '@/types/contracts'

/** 告警状态：`new → acked → investigating → resolved`，`resolved` 为终态。 */
export type AlertStatus = 'new' | 'acked' | 'investigating' | 'resolved'

/** 办结处置结论。 */
export type AlertDisposition = 'true_fire' | 'false_alarm' | 'test' | 'other'

export interface AlertTimelineEntry {
  action: 'ack' | 'investigate' | 'resolve' | string
  by: string
  at_ms: number
  at?: string
  note?: string
  disposition?: AlertDisposition
}

/** 告警查询结果条目，字段与 `fg-server::routes::alerts::alert_to_json` 一致。 */
export interface AlertTimelineShot {
  at_ms: number
  track_id: number
  class_name: string
  confidence: number
  center?: [number, number]
  file?: string
  image_url?: string
}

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
  /** 证据时间线（同一目标按间隔截取的带框截图），按时间升序。 */
  evidence_timeline?: AlertTimelineShot[]
  acked_by: string | null
  ack_at_ms?: number | null
  resolved_at_ms: number | null
  resolved_by?: string | null
  disposition?: AlertDisposition | null
  resolution_note?: string | null
  timeline?: AlertTimelineEntry[]
}

export interface AlertListQuery {
  status?: AlertStatus
  task_id?: string
  rule_id?: string
  limit?: number
  offset?: number
}

export interface AlertListRes {
  alerts: Alert[]
  total: number
  limit: number
  offset: number
}

export interface AlertSummaryRes {
  total: number
  open: number
  by_status: Record<AlertStatus, number>
}

export const alertsApi = {
  list: (params?: AlertListQuery): Promise<AlertListRes> =>
    request.get('/alerts', { params }),

  summary: (): Promise<AlertSummaryRes> =>
    request.get('/alerts/summary'),

  ack: (id: string, note = '', expectedUpdatedAtMs?: number): Promise<Alert> =>
    request.post(`/alerts/${id}/ack`, {
      note,
      expected_updated_at_ms: expectedUpdatedAtMs,
    }),

  investigate: (id: string, note = '', expectedUpdatedAtMs?: number): Promise<Alert> =>
    request.post(`/alerts/${id}/investigate`, {
      note,
      expected_updated_at_ms: expectedUpdatedAtMs,
    }),

  resolve: (id: string, disposition: AlertDisposition, note: string, expectedUpdatedAtMs?: number): Promise<Alert> =>
    request.post(`/alerts/${id}/resolve`, {
      disposition,
      note,
      expected_updated_at_ms: expectedUpdatedAtMs,
    }),
}
