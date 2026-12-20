/**
 * 审计日志展示：后端存的是稳定代码（如 `organization.create` / `task:xxx`），
 * Web 端统一翻译成中文；未知代码按段翻译并保留原始值提示，便于排障。
 */
const ACTION_LABELS: Record<string, string> = {
  login: '登录',
  logout: '退出登录',
  register: '注册账号',
  media_access: '访问媒体资源',
  audit_query: '查询审计日志',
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
  'model.create': '新建模型',
  'model.update': '修改模型',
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
  'rule.create': '新建规则',
  'rule.delete': '删除规则',
  'alert.ack': '认领告警',
  'alert.investigate': '进入告警处置',
  'alert.resolve': '办结告警',
  'alert.notify': '发送告警通知',
  'onvif.discover': '扫描 ONVIF 设备',
  'onvif.stream_uri': '获取 ONVIF 取流地址',
  'audit.verify': '校验审计链',
  'rbac.deny': '权限不足被拒绝',
  'worker.register': '注册计算节点',
  'worker.drain': '计算节点排水',
  'worker.failover': '计算节点故障转移',
  webrtc_proxy: '请求低延迟播放信令',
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
  drain: '排水',
  failover: '故障转移',
  verify: '校验',
  discover: '扫描',
  investigate: '进入处置',
  resolve: '办结',
  ack: '认领',
  notify: '通知',
  config: '配置',
  models: '模型',
  access: '权限',
  stream_uri: '取流地址',
  deny: '拒绝',
  login: '登录',
  logout: '退出登录',
}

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

/** 资源代码（`task:xxx`、`alert:xxx`、`account`…）→ 可读中文。 */
export function formatAuditResource(resource?: string | null): string {
  const code = (resource ?? '').trim()
  if (!code) return '—'
  if (code === 'account') return '账号'
  if (code === 'session') return '登录会话'
  if (code === 'audit_logs') return '审计日志'
  if (code === 'task_read' || code === 'task_write' || code === 'task_delete'
    || code === 'model_read' || code === 'model_write' || code === 'rule_read'
    || code === 'rule_write' || code === 'alert_read' || code === 'alert_ack'
    || code === 'user_manage' || code === 'audit_read' || code === 'config_write'
    || code === 'system_manage') {
    return `权限 · ${PERMISSION_LABELS[code] ?? code}`
  }
  const [prefix, ...rest] = code.split(':')
  const target = rest.join(':')
  const PREFIX_LABELS: Record<string, string> = {
    task: '任务',
    alert: '告警',
    model: '模型',
    rule: '规则',
    user: '用户',
    organization: '组织',
    org: '组织',
    worker: '计算节点',
    media: '媒体资源',
  }
  const label = PREFIX_LABELS[prefix]
  if (label) {
    if (!target) return label
    // 短 ID 原样展示便于在其它页面按 ID 搜索；长 ID 截断保持表格紧凑。
    const shortId = target.length > 12 ? `${target.slice(0, 8)}…` : target
    return `${label} · ${shortId}`
  }
  return code
}

const PERMISSION_LABELS: Record<string, string> = {
  task_read: '查看任务',
  task_write: '创建/执行任务',
  task_delete: '删除任务',
  model_read: '查看模型',
  model_write: '上传/修改模型',
  rule_read: '查看规则',
  rule_write: '修改规则',
  alert_read: '查看告警',
  alert_ack: '处置告警',
  user_manage: '管理用户与组织',
  audit_read: '查看审计日志',
  config_write: '修改系统配置',
  system_manage: '系统运维',
}

/** 结果代码 → 中文标签 + 标签颜色。 */
export function formatAuditResult(result?: string | null): { label: string; color: string } {
  switch ((result ?? '').trim()) {
    case 'success':
      return { label: '成功', color: 'green' }
    case 'sso':
      return { label: '单点登录成功', color: 'green' }
    case 'failed':
    case 'failure':
      return { label: '失败', color: 'red' }
    case 'denied':
      return { label: '已拒绝', color: 'volcano' }
    case 'sso_denied':
      return { label: '单点登录被拒', color: 'volcano' }
    default:
      return { label: result || '—', color: 'default' }
  }
}

