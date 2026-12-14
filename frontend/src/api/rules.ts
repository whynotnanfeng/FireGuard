import request from './request'
import type { Severity } from '@/types/contracts'

/** 组合条件逻辑，与 `fg_app::rules::ConditionLogic` 的 snake_case 序列化一致。 */
export type ConditionLogic = 'all' | 'any'

export interface RuleCondition {
  class_name: string
  min_confidence: number
  in_region: boolean
}

/** 多边形区域；`points` 为 `[[x, y], ...]`（Rust `(f32, f32)` 序列化为二元数组）。 */
export interface RuleRegion {
  points: Array<[number, number]>
}

/**
 * 规则定义，字段与 `fg_app::rules::RuleDefinition` 一致。
 *
 * `config_error` 仅在数据库里的 `config_json` 无法解析时出现，此时除
 * `id` / `name` / `enabled` 外的字段都可能缺失。
 */
export interface RuleDefinition {
  id: string
  name: string
  enabled: boolean
  target_classes: string[]
  region: RuleRegion | null
  min_duration_ms: number | null
  min_count: number | null
  count_window_ms: number | null
  conditions: RuleCondition[]
  condition_logic: ConditionLogic
  debounce_ms: number
  escalate_after_ms: number | null
  severity: Severity
  config_error?: boolean
}

export interface RuleListRes {
  rules: RuleDefinition[]
}

export interface RuleUpsertRes {
  updated: number
  rules: RuleDefinition[]
}

export const rulesApi = {
  list: (): Promise<RuleListRes> =>
    request.get('/rules'),

  /** 新建：ID 重复时后端返回 409，不会静默覆盖。 */
  create: (rules: RuleDefinition[]): Promise<RuleUpsertRes> =>
    request.post('/rules', { rules }),

  /** 批量 upsert（编辑/配置同步）；后端接受裸数组或 `{ rules: [...] }`。 */
  upsert: (rules: RuleDefinition[]): Promise<RuleUpsertRes> =>
    request.put('/rules', { rules }),

  delete: (id: string): Promise<{ deleted: boolean; id: string }> =>
    request.delete(`/rules/${id}`),
}
