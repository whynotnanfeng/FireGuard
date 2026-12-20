#!/usr/bin/env node
/**
 * 同组织共享任务 WebSocket 鉴权检查（/ws/stream/{taskId}）。
 *
 * 背景：`/ws/stream` 曾只允许任务属主本人，而同组织成员在 REST / HLS 上按数据范围
 * 可见——结果同组织成员打开共享任务时画面正常，WS 却一直 403，前端显示“网络不稳定，
 * 尝试重连中...”不消失。本脚本验证：
 * - 属主本人可握手（101）；
 * - 同组织成员可握手（101）；
 * - 其它组织成员被拒（404，不暴露任务存在性）。
 *
 * 用法: node scripts/check_ws_shared.mjs <baseUrl> <ownerToken> <memberToken> <outsiderToken> <taskId>
 * 输出: 单行 JSON；退出码 0 = 全部通过。
 */
const [, , baseUrlArg, ownerToken, memberToken, outsiderToken, taskId] = process.argv
if (!baseUrlArg || !ownerToken || !memberToken || !outsiderToken || !taskId) {
  console.error('usage: check_ws_shared.mjs <baseUrl> <ownerToken> <memberToken> <outsiderToken> <taskId>')
  process.exit(2)
}
const baseUrl = baseUrlArg.replace(/\/$/, '')
const wsBase = baseUrl.replace(/^http/, 'ws')

async function wsTicket(token) {
  const r = await fetch(`${baseUrl}/api/auth/ws-ticket`, {
    method: 'POST',
    headers: { Authorization: `Bearer ${token}` },
  })
  if (!r.ok) throw new Error(`ws-ticket HTTP ${r.status}`)
  return (await r.json()).ticket
}

/** 尝试建立 /ws/stream 连接：成功握手返回 { opened: true }，被拒返回 { opened: false, code }。 */
function tryStream(token) {
  return new Promise(async (resolve) => {
    let ticket
    try {
      ticket = await wsTicket(token)
    } catch (e) {
      resolve({ opened: false, error: String(e) })
      return
    }
    const ws = new WebSocket(`${wsBase}/ws/stream/${encodeURIComponent(taskId)}?ticket=${encodeURIComponent(ticket)}`)
    let done = false
    const finish = (v) => {
      if (done) return
      done = true
      try { ws.close() } catch { /* ignore */ }
      resolve(v)
    }
    ws.onopen = () => finish({ opened: true })
    ws.onerror = () => finish({ opened: false, code: 0 })
    ws.onclose = (e) => finish({ opened: false, code: e.code })
    setTimeout(() => finish({ opened: false, timeout: true }), 6000)
  })
}

const result = { ok: false, owner: null, member: null, outsider: null, errors: [] }

try {
  result.owner = await tryStream(ownerToken)
  result.member = await tryStream(memberToken)
  result.outsider = await tryStream(outsiderToken)
  const checks = {
    ownerCanOpen: result.owner.opened === true,
    memberCanOpen: result.member.opened === true,
    outsiderDenied: result.outsider.opened === false,
  }
  result.checks = checks
  result.ok = Object.values(checks).every(Boolean)
} catch (e) {
  result.errors.push(String(e && e.message ? e.message : e))
}

console.log(JSON.stringify(result))
process.exit(result.ok ? 0 : 1)
