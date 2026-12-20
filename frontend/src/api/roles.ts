import request from './request'

export type DataScope = 'all' | 'org_subtree' | 'org_self' | 'own'

export interface RoleDef {
  code: string
  name: string
  description: string
  actions: string[]
  data_scope: DataScope
  builtin: boolean
}

export interface RolesListRes {
  roles: RoleDef[]
  actions: Array<{ code: string; is_write: boolean }>
}

export interface RoleInput {
  code?: string
  name: string
  description?: string
  actions: string[]
  data_scope?: DataScope
}

export const rolesApi = {
  list: (): Promise<RolesListRes> => request.get('/roles'),
  create: (body: RoleInput): Promise<RoleDef> => request.post('/roles', body),
  update: (code: string, body: RoleInput): Promise<RoleDef> =>
    request.put(`/roles/${encodeURIComponent(code)}`, body),
  remove: (code: string): Promise<{ deleted: boolean; code: string }> =>
    request.delete(`/roles/${encodeURIComponent(code)}`),
}

/** 权限动作 → 中文说明（与后端 fg_app::rbac::Action 一一对应）。 */
export const ACTION_GROUPS: Array<{
  label: string
  actions: Array<{ code: string; label: string; desc: string }>
}> = [
  {
    label: '任务',
    actions: [
      { code: 'task_read', label: '查看任务', desc: '查看任务列表、详情、检测记录与回放' },
      { code: 'task_write', label: '创建 / 操作任务', desc: '新建、编辑、执行、停止与热更新任务' },
      { code: 'task_delete', label: '删除任务', desc: '删除任务及其检测结果、录像' },
    ],
  },
  {
    label: '模型库',
    actions: [
      { code: 'model_read', label: '查看模型', desc: '查看模型列表、详情与标签' },
      { code: 'model_write', label: '管理模型', desc: '上传、编辑、删除模型' },
    ],
  },
  {
    label: '规则与告警',
    actions: [
      { code: 'rule_read', label: '查看规则', desc: '查看告警规则定义' },
      { code: 'rule_write', label: '管理规则', desc: '新建、修改、启停、删除告警规则' },
      { code: 'alert_read', label: '查看告警', desc: '查看告警列表、证据与处置记录' },
      { code: 'alert_ack', label: '处置告警', desc: '认领、添加进展、办结告警' },
    ],
  },
  {
    label: '用户与组织',
    actions: [
      { code: 'user_manage', label: '管理用户', desc: '调整用户组织与角色（管理员受角色层级限制）' },
    ],
  },
  {
    label: '审计',
    actions: [
      { code: 'audit_read', label: '查看审计日志', desc: '查询审计日志并校验审计链（只读）' },
    ],
  },
  {
    label: '系统运维',
    actions: [
      { code: 'config_write', label: '修改系统配置', desc: '调整系统运行参数与集成配置' },
      { code: 'system_manage', label: '系统管理', desc: '组织树、角色权限、Worker 调度与系统运维' },
    ],
  },
]

export const ACTION_LABELS: Record<string, string> = Object.fromEntries(
  ACTION_GROUPS.flatMap((group) => group.actions.map((action) => [action.code, action.label])),
)

export const DATA_SCOPE_LABELS: Record<DataScope, string> = {
  all: '全部组织',
  org_subtree: '本组织及下级',
  org_self: '本组织',
  own: '仅本人',
}
