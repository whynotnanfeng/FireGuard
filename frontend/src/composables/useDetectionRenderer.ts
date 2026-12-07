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

  return { start, stop, isRunning, resetCalibration, resetFirstFrame, resetEmittedAbsoluteTime }
}
