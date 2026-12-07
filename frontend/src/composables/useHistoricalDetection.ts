/**
 * 历史检测数据加载：把历史分片区间内的检测框并入缓冲池。
 *
 * 播放器只负责“何时拉”（进入历史、拖拽、滑动窗口），
 * 区间换算、去重与排序集中在这里，避免这些细节继续膨胀组件。
 */
import { type Ref } from 'vue'
import { tasksApi, type DetectionRecord } from '@/api/tasks'
import { logger } from '@/utils/logger'
import type { DetectionBufferEntry } from './useDetectionBuffer'

export interface HistoricalDetectionOptions {
  getTaskId: () => string
  detectionBuffer: Ref<DetectionBufferEntry[]>
  offsetToAbsTime: (offsetSec: number) => number
  prune: () => void
  onDebug: (eventType: string, details?: Record<string, unknown>) => void
}

export function useHistoricalDetection(options: HistoricalDetectionOptions) {
  // 历史滑动窗口边界标记：当前已加载到的绝对时间（epoch ms）。
  let historyLastFetchTime = 0

  function getLastFetchTime(): number {
    return historyLastFetchTime
  }

  async function fetchHistoricalRecords(startSec: number, endSec: number) {
    const taskId = options.getTaskId()
    if (!taskId) return
    try {
      // 根据绝对起始时间，将相对秒数转换为绝对时间戳。
      const absStart = options.offsetToAbsTime(startSec)
      const absEnd = options.offsetToAbsTime(endSec)

      const res = await tasksApi.getDetectionRecords(taskId, {
        start_time: new Date(absStart).toISOString(),
        end_time: new Date(absEnd).toISOString(),
        limit: 5000,
      })

      const historicalData = (res.records || []).map((rec: DetectionRecord) => ({
        timestamp: new Date(rec.detected_at).getTime(),
        timestamp_ms: new Date(rec.detected_at).getTime(),
        boxes: rec.box ? [{
          x: rec.box[0],
          y: rec.box[1],
          w: rec.box[2] - rec.box[0],
          h: rec.box[3] - rec.box[1],
          conf: rec.confidence,
          label: rec.class_name,
        }] : [],
        is_history: true,
      }))

      // 合并到缓冲池，去重（基于 timestamp）。
      const existingTimestamps = new Set(options.detectionBuffer.value.map(d => d.timestamp))
      const newData = historicalData.filter((d: { timestamp: number }) => !existingTimestamps.has(d.timestamp))
      options.detectionBuffer.value.push(...newData)
      options.prune()

      options.onDebug('FETCH_HISTORY_RECORDS', { count: newData.length, range: [startSec, endSec] })
    } catch (e) {
      logger.warn('api', 'History records failed to fetch', { taskId, error: String(e) })
    }
  }

  async function loadHistoricalBoxes(startMs: number, endMs: number) {
    const taskId = options.getTaskId()
    if (!taskId) return
    try {
      const res = await tasksApi.getDetections(taskId, {
        start_time: startMs,
        end_time: endMs,
      })

      if (res && res.length > 0) {
        // 合并并去重（基于 timestamp），保证时间轴单调。
        const existingTs = new Set(options.detectionBuffer.value.map(d => d.timestamp))
        const newData = res
          .filter((d) => !existingTs.has(d.timestamp))
          .map((d) => ({
            ...d,
            timestamp_ms: (d as { timestamp_ms?: number }).timestamp_ms || d.timestamp,
          }))
        options.detectionBuffer.value = [...options.detectionBuffer.value, ...newData].sort((a, b) => a.timestamp - b.timestamp)
      }
      historyLastFetchTime = Math.max(historyLastFetchTime, endMs)
      options.onDebug('LOAD_HISTORICAL_BOXES', { count: res?.length, range: [startMs, endMs] })
    } catch (e) {
      logger.error('api', 'Failed to load historical boxes', { taskId, error: String(e) })
    }
  }

  return { loadHistoricalBoxes, fetchHistoricalRecords, getLastFetchTime }
}