const DETAIL_KEY_LABELS: Record<string, string> = {
  name: '任务名称',
  config_version: '配置版本',
  models: '模型',
  role: '角色',
  org_id: '所属组织',
  roles: '角色',
  task: '任务',
  alert: '告警',
  status: '状态',
  note: '说明',
  disposition: '处置结论',
  limit: '每页条数',
  offset: '偏移',
  from_seq: '起始序号',
  ok: '校验通过',
  tampered: '异常位置',
  worker: '计算节点',
  result: '结果',
  action: '动作',
  elapsed_ms: '耗时(ms)',
  error: '错误',
}

const DETAIL_VALUE_LABELS: Record<string, Record<string, string>> = {
  status: {
    new: '待处置',
    acked: '已认领',
    investigating: '处置中',
    resolved: '已解决',
  },
  disposition: {
    true_fire: '确认火情',
    false_alarm: '误报',
    test: '演练测试',
    other: '其他',
  },
  roles: {
    system_admin: '超级管理员',
    security_admin: '安全管理员',
    audit_admin: '审计管理员',
    org_admin: '组织管理员',
    operator: '操作员',
    viewer: '只读用户',
  },
  result: {
    accepted: '已接收',
    already_held: '已被持有',
    already_stopped: '已停止',
    error: '失败',
  },
}

const DETAIL_PHRASES: Record<string, string> = {
  'invalid password': '密码错误',
  'unknown user': '用户不存在',
  'account locked': '账号因多次失败被临时锁定',
  'rate limited': '触发频率限制',
  'anonymous registration disabled': '自助注册已关闭',
  'self-registration disabled by configuration': '自助注册已关闭',
  'verify failed': '证据清单校验失败',
  'download results': '导出任务结果',
  'Not authenticated': '未登录',
}

/**
 * 详情字段（`key=value` 串或整段英文原因）→ 中文描述。
 * 未识别的字段保留 `键: 值` 形态，避免吞掉排障信息。
 */
export function formatAuditDetail(detail?: string | null): string {
  const raw = (detail ?? '').trim()
  if (!raw) return '—'

  const phrase = DETAIL_PHRASES[raw.toLowerCase()]
  if (phrase) return phrase

  // `download results: {...}` 这类带前缀 JSON 的详情：翻译前缀即可。
  const colonIdx = raw.indexOf(': ')
  if (colonIdx > 0) {
    const head = raw.slice(0, colonIdx).trim().toLowerCase()
    if (DETAIL_PHRASES[head]) {
      const rest = raw.slice(colonIdx + 2).trim()
      const brief = rest.length > 80 ? `${rest.slice(0, 80)}…` : rest
      return `${DETAIL_PHRASES[head]}（${brief}）`
    }
  }

  // 以 `key=value` 为主体的详情：逐个键翻译。
  const tokens = raw.match(/(?:[^\s=]+=(?:"[^"]*"|\[[^\]]*\]|\{[^}]*\}|\S+))/g)
  if (!tokens || tokens.length === 0 || tokens.join(' ').length < raw.length * 0.6) {
    return raw
  }
  const parts: string[] = []
  for (const token of tokens) {
    const eq = token.indexOf('=')
    if (eq <= 0) {
      parts.push(token)
      continue
    }
    const key = token.slice(0, eq)
    let value = token.slice(eq + 1).replace(/^"|"$/g, '')
    const valueMap = DETAIL_VALUE_LABELS[key]
    if (valueMap) {
      if (value.startsWith('[') && value.endsWith(']')) {
        value = value
          .slice(1, -1)
          .split(',')
          .map((item) => valueMap[item.trim().replace(/^"|"$/g, '')] ?? item.trim().replace(/^"|"$/g, ''))
          .join('、')
      } else {
        value = valueMap[value] ?? value
      }
    }
    if (value === 'None' || value === '""' || value === '') value = '未设置'
    if (value === 'true') value = '是'
    if (value === 'false') value = '否'
    if (value.length > 60) value = `${value.slice(0, 60)}…`
    const label = DETAIL_KEY_LABELS[key] ?? key
    parts.push(`${label}：${value}`)
  }
  return parts.join('；')
}
