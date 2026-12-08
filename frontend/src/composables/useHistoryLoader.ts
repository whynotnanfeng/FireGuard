/**
 * 历史录像信息加载：时长、会话映射与首帧绝对时间。
 *
 * 组件只关心“何时刷新”，请求取消、错误分类与调试埋点集中在这里。
 */
import { ref, type Ref } from 'vue'
import axios from 'axios'
import { tasksApi, type DetectionRecord } from '@/api/tasks'
import { logger } from '@/utils/logger'

export interface SessionMapEntry {
  index: number
  start_offset_sec: number
  start_abs_time_ms: number
}

export interface HistoryLoaderOptions {
  getTaskId: () => string
  playMode: Ref<'live' | 'history'>
  totalDuration: Ref<number>
  firstSessionStartTime: Ref<number | null>
  sessionStartTime: Ref<number>
  sessionMap: Ref<SessionMapEntry[]>
  records: Ref<DetectionRecord[]>
  onDebug: (eventType: string, details?: Record<string, unknown>) => void
}

export function useHistoryLoader(options: HistoryLoaderOptions) {
  const loadingHistory = ref(false)
  let historyController: AbortController | null = null

  async function loadHistory() {
    if (loadingHistory.value) return
    if (historyController) historyController.abort()
    historyController = new AbortController()
    loadingHistory.value = true

    const taskId = options.getTaskId()
    try {
      const res = await tasksApi.getHistoryVideos(taskId, { signal: historyController.signal })
      const totalDurationFromServer = Number(res.total_duration || 0)
      if (options.playMode.value === 'history' && totalDurationFromServer > 0) {
        // 历史模式使用服务端汇总时长；不再依赖 segments[0]（那只是单个分片）。
        options.totalDuration.value = totalDurationFromServer
      }

      if (res.first_session_start_time) {
        options.firstSessionStartTime.value = new Date(res.first_session_start_time).getTime()
        options.sessionStartTime.value = options.firstSessionStartTime.value
      }

      if (res.session_map && res.session_map.length > 0) {
        options.sessionMap.value = res.session_map as SessionMapEntry[]
      }

      if (options.playMode.value !== 'history' && options.records.value.length === 0) {
        try {
          const recordsRes = await tasksApi.getDetectionRecords(taskId, { limit: 1000 })
          options.records.value = recordsRes.records || []
        } catch (e) {
          logger.warn('api', 'Detection records failed to load', { taskId, error: String(e) })
        }
      }
      options.onDebug('LOAD_HISTORY_SUCCESS', { total: res.total, duration: totalDurationFromServer })
    } catch (e: unknown) {
      if (axios.isCancel(e) || (e instanceof Error && (e.name === 'AbortError' || e.message === 'canceled'))) {
        return
      }
      const message = e instanceof Error ? e.message : String(e)
      logger.error('api', 'History failed to load', { taskId, error: message })
      options.onDebug('LOAD_HISTORY_ERROR', { error: message })
    } finally {
      loadingHistory.value = false
    }
  }

  return { loadHistory, loadingHistory }
}
