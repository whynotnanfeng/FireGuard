/**
 * 检测框渲染循环（requestAnimationFrame）。
 *
 * 不依赖 WebSocket 触发，而是按视频当前物理进度主动去缓冲池里“捞”框，
 * 并把校准后的绝对时间对外广播，供右侧事件面板与进度条对齐。
 *
 * 这里只是把原来组件里的 renderLoop 原样搬出来，行为保持不变：
 * - 只匹配“过去或当前”的检测框，防止检测框残留；
 * - 卡顿态允许用最新一帧兜底，避免画面有框但事件面板空白；
 * - 检测数据超过 30s 未更新交给看门狗处理。
 */
import { type Ref } from 'vue'
import type { DetectionRecord } from '@/api/tasks'
import { diagLogger } from '@/utils/diagLogger'
import type { DetectionBufferEntry } from './useDetectionBuffer'

const CALIBRATION_HISTORY_MAX = 100
const CALIBRATION_OUTLIER_STD_THRESHOLD = 3

const CALIBRATION_EWMA_ALPHA = 0.1
const CALIBRATION_SYNC_WINDOW_MS = 8000
const CALIBRATION_CLAMP_MS = 15000
const CALIBRATION_MAX_RATE_MS = 200
const CALIBRATION_MIN_REASONABLE = -10000
const CALIBRATION_MAX_REASONABLE = 10000
const CALIBRATION_MIN_SAMPLES = 3
const CALIBRATION_RESET_COOLDOWN = 30000

const MAX_RECORDS_PER_SECOND = 30
const FORCE_RELEASE_THRESHOLD_MS = 5000
const LAST_VALID_RECORD_TIMEOUT_MS = 5000

/**
 * 叠框时间容差（毫秒）：当前播放位置的绝对时间与检测帧的绝对时间差
 * 在此窗口内才画，避免把上一帧/下一帧的框画到错误时刻。
 *
 * 前端读不到后端 env，这里写死合理默认；检测推送频率 15fps（66ms），
 * 容差 150ms 可覆盖 2 个检测周期，同时不会让人眼看出框与目标错位。
 */
export const DETECTION_OVERLAY_TOLERANCE_MS = 150
/** 超过该时长没有任何检测批次更新时清空残留框，防止画面静止后一直挂着旧框。 */
export const DETECTION_OVERLAY_STALE_MS = 1500

/**
 * 类别颜色与后端 `fg-media/src/annotate.rs::color_for` 保持一致：
 * 服务端烧框与前端叠框使用同一套颜色，切换观看方式时不会出现“颜色变了”。
 */
const CLASS_BOX_COLORS: Record<string, string> = {
  fire: '#ff3c00',
  smoke: '#505050',
  person: '#00a5ff',
  car: '#ff00ff',
}
const DEFAULT_BOX_COLOR = '#ffa500'

export function boxColorForLabel(label?: string): string {
  return CLASS_BOX_COLORS[(label ?? '').trim().toLowerCase()] ?? DEFAULT_BOX_COLOR
}

function withAlpha(hex: string, alpha: number): string {
  const value = hex.replace('#', '')
  const red = parseInt(value.slice(0, 2), 16)
  const green = parseInt(value.slice(2, 4), 16)
  const blue = parseInt(value.slice(4, 6), 16)
  return `rgba(${red}, ${green}, ${blue}, ${alpha})`
}

export interface OverlayBox {
  x: number
  y: number
  w: number
  h: number
  conf?: number
  label?: string
  track_id?: number | null
}

export interface ContainRect {
  x: number
  y: number
  width: number
  height: number
}

/**
 * `object-fit: contain` 下视频内容在容器内的实际绘制区域（含黑边偏移）。
 * 纯函数，便于单测/复用。
 */
export function computeContainRect(
  containerWidth: number,
  containerHeight: number,
  videoWidth: number,
  videoHeight: number,
): ContainRect {
  if (containerWidth <= 0 || containerHeight <= 0 || videoWidth <= 0 || videoHeight <= 0) {
    return { x: 0, y: 0, width: 0, height: 0 }
  }
  const scale = Math.min(containerWidth / videoWidth, containerHeight / videoHeight)
  const width = videoWidth * scale
  const height = videoHeight * scale
  return {
    x: (containerWidth - width) / 2,
    y: (containerHeight - height) / 2,
    width,
    height,
  }
}

