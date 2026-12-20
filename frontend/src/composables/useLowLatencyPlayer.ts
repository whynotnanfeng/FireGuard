/**
 * 低延迟实时观看（fMP4 over WebSocket + MSE）。
 *
 * 服务端把**干净帧**（未烧框）编成 0.5 秒 GOP 的 fMP4 分片，经 `/ws/live/{taskId}`
 * 推送：先发 init 段（ftyp+moov），之后每片先发 meta（媒体时间 → 采集绝对时间）再发
 * `moof+mdat`。前端用 MediaSource 播放，画面位置由 `video.currentTime` 按 meta 映射回
 * 采集绝对时间，叠加层沿用现有检测缓冲池按绝对时间捞框。
 *
 * HLS 不再承担直播观看：失败/不支持 MSE 时由 `onFallback` 通知组件回退 HLS 直播窗口；
 * 历史回放始终走 HLS 点播快照。
 */
import { ref } from 'vue'
import { authApi } from '@/api/auth'
import { logger } from '@/utils/logger'

export type LlState = 'idle' | 'connecting' | 'playing' | 'fallback'

export interface LowLatencyOptions {
  getTaskId: () => string
  /** 实时 WS 基地址（如 `ws://host/ws/stream`），会派生出 `/ws/live/{taskId}`。 */
  getWsUrl: () => string
  getVideo: () => HTMLVideoElement | null
  isActive: () => boolean
  getChannel: () => 'rgb' | 'ir'
  /** 首帧可播放（画面真正开始动）。 */
  onFirstFrame: () => void
  /** 需要回退 HLS 直播窗口（WS 断开 / MSE 失败 / 超时无分片）。 */
  onFallback: (reason: string) => void
}

/** 目标直播延迟（秒）：在缓冲末端前保留一点余量，避免频繁卡顿。 */
const TARGET_LATENCY_SEC = 0.35
/** 缓冲超过该值触发清理旧数据，避免长时间观看内存增长。 */
const MAX_BUFFER_SEC = 8
/** 超过该延迟直接跳到直播边缘。 */
const RESYNC_LATENCY_SEC = 1.6
/** 连接后等待 init 段的超时（毫秒）。 */
const INIT_TIMEOUT_MS = 5000

let mediaSourceSupported: boolean | null = null

/** 当前浏览器是否具备 MSE H.264 播放能力（结果缓存）。 */
export function mseSupported(): boolean {
  if (mediaSourceSupported !== null) return mediaSourceSupported
  mediaSourceSupported =
    typeof window !== 'undefined'
    && typeof window.MediaSource !== 'undefined'
    && typeof window.MediaSource.isTypeSupported === 'function'
  return mediaSourceSupported
}

/** 从 fMP4 init 段里的 `avcC` 盒解析 `avc1.PPCCLL` 编解码串，供 `addSourceBuffer` 使用。 */
export function codecFromInitSegment(init: ArrayBuffer): string | null {
  const bytes = new Uint8Array(init)
  const needle = [0x61, 0x76, 0x63, 0x43] // 'avcC'
  for (let i = 0; i + 8 <= bytes.length; i++) {
    if (bytes[i] === needle[0] && bytes[i + 1] === needle[1]
      && bytes[i + 2] === needle[2] && bytes[i + 3] === needle[3]) {
      const profile = bytes[i + 5]
      const compat = bytes[i + 6]
      const level = bytes[i + 7]
      const hex = (v: number) => v.toString(16).padStart(2, '0').toUpperCase()
      return `avc1.${hex(profile)}${hex(compat)}${hex(level)}`
    }
  }
  return null
}

