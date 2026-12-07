import request from './request'

/** 审计日志条目，字段与 `fg-store::audit::AuditEntry` 的序列化结果一致。 */
export interface AuditLogEntry {
  id: string
  occurred_at_ms: number
  user_id: string
  username: string
  action: string
  resource: string
  detail: string
  ip: string
  result: string
  seq: number
  prev_hash: string
  hash: string
  entry_digest: string
}

/** `/api/audit-logs/verify` 响应；`tampered_positions` 为从 0 开始的相对下标。 */
export interface AuditVerifyResult {
  ok: boolean
  tampered_positions: number[]
}

/**
 * 查询审计日志。
 *
 * 后端返回裸数组（不包含 total），分页由调用方根据页大小与返回条数推导。
 */
export function listAuditLogs(limit = 100, offset = 0): Promise<AuditLogEntry[]> {
  return request.get('/audit-logs', { params: { limit, offset } })
}

/** 校验审计哈希链；`fromSeq` 省略时从最后一个锚点（或创世）开始。 */
export function verifyAuditChain(fromSeq?: number): Promise<AuditVerifyResult> {
  const params = fromSeq === undefined ? undefined : { from_seq: fromSeq }
  return request.get('/audit-logs/verify', { params })
}