/**
 * 在缓冲池中挑出与当前播放位置时间差最小、且落在容差内的检测帧。
 *
 * 空 `boxes` 的批次同样参与匹配：它代表“此刻确实没有目标”，应立即清框，
 * 不能被上一帧的框覆盖。
 */
export function pickOverlayRecord(
  buffer: DetectionBufferEntry[],
  videoAbsMs: number,
  toleranceMs: number,
): DetectionBufferEntry | null {
  let best: DetectionBufferEntry | null = null
  let bestDiff = Infinity
  for (const entry of buffer) {
    const ts = entry.timestamp_ms ?? entry.timestamp
    if (!Number.isFinite(ts)) continue
    const diff = Math.abs(videoAbsMs - ts)
    if (diff <= toleranceMs && diff < bestDiff) {
      bestDiff = diff
      best = entry
    }
  }
  return best
}

export interface DetectionRendererOptions {
  isActive: () => boolean
  getVideo: () => HTMLVideoElement | null
  playMode: Ref<'live' | 'history'>
  isVideoPaused: Ref<boolean>
  isUserSeeking: Ref<boolean>
  isVideoActuallyPlaying: Ref<boolean>
  isDetectionStale: Ref<boolean>
  isSwitching: () => boolean
  detectionBuffer: Ref<DetectionBufferEntry[]>
  lastValidRecord: Ref<{ timestamp: number; boxes: any[] } | null>
  records: Ref<DetectionRecord[]>
  pendingRecords: Ref<DetectionRecord[]>
  getVideoAbsTime: () => number
  getCachedBufferDelay: () => number
  getAbsTimeSource: () => string
  getLastDetectionMessageTime: () => number
  getTaskResolution: () => string
  /** 叠框用的 canvas（与视频同容器，绝对定位覆盖）。 */
  getCanvas: () => HTMLCanvasElement | null
  /** 检测框坐标系（采集管线分辨率）；null 时按视频原始分辨率处理。 */
  getDetectionFrameSize: () => { width: number; height: number } | null
  /** 是否需要前端叠框：仅实时原始流需要，历史/证据流已烧框。 */
  isOverlayEnabled: () => boolean
  onEmitAbsoluteTime: (time: number) => void
  onEvaluateStale: (lastDetectionMessageTime: number) => void
}