export function useLowLatencyPlayer(options: LowLatencyOptions) {
  const state = ref<LlState>('idle')
  /** 当前激活的通道；用于调用方判断是否需要重启。 */
  let currentChannel: 'rgb' | 'ir' = 'rgb'
  let ws: WebSocket | null = null
  let mediaSource: MediaSource | null = null
  let sourceBuffer: SourceBuffer | null = null
  let objectUrl = ''
  let initSegment: ArrayBuffer | null = null
  let appendQueue: ArrayBuffer[] = []
  let metas: Array<{ mediaMs: number; absMs: number }> = []
  let sessionSeq = 0
  let latencyTimer: number | null = null
  let initTimer: number | null = null
  let fallbackFired = false
  let firstFrameFired = false
  let targetLatencySec = TARGET_LATENCY_SEC
  let lastFragmentAt = 0
  let lastSeekAt = 0

  function clearTimers() {
    if (latencyTimer !== null) {
      clearInterval(latencyTimer)
      latencyTimer = null
    }
    if (initTimer !== null) {
      clearTimeout(initTimer)
      initTimer = null
    }
  }

  function resetMedia() {
    const video = options.getVideo()
    appendQueue = []
    metas = []
    initSegment = null
    try {
      if (sourceBuffer) {
        if (mediaSource && mediaSource.readyState === 'open') {
          // 已附着时不必主动 removeSourceBuffer，整体释放更稳。
        }
      }
    } catch {
      /* ignore */
    }
    sourceBuffer = null
    mediaSource = null
    if (video) {
      try {
        video.pause()
        video.removeAttribute('src')
        video.load()
      } catch {
        /* ignore */
      }
    }
    if (objectUrl) {
      try {
        URL.revokeObjectURL(objectUrl)
      } catch {
        /* ignore */
      }
      objectUrl = ''
    }
  }

  function closeSocket() {
    if (ws) {
      ws.onopen = null
      ws.onmessage = null
      ws.onerror = null
      ws.onclose = null
      try {
        ws.close()
      } catch {
        /* ignore */
      }
      ws = null
    }
  }

  /** 停止低延迟播放并清理 MSE/WS（切换历史、换任务、卸载时调用）。幂等。 */
  function stop() {
    sessionSeq++
    const wasActive = state.value !== 'idle'
    clearTimers()
    closeSocket()
    resetMedia()
    state.value = 'idle'
    if (wasActive) {
      firstFrameFired = false
      fallbackFired = false
    }
  }

  function triggerFallback(reason: string) {
    if (fallbackFired) return
    fallbackFired = true
    logger.warn('stream', 'Low-latency live fallback to HLS', {
      taskId: options.getTaskId(),
      channel: currentChannel,
      reason,
    })
    const seq = sessionSeq
    stop()
    if (seq === sessionSeq && options.isActive()) {
      options.onFallback(reason)
    }
  }

  function isSupported(): boolean {
    if (!mseSupported()) return false
    const ms = window.MediaSource
    // 只要支持任意 H.264 编码串即可（具体 avc1.PPCCLL 在拿到 init 段后精确判断）。
    return ms.isTypeSupported('video/mp4; codecs="avc1.42E01E"')
      || ms.isTypeSupported('video/mp4; codecs="avc1.4D401F"')
      || ms.isTypeSupported('video/mp4; codecs="avc1.64001F"')
  }

  /** 把媒体时间（毫秒，MSE 时间轴）按 meta 映射回采集绝对时间（epoch ms）。 */
  function mapMediaToAbs(mediaMs: number): number | null {
    if (metas.length === 0) return null
    // metas 按到达顺序递增；二分找最后一个 mediaMs <= 目标 的映射点。
    let lo = 0
    let hi = metas.length - 1
    let best = -1
    while (lo <= hi) {
      const mid = (lo + hi) >> 1
      if (metas[mid].mediaMs <= mediaMs) {
        best = mid
        lo = mid + 1
      } else {
        hi = mid - 1
      }
    }
    if (best >= 0) {
      const m = metas[best]
      return m.absMs + (mediaMs - m.mediaMs)
    }
    const first = metas[0]
    return first.absMs - (first.mediaMs - mediaMs)
  }

  /** 当前画面对应的采集绝对时间（供叠框/事件同步）；没有映射时返回 0。 */
  function getDisplayedAbsMs(): number {
    const video = options.getVideo()
    if (!video || !Number.isFinite(video.currentTime)) return 0
    return mapMediaToAbs(video.currentTime * 1000) ?? 0
  }

  function pumpAppend(seq: number) {
    if (seq !== sessionSeq) return
    if (!sourceBuffer || sourceBuffer.updating) return
    if (appendQueue.length === 0) return
    const next = appendQueue.shift() as ArrayBuffer
    try {
      sourceBuffer.appendBuffer(next)
    } catch (err) {
      logger.error('stream', 'Low-latency appendBuffer failed', { error: String(err) })
      triggerFallback('appendBuffer failed')
    }
  }

  function computeTargetLatency(): number {
    // 目标延迟取“缓冲末端往前 0.35s”，足够让渲染平滑又保持低延迟。
    return targetLatencySec
  }

  function jumpToLiveEdge(force = false) {
    const video = options.getVideo()
    if (!video || video.buffered.length === 0) return
    const end = video.buffered.end(video.buffered.length - 1)
    const target = Math.max(0, end - computeTargetLatency())
    const drift = end - video.currentTime
    const now = Date.now()
    if (force || drift > RESYNC_LATENCY_SEC || video.currentTime < video.buffered.start(0)) {
      if (force || now - lastSeekAt > 1500) {
        lastSeekAt = now
        try {
          video.currentTime = target
        } catch {
          /* ignore */
        }
        video.playbackRate = 1
      }
    } else if (drift > TARGET_LATENCY_SEC + 0.4) {
      video.playbackRate = 1.08
    } else if (drift < TARGET_LATENCY_SEC + 0.1) {
      video.playbackRate = 1
    }
  }

  function onFirstPlayable(seq: number) {
    if (seq !== sessionSeq || firstFrameFired) return
    firstFrameFired = true
    state.value = 'playing'
    jumpToLiveEdge(true)
    const video = options.getVideo()
    if (video) {
      video.play().catch(() => {
        /* 自动播放可能被拦截：保留静音自动播放策略，用户点击后继续 */
      })
    }
    options.onFirstFrame()
  }

  function setupMediaSource(seq: number) {
    const video = options.getVideo()
    const init = initSegment
    if (!video || !init) return
    const codec = codecFromInitSegment(init)
    const mime = codec ? `video/mp4; codecs="${codec}"` : 'video/mp4; codecs="avc1.42E01E"'
    if (codec && !window.MediaSource.isTypeSupported(mime)) {
      triggerFallback(`codec unsupported: ${codec}`)
      return
    }
    const ms = new MediaSource()
    mediaSource = ms
    objectUrl = URL.createObjectURL(ms)
    ms.addEventListener('sourceopen', () => {
      if (seq !== sessionSeq || mediaSource !== ms) return
      try {
        const sb = ms.addSourceBuffer(mime)
        sourceBuffer = sb
        sb.mode = 'segments'
        sb.addEventListener('updateend', () => {
          if (seq !== sessionSeq || !sourceBuffer) return
          // 播放推进后清理过旧缓冲，避免长看内存膨胀。
          const bufferVideo = options.getVideo()
          if (bufferVideo && sb.buffered.length > 0) {
            const start = sb.buffered.start(0)
            const end = sb.buffered.end(sb.buffered.length - 1)
            if (end - start > MAX_BUFFER_SEC && bufferVideo.currentTime > start + 2) {
              try {
                sb.remove(0, bufferVideo.currentTime - 1)
              } catch {
                /* ignore */
              }
            }
          }
          pumpAppend(seq)
          const v = options.getVideo()
          if (v && sb.buffered.length > 0 && v.readyState >= 2) {
            onFirstPlayable(seq)
          }
        })
        sb.addEventListener('error', () => {
          if (seq === sessionSeq) triggerFallback('sourcebuffer error')
        })
        try {
          sb.appendBuffer(init)
        } catch (err) {
          triggerFallback(`append init failed: ${String(err)}`)
        }
      } catch (err) {
        triggerFallback(`addSourceBuffer failed: ${String(err)}`)
      }
    })
    // 部分浏览器（Chrome/Edge）在 src 赋值后才会开始加载 MediaSource。
    video.src = objectUrl
    video.muted = true
    video.addEventListener('loadedmetadata', () => {
      if (seq !== sessionSeq) return
      onFirstPlayable(seq)
    })
  }

  async function start(channel?: 'rgb' | 'ir'): Promise<void> {
    const taskId = options.getTaskId()
    if (!taskId || !options.isActive()) return
    const targetChannel = channel ?? options.getChannel()
    if (!isSupported()) {
      options.onFallback('MSE/H.264 unsupported')
      return
    }
    // 已在同一通道播放/连接中：幂等返回，避免重复握手打断画面。
    if (state.value !== 'idle' && state.value !== 'fallback' && currentChannel === targetChannel) {
      const v = options.getVideo()
      if (v && v.src) return
    }
    stop()
    fallbackFired = false
    firstFrameFired = false
    const seq = ++sessionSeq
    currentChannel = targetChannel
    state.value = 'connecting'
    lastFragmentAt = Date.now()

    let ticket = ''
    try {
      ticket = (await authApi.wsTicket()).ticket
    } catch {
      triggerFallback('ws ticket failed')
      return
    }
    if (seq !== sessionSeq || !options.isActive()) return

    const base = options.getWsUrl().replace(/\/stream\/?$/, '/live')
    const url = `${base}/${encodeURIComponent(taskId)}?ticket=${encodeURIComponent(ticket)}&channel=${targetChannel}`
    ws = new WebSocket(url)
    ws.binaryType = 'arraybuffer'

    initTimer = window.setTimeout(() => {
      if (seq === sessionSeq && !firstFrameFired) {
        triggerFallback('init timeout')
      }
    }, INIT_TIMEOUT_MS)

    ws.onmessage = (event) => {
      if (seq !== sessionSeq || !options.isActive()) return
      if (typeof event.data === 'string') {
        try {
          const meta = JSON.parse(event.data) as { type?: string; media_ms?: number; abs_ms?: number }
          if (meta.type === 'meta' && typeof meta.media_ms === 'number' && typeof meta.abs_ms === 'number') {
            metas.push({ mediaMs: meta.media_ms, absMs: meta.abs_ms })
            if (metas.length > 240) metas.splice(0, metas.length - 240)
          }
        } catch {
          /* 忽略非 JSON 文本 */
        }
        return
      }
      const data = event.data as ArrayBuffer
      lastFragmentAt = Date.now()
      if (!initSegment) {
        if (initTimer !== null) {
          clearTimeout(initTimer)
          initTimer = null
        }
        initSegment = data
        setupMediaSource(seq)
        return
      }
      appendQueue.push(data)
      // 队列过长（标签页后台/解码卡顿）只保留最新的几片，防止越积越慢。
      if (appendQueue.length > 40) appendQueue.splice(0, appendQueue.length - 40)
      pumpAppend(seq)
    }
    ws.onerror = () => {
      if (seq === sessionSeq) triggerFallback('ws error')
    }
    ws.onclose = () => {
      if (seq === sessionSeq && options.isActive()) triggerFallback('ws closed')
    }

    // 定时纠偏：保持贴住直播边缘，同时检测长时间无分片（编码器挂了）。
    latencyTimer = window.setInterval(() => {
      if (seq !== sessionSeq || !options.isActive()) return
      if (state.value === 'connecting' && Date.now() - lastFragmentAt > 8000) {
        triggerFallback('no fragment for 8s')
        return
      }
      if (state.value !== 'playing') return
      if (Date.now() - lastFragmentAt > 6000) {
        triggerFallback('stream stalled')
        return
      }
      const video = options.getVideo()
      if (!video || video.paused) return
      jumpToLiveEdge(false)
    }, 400)
  }

  return { state, start, stop, isSupported, getDisplayedAbsMs }
}

export type LowLatencyPlayer = ReturnType<typeof useLowLatencyPlayer>
