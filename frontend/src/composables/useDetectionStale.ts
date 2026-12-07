/**
 * 检测数据过期看门狗。
 *
 * 实时模式下超过 30s 没有收到检测消息就提示“检测恢复中”，
 * 并在 20s 后尝试恢复。后端对 `restart_detection` 只打日志，
 * 这里改为：WS 断开则重连，WS 仍开着则刷新一次记录。
 */
import { ref } from 'vue'
import { logger } from '@/utils/logger'
import { diagLogger } from '@/utils/diagLogger'

const STALE_RECONNECT_THRESHOLD_MS = 20000
const STALE_DETECTION_MS = 30000

export interface DetectionStaleOptions {
  getPlayMode: () => 'live' | 'history'
  isWsOpen: () => boolean
  getWsReadyState: () => number | undefined
  reconnect: () => void
  refreshRecords: () => Promise<void>
}

export function useDetectionStale(options: DetectionStaleOptions) {
  const isDetectionStale = ref(false)
  let reconnectTimer: number | null = null
  let lastStaleLog = 0
  let lastTimeSinceDetection = 0

  function cancel() {
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer)
      reconnectTimer = null
    }
  }

  function reset() {
    isDetectionStale.value = false
    cancel()
  }

  function scheduleReconnect() {
    if (options.getPlayMode() === 'history') return
    if (reconnectTimer !== null) return
    reconnectTimer = window.setTimeout(async () => {
      if (!isDetectionStale.value) {
        reconnectTimer = null
        return
      }
      diagLogger.log('DIAG-STALE', JSON.stringify({
        event: 'reconnect_attempt',
        wsState: options.getWsReadyState(),
        timeSinceLastDetectionMs: Math.round(lastTimeSinceDetection),
      }))
      logger.info('system', 'Detection data stale, attempting recovery...')
      try {
        if (!options.isWsOpen()) {
          logger.info('system', 'WebSocket not open, reconnecting...')
          options.reconnect()
        } else {
          await options.refreshRecords()
          logger.info('system', 'WebSocket still open, refreshing records')
        }
      } finally {
        reconnectTimer = null
      }
    }, STALE_RECONNECT_THRESHOLD_MS)
  }

  /** 每帧调用：根据最近一条检测消息的时间维护过期标志。 */
  function evaluate(lastDetectionMessageTime: number) {
    if (options.getPlayMode() === 'history') {
      reset()
      return
    }
    const timeSinceLastDetection = Date.now() - lastDetectionMessageTime
    lastTimeSinceDetection = timeSinceLastDetection
    if (timeSinceLastDetection > STALE_DETECTION_MS) {
      if (!isDetectionStale.value && Date.now() - lastStaleLog > 5000) {
        isDetectionStale.value = true
        lastStaleLog = Date.now()
        diagLogger.log('DIAG-STALE', JSON.stringify({
          event: 'stale_triggered',
          timeSinceLastDetectionMs: timeSinceLastDetection,
          lastDetectionMsgTime: new Date(lastDetectionMessageTime).toISOString(),
          currentTime: new Date().toISOString(),
          wsReadyState: options.getWsReadyState(),
        }))
        scheduleReconnect()
      }
    } else {
      if (isDetectionStale.value) {
        logger.info('system', `Detection recovered after ${timeSinceLastDetection}ms stale`)
        diagLogger.log('DIAG-STALE', JSON.stringify({ event: 'stale_recovered', timeSinceLastDetectionMs: timeSinceLastDetection }))
      }
      isDetectionStale.value = false
      cancel()
    }
  }

  return { isDetectionStale, evaluate, reset, cancel }
}