export function useDetectionRenderer(options: DetectionRendererOptions) {
  // 【前端自动校准】：微调播放器缓冲波动（EWMA + 异常值过滤）。
  // 仅参与检测框时间匹配与诊断，不改变播放位置。
  let timeCalibrationMs = 0
  let calibrationInitialized = false
  let calibrationSampleCount = 0
  let calibrationLastResetTime = 0
  const calibrationHistory: number[] = []

  let recordsReleasedThisSecond = 0
  let recordsReleaseSecondStart = 0
  let lastRecordsReleaseDiag = 0
  let lastEmittedAbsoluteTime = 0
  let lastValidRecordUpdateTime = 0
  let lastDriftLog = 0
  let lastRenderDiagLog = 0

  let hasFirstFrameRendered = false
  let rafId: number | null = null

  function isOutlier(sample: number): boolean {
    if (calibrationHistory.length < 10) return false
    const mean = calibrationHistory.reduce((a, b) => a + b, 0) / calibrationHistory.length
    const variance = calibrationHistory.reduce((sum, v) => sum + (v - mean) ** 2, 0) / calibrationHistory.length
    const std = Math.sqrt(variance)
    return Math.abs(sample - mean) > CALIBRATION_OUTLIER_STD_THRESHOLD * std
  }

  function addCalibrationSample(sample: number) {
    calibrationHistory.push(sample)
    if (calibrationHistory.length > CALIBRATION_HISTORY_MAX) calibrationHistory.shift()
  }

  function resetCalibration() {
    timeCalibrationMs = 0
    calibrationInitialized = false
    calibrationSampleCount = 0
  }

  function resetFirstFrame() {
    hasFirstFrameRendered = false
  }

  function resetEmittedAbsoluteTime() {
    lastEmittedAbsoluteTime = 0
  }

  // ── 第 2 层：前端叠框（观看原始流时使用） ──────────────────────────────
  // 历史/证据流是烧框视频，这里必须关闭，否则会叠出两套框。

  let overlayHasContent = false
  // 同一批检测框在多个视频帧上重复绘制没有意义（检测 15fps / 视频 10fps / rAF 60fps）。
  let lastOverlayKey = ''
  /**
   * 原始流播放位置与检测媒体时间的常量偏移（毫秒）。
   *
   * 原始 HLS 由独立 FFmpeg 录制，`video.currentTime` 从录制起点计时；
   * 检测 `media_pts_ms` 从采集会话起点计时。两者同一 PTS 速率、只差一个常量，
   * 因此用媒体时间匹配并在线估计该偏移，避免墙钟/HLS 延迟导致框逐渐漂移。
   */
  let overlayMediaOffsetMs: number | null = null

  function clearOverlay() {
    lastOverlayKey = ''
    const canvas = options.getCanvas()
    if (!canvas) {
      overlayHasContent = false
      return
    }
    const ctx = canvas.getContext('2d')
    if (!ctx) {
      overlayHasContent = false
      return
    }
    const dpr = window.devicePixelRatio || 1
    const width = Math.max(1, Math.round(canvas.clientWidth * dpr))
    const height = Math.max(1, Math.round(canvas.clientHeight * dpr))
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width
      canvas.height = height
    }
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0)
    ctx.clearRect(0, 0, width, height)
    overlayHasContent = false
  }

  function drawOverlay(boxes: OverlayBox[], video: HTMLVideoElement) {
    const canvas = options.getCanvas()
    if (!canvas) return
    const videoWidth = video.videoWidth
    const videoHeight = video.videoHeight
    if (!videoWidth || !videoHeight) return

    const cssWidth = Math.max(1, Math.round(canvas.clientWidth))
    const cssHeight = Math.max(1, Math.round(canvas.clientHeight))
    const dpr = window.devicePixelRatio || 1
    const backingWidth = Math.round(cssWidth * dpr)
    const backingHeight = Math.round(cssHeight * dpr)
    if (canvas.width !== backingWidth || canvas.height !== backingHeight) {
      // 设置尺寸会清空画布，必须紧跟一次完整重绘。
      canvas.width = backingWidth
      canvas.height = backingHeight
    }
    const ctx = canvas.getContext('2d')
    if (!ctx) return

    ctx.setTransform(dpr, 0, 0, dpr, 0, 0)
    ctx.clearRect(0, 0, cssWidth, cssHeight)

    const content = computeContainRect(cssWidth, cssHeight, videoWidth, videoHeight)
    if (content.width <= 0 || content.height <= 0) return

    // 框坐标来自采集管线分辨率，原始流（RTSP 常见 -c copy）分辨率可能不同，需换算。
    const frame = options.getDetectionFrameSize()
    const sourceWidth = frame && frame.width > 0 ? frame.width : videoWidth
    const sourceHeight = frame && frame.height > 0 ? frame.height : videoHeight
    const scaleX = content.width / sourceWidth
    const scaleY = content.height / sourceHeight
    const right = content.x + content.width
    const bottom = content.y + content.height

    ctx.lineWidth = 2
    ctx.font = '12px sans-serif'
    ctx.textBaseline = 'bottom'
    overlayHasContent = false

    for (const box of boxes) {
      if (!Number.isFinite(box.x) || !Number.isFinite(box.y)
        || !Number.isFinite(box.w) || !Number.isFinite(box.h)) continue
      const x = content.x + box.x * scaleX
      const y = content.y + box.y * scaleY
      const w = box.w * scaleX
      const h = box.h * scaleY
      // 视口外不画：只保留与画面区域有交集的框，减少无效绘制。
      if (x + w < content.x || y + h < content.y || x > right || y > bottom) continue

      const color = boxColorForLabel(box.label)
      ctx.strokeStyle = color
      ctx.strokeRect(x, y, w, h)

      const label = `#${box.track_id ?? '-'} ${box.label ?? ''} ${Math.round((box.conf ?? 0) * 100)}%`
      const textWidth = ctx.measureText(label).width
      const labelY = Math.max(content.y, y - 2)
      ctx.fillStyle = withAlpha(color, 0.85)
      ctx.fillRect(x, labelY - 14, textWidth + 6, 14)
      ctx.fillStyle = '#fff'
      ctx.fillText(label, x + 3, labelY - 2)
      overlayHasContent = true
    }
  }

  /**
   * 按媒体时钟把框贴到画面上。
   *
   * - 只画与当前播放位置绝对时间差在容差内的帧，避免框滞后/超前；
   * - 容差内没有匹配帧时保留上一帧（覆盖检测抖动/net jitter），
   *   超过 1.5s 没有任何检测更新则清空，防止长期错位；
   * - 暂停时画面冻结，不重绘（上一帧的框随画面一起定格）。
   */
  /** 用 `media_pts_ms` 匹配：首次用最新检测锚定偏移，之后按残差缓慢跟随。 */
  function pickOverlayRecordByMedia(
    buffer: DetectionBufferEntry[],
    videoMediaMs: number,
  ): DetectionBufferEntry | null {
    const candidates = buffer.filter((entry) => Number.isFinite(entry.media_pts_ms))
    if (candidates.length === 0) return null
    if (overlayMediaOffsetMs === null) {
      const latest = candidates[candidates.length - 1]
      overlayMediaOffsetMs = videoMediaMs - (latest.media_pts_ms as number)
    }
    let best: DetectionBufferEntry | null = null
    let bestDiff = Infinity
    for (const entry of candidates) {
      const diff = Math.abs(
        videoMediaMs - overlayMediaOffsetMs - (entry.media_pts_ms as number),
      )
      if (diff <= DETECTION_OVERLAY_TOLERANCE_MS && diff < bestDiff) {
        bestDiff = diff
        best = entry
      }
    }
    if (best && best.media_pts_ms != null) {
      const residual = videoMediaMs - best.media_pts_ms - overlayMediaOffsetMs
      overlayMediaOffsetMs += residual * 0.05
    }
    return best
  }

  function updateOverlay(videoAbsTime: number, isPaused: boolean) {
    if (!options.isOverlayEnabled()) {
      if (overlayHasContent) clearOverlay()
      return
    }
    if (isPaused && !options.isUserSeeking.value) return

    const video = options.getVideo()
    const hasMediaClock = options.detectionBuffer.value.some((entry) =>
      Number.isFinite(entry.media_pts_ms),
    )
    // 优先用媒体时间（同一 PTS 时间基）；缺失时才回退到墙钟绝对时间。
    const record = hasMediaClock && video
      ? pickOverlayRecordByMedia(
        options.detectionBuffer.value,
        video.currentTime * 1000,
      )
      : pickOverlayRecord(
        options.detectionBuffer.value,
        videoAbsTime,
        DETECTION_OVERLAY_TOLERANCE_MS,
      )
    if (record) {
      if (record.boxes.length > 0) {
        const key = String(record.timestamp_ms ?? record.timestamp)
        if (key === lastOverlayKey && overlayHasContent) return
        if (video) {
          drawOverlay(record.boxes as OverlayBox[], video)
          lastOverlayKey = key
        }
      } else if (overlayHasContent) {
        // 空批次代表“此刻无目标”，立即清框。
        clearOverlay()
        lastOverlayKey = ''
      }
      return
    }

    if (overlayHasContent && Date.now() - options.getLastDetectionMessageTime() > DETECTION_OVERLAY_STALE_MS) {
      clearOverlay()
    }
  }

  function resetOverlay() {
    overlayMediaOffsetMs = null
    clearOverlay()
  }

  function releasePendingRecords(effectiveTime: number, preferTimestampMs: boolean) {
    const now = Date.now()
    if (now - recordsReleaseSecondStart >= 1000) {
      recordsReleasedThisSecond = 0
      recordsReleaseSecondStart = now
    }
    let movedCount = 0
    const MAX_RECORDS_PER_FRAME = 10
    while (options.pendingRecords.value.length > 0 && movedCount < MAX_RECORDS_PER_FRAME && recordsReleasedThisSecond < MAX_RECORDS_PER_SECOND) {
      const first = options.pendingRecords.value[0]
      // 【双时间戳架构】：使用 timestamp_ms 进行五位一体同步
      const recordTime = preferTimestampMs
        ? (first.timestamp_ms || new Date(first.detected_at).getTime())
        : new Date(first.detected_at).getTime()
      if (recordTime <= effectiveTime || (effectiveTime - recordTime) > FORCE_RELEASE_THRESHOLD_MS) {
        const record = options.pendingRecords.value.shift()
        if (record) {
          options.records.value.unshift(record)
          movedCount++
          recordsReleasedThisSecond++
        }
      } else {
        break
      }
    }
    if (movedCount > 0 && options.records.value.length > 1000) {
      options.records.value = options.records.value.slice(0, 1000)
    }
    if (Date.now() - lastRecordsReleaseDiag > 5000) {
      diagLogger.log('DIAG-RECORDS-RELEASE', JSON.stringify({
        movedCount,
        pendingRemaining: options.pendingRecords.value.length,
        recordsTotal: options.records.value.length,
        effectiveTime: Math.round(effectiveTime),
        firstPendingTime: options.pendingRecords.value[0]
          ? new Date(options.pendingRecords.value[0].detected_at).getTime()
          : null,
      }))
      lastRecordsReleaseDiag = Date.now()
    }
  }

  function renderLoop() {
    if (!options.isActive()) {
      return
    }

    // 1. 优先获取最核心的物理绝对时间并对外广播，防止因 early return 漏发。
    const currentVideoAbsTime = options.getVideoAbsTime()
    const calibratedVideoTime = currentVideoAbsTime - timeCalibrationMs

    // 历史模式下引入 -2500ms 的反向时间对齐补偿，校正 AI 推理、网络传输及分片打包带来的物理时滞。
    // 实时模式下不补偿：HLS 本身已有 5-6 秒延迟，再补偿会让 effectiveTime 过度滞后于检测记录时间戳，
    // 使 pendingRecords 中的记录因 recordTime > effectiveCalibratedTime 而永远无法释放。
    const compensationMs = options.playMode.value === 'history' ? -2500 : 0
    const effectiveCalibratedTime = currentVideoAbsTime + compensationMs

    if (Math.abs(effectiveCalibratedTime - lastEmittedAbsoluteTime) >= 100) {
      options.onEmitAbsoluteTime(effectiveCalibratedTime)
      lastEmittedAbsoluteTime = effectiveCalibratedTime
    }

    const isPaused = options.isVideoPaused.value
    const shouldUpdateRecords = options.playMode.value === 'live' || !isPaused

    const video = options.getVideo()
    if (!video) {
      if (options.isActive()) rafId = requestAnimationFrame(renderLoop)
      return
    }

    if (options.isSwitching()) {
      rafId = requestAnimationFrame(renderLoop)
      return
    }

    if (!hasFirstFrameRendered) {
      if (video.readyState >= 3) {
        hasFirstFrameRendered = true
      } else {
        rafId = requestAnimationFrame(renderLoop)
        return
      }
    }

    const isLagging = !options.isVideoActuallyPlaying.value && !isPaused && !options.isSwitching()

    if (isLagging) {
      // lastValidRecord 超时清除机制，防止"幽灵检测框"。
      const nowMs = Date.now()
      if (options.lastValidRecord.value && (nowMs - lastValidRecordUpdateTime) > LAST_VALID_RECORD_TIMEOUT_MS) {
        diagLogger.log('DIAG-GHOST-BOX', JSON.stringify({
          event: 'timeout_clear',
          age: nowMs - lastValidRecordUpdateTime,
          boxesCount: options.lastValidRecord.value.boxes.length,
        }))
        options.lastValidRecord.value = null
      }

      if (options.lastValidRecord.value && options.lastValidRecord.value.boxes.length > 0) {
        // 内嵌方案：检测框由 AnnotatedHLSWriter 嵌入 HLS 视频流，前端不做 Canvas 绘制。
      } else if (options.detectionBuffer.value.length > 0 && options.playMode.value === 'live') {
        const lastBuf = options.detectionBuffer.value[options.detectionBuffer.value.length - 1]
        if (lastBuf && lastBuf.boxes.length > 0) {
          options.lastValidRecord.value = { timestamp: lastBuf.timestamp, boxes: lastBuf.boxes }
          lastValidRecordUpdateTime = nowMs
        }
      }

      if (shouldUpdateRecords && options.pendingRecords.value.length > 0) {
        releasePendingRecords(effectiveCalibratedTime, false)
      }
      rafId = requestAnimationFrame(renderLoop)
      return
    }

    if (shouldUpdateRecords && options.pendingRecords.value.length > 0) {
      releasePendingRecords(effectiveCalibratedTime, true)
    }

    // 人为暂停时定格；若正在拖拽进度条（currentTime 变动）则强制重绘以保证流畅跟手。
    const lastRenderedTime = (window as any)._lastRenderedTime || 0
    if (isPaused && !options.isUserSeeking.value && Math.abs(video.currentTime - lastRenderedTime) < 0.05) {
      rafId = requestAnimationFrame(renderLoop)
      return
    }
    (window as any)._lastRenderedTime = video.currentTime

    if (options.detectionBuffer.value.length > 0) {
      let bestCalibSample = 0
      let bestCalibAbsDiff = Infinity
      for (const record of options.detectionBuffer.value) {
        const recordTimestamp = record.timestamp_ms || record.timestamp
        const signed = currentVideoAbsTime - recordTimestamp
        if (Math.abs(signed) <= CALIBRATION_CLAMP_MS) {
          if (Math.abs(signed) < bestCalibAbsDiff) {
            bestCalibAbsDiff = Math.abs(signed)
            bestCalibSample = signed
          }
        }
      }
      if (bestCalibAbsDiff < Infinity) {
        // 【NTP 式动态校准】：异常值过滤
        if (isOutlier(bestCalibSample)) {
          if (calibrationSampleCount % 50 === 0) {
            diagLogger.log('DIAG-CALIB', JSON.stringify({
              event: 'outlier_filtered',
              sample: Math.round(bestCalibSample),
              historySize: calibrationHistory.length,
            }))
          }
        } else {
          addCalibrationSample(bestCalibSample)

          if (!calibrationInitialized) {
            calibrationSampleCount++
            timeCalibrationMs = CALIBRATION_EWMA_ALPHA * bestCalibSample + (1 - CALIBRATION_EWMA_ALPHA) * timeCalibrationMs
            if (calibrationSampleCount >= CALIBRATION_MIN_SAMPLES) {
              timeCalibrationMs = Math.max(CALIBRATION_MIN_REASONABLE, Math.min(CALIBRATION_MAX_REASONABLE, timeCalibrationMs))
              calibrationInitialized = true
              diagLogger.log('DIAG-CALIB', JSON.stringify({
                event: 'initialized',
                calibMs: Math.round(timeCalibrationMs),
                samples: calibrationSampleCount,
              }))
            }
          } else {
            const now = Date.now()
            const timeSinceReset = now - calibrationLastResetTime
            const rate = Math.abs(bestCalibSample - timeCalibrationMs)
            if (timeSinceReset > CALIBRATION_RESET_COOLDOWN && rate > CALIBRATION_MAX_RATE_MS) {
              calibrationSampleCount = 0
              calibrationLastResetTime = now
              calibrationInitialized = false
              diagLogger.log('DIAG-CALIB', JSON.stringify({
                event: 'reset',
                reason: 'large_drift',
                rate: Math.round(rate),
                timeSinceReset,
              }))
            } else {
              const rawNew = CALIBRATION_EWMA_ALPHA * bestCalibSample + (1 - CALIBRATION_EWMA_ALPHA) * timeCalibrationMs
              timeCalibrationMs = Math.max(CALIBRATION_MIN_REASONABLE, Math.min(CALIBRATION_MAX_REASONABLE, rawNew))
            }
          }
        }
      }
    }

    let closestRecord: { timestamp: number; boxes: any[]; timestamp_ms?: number } | null = null
    let minDiff = Infinity

    for (const record of options.detectionBuffer.value) {
      const recordTimestamp = record.timestamp_ms || record.timestamp
      // 只匹配过去或当前的检测框，防止检测框残留。
      const timeDiff = calibratedVideoTime - recordTimestamp
      if (timeDiff >= 0 && timeDiff < CALIBRATION_SYNC_WINDOW_MS && timeDiff < minDiff) {
        minDiff = timeDiff
        closestRecord = record
      }
    }

    if (!closestRecord && options.detectionBuffer.value.length > 0 && options.playMode.value === 'live') {
      const lastRecord = options.detectionBuffer.value[options.detectionBuffer.value.length - 1]
      const timeSinceLastDetectionMs = Date.now() - options.getLastDetectionMessageTime()
      if (timeSinceLastDetectionMs < 5000 && lastRecord) {
        closestRecord = lastRecord
        diagLogger.log('DIAG-LASTRESORT', JSON.stringify({
          event: 'using_newest_detection',
          bufferSize: options.detectionBuffer.value.length,
          lastTs: lastRecord.timestamp,
          calibMs: Math.round(timeCalibrationMs),
          videoAbs: Math.round(currentVideoAbsTime),
          calibrated: calibrationInitialized,
        }))
      }
    }

    options.onEvaluateStale(options.getLastDetectionMessageTime())

    // 缓冲池有数据但没对上时间时记录漂移量（每 3 秒一次）。
    if (!closestRecord && options.detectionBuffer.value.length > 0) {
      if (!lastDriftLog || Date.now() - lastDriftLog > 3000) {
        const first = options.detectionBuffer.value[0]
        const last = options.detectionBuffer.value[options.detectionBuffer.value.length - 1]
        const drift = currentVideoAbsTime - first.timestamp
        const driftLast = currentVideoAbsTime - last.timestamp
        const calibratedDrift = (currentVideoAbsTime - timeCalibrationMs) - last.timestamp
        diagLogger.log('DIAG-DRIFT', JSON.stringify({
          driftFirstMs: Math.round(drift),
          driftLastMs: Math.round(driftLast),
          calibratedDriftLastMs: Math.round(calibratedDrift),
          bufferSize: options.detectionBuffer.value.length,
          videoAbs: currentVideoAbsTime,
          dataFirstAbs: first.timestamp,
          dataLastAbs: last.timestamp,
          calibrationMs: Math.round(timeCalibrationMs),
          cachedBufferDelayMs: Math.round(options.getCachedBufferDelay()),
          calibrated: calibrationInitialized,
        }))
        lastDriftLog = Date.now()
      }
    }

    if (Date.now() - lastRenderDiagLog > 5000) {
      const bufferTsRange = options.detectionBuffer.value.length > 0
        ? `[${options.detectionBuffer.value[0].timestamp}..${options.detectionBuffer.value[options.detectionBuffer.value.length - 1].timestamp}]`
        : '[]'
      diagLogger.log('DIAG-RENDER', JSON.stringify({
        hasClosest: !!closestRecord,
        boxesCount: closestRecord?.boxes.length ?? 0,
        minDiff: closestRecord ? Math.round(minDiff) : null,
        bufferSize: options.detectionBuffer.value.length,
        bufferTsRange,
        playMode: options.playMode.value,
        isPaused: options.isVideoPaused.value,
        calibrated: calibrationInitialized,
        calibMs: Math.round(timeCalibrationMs),
        cachedBufferDelayMs: Math.round(options.getCachedBufferDelay()),
        videoTime: video.currentTime.toFixed(2),
        videoAbs: Math.round(currentVideoAbsTime),
        effectiveTime: Math.round(calibrationInitialized ? currentVideoAbsTime - timeCalibrationMs : currentVideoAbsTime - (options.getCachedBufferDelay() > 0 ? options.getCachedBufferDelay() : 3000)),
        pendingRecords: options.pendingRecords.value.length,
        recordsCount: options.records.value.length,
        stale: options.isDetectionStale.value,
        timeSinceLastDetection: Math.round(Date.now() - options.getLastDetectionMessageTime()),
        videoResolution: `${video.videoWidth}x${video.videoHeight}`,
        taskResolution: options.getTaskResolution(),
        absTimeSource: options.getAbsTimeSource(),
      }))
      lastRenderDiagLog = Date.now()
    }

    if (closestRecord && closestRecord.boxes.length > 0) {
      options.lastValidRecord.value = { timestamp: closestRecord.timestamp, boxes: closestRecord.boxes }
      lastValidRecordUpdateTime = Date.now()
    } else if (closestRecord && closestRecord.boxes.length === 0) {
      options.lastValidRecord.value = null
    }

    // 前端叠框：与上面的记录释放共用同一个 rAF，不额外新增定时器。
    updateOverlay(calibratedVideoTime, isPaused)

    // 保持高达 60FPS 的丝滑渲染循环
    rafId = requestAnimationFrame(renderLoop)
  }

  function start() {
    if (rafId !== null) return
    renderLoop()
  }

  function stop() {
    if (rafId !== null) {
      cancelAnimationFrame(rafId)
      rafId = null
    }
  }

  function isRunning(): boolean {
    return rafId !== null
  }

  return {
    start,
    stop,
    isRunning,
    resetCalibration,
    resetFirstFrame,
    resetEmittedAbsoluteTime,
    resetOverlay,
  }
}
