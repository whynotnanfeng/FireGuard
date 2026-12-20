#!/usr/bin/env node
/**
 * 低延迟观看通道（/ws/live/{taskId}）协议与延迟检查。
 *
 * 用法: node scripts/check_live_ws.mjs <baseUrl> <taskId> <token> [channel] [durationMs]
 * 输出: 单行 JSON（ok / fragments / latency 等），退出码 0 = 通过。
 *
 * 校验协议：
 * - 首条二进制是 init 段（ftyp + moov）
 * - 之后每片先收到文本 meta（media_ms / abs_ms），紧接着二进制分片以 moof 开头且包含 mdat
 * - 媒体时间连续推进（与墙钟时长偏差在合理范围），分片延迟（接收时刻 - 采集绝对时间）处于低延迟范围
 */
const [, , baseUrlArg, taskId, token, channelArg = 'rgb', durationArg = '6500'] = process.argv
if (!baseUrlArg || !taskId || !token) {
  console.error('usage: check_live_ws.mjs <baseUrl> <taskId> <token> [channel] [durationMs]')
  process.exit(2)
}
const baseUrl = baseUrlArg.replace(/\/$/, '')
const durationMs = Number(durationArg)
const wsBase = baseUrl.replace(/^http/, 'ws')

const result = {
  ok: false,
  channel: channelArg,
  taskId,
  initBytes: 0,
  initHasFtyp: false,
  initHasMoov: false,
  metas: 0,
  fragments: 0,
  badFragments: 0,
  latenciesMs: [],
  mediaFirstMs: null,
  mediaLastMs: null,
  wallFirstMs: null,
  wallLastMs: null,
  errors: [],
}

function hasAscii(bytes, text) {
  const needle = Array.from(text).map((c) => c.charCodeAt(0))
  outer: for (let i = 0; i + needle.length <= bytes.length; i++) {
    for (let j = 0; j < needle.length; j++) {
      if (bytes[i + j] !== needle[j]) continue outer
    }
    return true
  }
  return false
}

async function main() {
  const ticketResp = await fetch(`${baseUrl}/api/auth/ws-ticket`, {
    method: 'POST',
    headers: { Authorization: `Bearer ${token}` },
  })
  if (!ticketResp.ok) throw new Error(`ws-ticket HTTP ${ticketResp.status}`)
  const { ticket } = await ticketResp.json()
  const url = `${wsBase}/ws/live/${encodeURIComponent(taskId)}?ticket=${encodeURIComponent(ticket)}&channel=${encodeURIComponent(channelArg)}`
  const ws = new WebSocket(url)
  ws.binaryType = 'arraybuffer'
  let initSeen = false
  let pendingMeta = null
  // 直播阶段（过滤掉接入瞬间缓存的 1 片快照）的媒体/墙钟跨度，用于验证节奏一致。
  const liveMedia = []
  const liveWall = []
  let firstMetaLatency = null

  await new Promise((resolve) => {
    let finished = false
    const finish = () => {
      if (finished) return
      finished = true
      try { ws.close() } catch { /* ignore */ }
      resolve()
    }
    const timer = setTimeout(finish, durationMs)
    ws.onopen = () => { /* wait messages */ }
    ws.onerror = () => {
      result.errors.push('websocket error')
      clearTimeout(timer)
      finish()
    }
    ws.onclose = () => {
      clearTimeout(timer)
      finish()
    }
    ws.onmessage = (event) => {
      if (typeof event.data === 'string') {
        try {
          const msg = JSON.parse(event.data)
          if (msg.type === 'meta' && typeof msg.media_ms === 'number' && typeof msg.abs_ms === 'number') {
            const writtenWall = typeof msg.written_wall_ms === 'number' ? msg.written_wall_ms : msg.abs_ms
            result.metas++
            pendingMeta = msg
            if (result.mediaFirstMs === null) {
              result.mediaFirstMs = msg.media_ms
              result.wallFirstMs = Date.now()
            }
            result.mediaLastMs = msg.media_ms
            result.wallLastMs = Date.now()
            const nowForLive = Date.now()
            if (firstMetaLatency === null) firstMetaLatency = nowForLive - writtenWall
            // 只把“实时产生”的元数据计入连续性/延迟统计（缓存快照的写入墙钟较旧）。
            if (nowForLive - writtenWall < 2500) {
              liveMedia.push(msg.media_ms)
              liveWall.push(nowForLive)
            }
          }
        } catch { /* ignore */ }
        return
      }
      const buf = event.data
      const bytes = new Uint8Array(buf)
      if (!initSeen) {
        initSeen = true
        result.initBytes = bytes.length
        result.initHasFtyp = hasAscii(bytes, 'ftyp')
        result.initHasMoov = hasAscii(bytes, 'moov')
        return
      }
      result.fragments++
      const isMoof = bytes.length >= 8 && hasAscii(bytes.subarray(0, 8), 'moof')
      const hasMdat = hasAscii(bytes, 'mdat')
      if (!isMoof || !hasMdat) result.badFragments++
      if (pendingMeta) {
        // 端到端延迟 = 收到分片的墙钟 - 分片首帧写入编码器的墙钟（含 GOP 成片窗口 + 编码 + WS 传输）。
        const writtenWall = typeof pendingMeta.written_wall_ms === 'number'
          ? pendingMeta.written_wall_ms : pendingMeta.abs_ms
        const latency = Date.now() - writtenWall
        // 只统计实时分片的延迟（缓存快照天然较旧，单独由 joinNearLive 约束）
        if (latency >= -50 && latency < 2500) result.latenciesMs.push(latency)
        pendingMeta = null
      }
    }
  })

  result.fragmentsOk = result.fragments - result.badFragments
  const sorted = [...result.latenciesMs].sort((a, b) => a - b)
  if (sorted.length > 0) {
    result.latencyP50Ms = sorted[Math.floor(sorted.length / 2)]
    result.latencyAvgMs = Math.round(sorted.reduce((a, b) => a + b, 0) / sorted.length)
    result.latencyMaxMs = sorted[sorted.length - 1]
  }
  result.mediaSpanMs = liveMedia.length >= 2 ? liveMedia[liveMedia.length - 1] - liveMedia[0] : 0
  result.wallSpanMs = liveWall.length >= 2 ? liveWall[liveWall.length - 1] - liveWall[0] : 0
  result.liveMetas = liveMedia.length
  result.firstMetaLatencyMs = firstMetaLatency

  const checks = {
    init: result.initHasFtyp && result.initHasMoov && result.initBytes > 100,
    fragments: result.fragmentsOk >= 2,
    fragmentsAllValid: result.badFragments === 0,
    metasMatch: result.metas >= result.fragments,
    // 新观众接入时缓存快照也必须接近直播边缘（不能一回放就是几秒前）。
    joinNearLive: typeof firstMetaLatency === 'number' && firstMetaLatency <= 2500,
    lowLatency: typeof result.latencyP50Ms === 'number' && result.latencyP50Ms <= 1500,
    mediaContinuous: result.mediaSpanMs > 0 && Math.abs(result.mediaSpanMs - result.wallSpanMs) <= 1500,
  }
  result.checks = checks
  result.ok = Object.values(checks).every(Boolean)
  console.log(JSON.stringify(result))
  process.exit(result.ok ? 0 : 1)
}

main().catch((err) => {
  result.errors.push(String(err && err.message ? err.message : err))
  console.log(JSON.stringify(result))
  process.exit(1)
})
