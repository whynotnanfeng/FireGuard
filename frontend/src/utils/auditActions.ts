/**
 * 审计动作展示：后端存的是稳定代码（如 `organization.create`），
 * Web 端统一翻译成中文；未知代码按段翻译后仍保留原样提示，便于排障。
 */
const ACTION_LABELS: Record<string, string> = {
  login: '登录',
  logout: '退出登录',
  register: '注册账号',
  'task.create': '创建任务',
  'task.execute': '执行任务',
  'task.stop': '停止任务',
  'task.update': '修改任务',
  'task.delete': '删除任务',
  'task.config.update': '修改任务配置',
  'task.models.update': '修改任务模型',
  'task.dispatch': '派发任务',
  'task.redispatch': '重新派发任务',
  'task.export': '导出任务结果',
  'model.upload': '上传模型',
  'model.delete': '删除模型',
  'organization.create': '创建组织',
  'organization.update': '修改组织',
  'organization.delete': '删除组织',
  'organization.upsert': '保存组织',
  'user.create': '创建用户',
  'user.update': '修改用户',
  'user.delete': '删除用户',
  'user.access.update': '修改用户权限',
  'role.create': '创建角色',
  'role.update': '修改角色',
  'role.delete': '删除角色',
  'rule.upsert': '保存规则',
  'rule.delete': '删除规则',
  'alert.ack': '确认告警',
  'alert.resolve': '处理告警',
  'alert.notify': '告警通知',
  'onvif.discover': '扫描 ONVIF 设备',
  'onvif.stream_uri': '获取 ONVIF 取流地址',
  'audit.verify': '校验审计链',
  'rbac.deny': '权限拒绝',
  'worker.register': '注册 Worker',
  'worker.drain': '排空 Worker',
  'worker.failover': 'Worker 故障转移',
}

const SEGMENT_LABELS: Record<string, string> = {
  create: '创建',
  update: '修改',
  upsert: '保存',
  delete: '删除',
  execute: '执行',
  stop: '停止',
  upload: '上传',
  export: '导出',
  dispatch: '派发',
  redispatch: '重新派发',
  register: '注册',
  drain: '排空',
  failover: '故障转移',
  verify: '校验',
  discover: '扫描',
  resolve: '处理',
  ack: '确认',
  notify: '通知',
  config: '配置',
  models: '模型',
  access: '权限',
  stream_uri: '取流地址',
  deny: '拒绝',
  login: '登录',
  logout: '退出登录',
}

/** 把审计动作代码转成可读中文；未知代码按 `.` 分段翻译，保留原始含义。 */
export function formatAuditAction(action?: string | null): string {
  const code = (action ?? '').trim()
  if (!code) return '—'
  const exact = ACTION_LABELS[code]
  if (exact) return exact
  return code
    .split('.')
    .map((segment) => SEGMENT_LABELS[segment] ?? segment)
    .join(' · ')
}
