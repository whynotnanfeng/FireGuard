/**
 * 历史录像信息加载：播放列表时长、会话映射与首帧绝对时间。
 *
 * 组件只关心"何时刷新"，请求取消、错误分类与调试埋点集中在这里。
 *
 * 两条约束：
 * - 汇总必须**按通道**取：RGB 与 IR 是两条独立播放列表，时长与会话映射各不相同，
 *   用 RGB 的汇总去驱动 IR 的进度条必然对不上。
 * - 播放列表时长写入 `frozenDuration`（历史时间轴右端的唯一来源），
 *   不再覆盖墙钟累计的 `totalDuration`——那会把"已录制时长"和"可播范围"混为一谈。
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
  /** 当前通道的播放列表名（annotated / ir_annotated …）。 */
  getChannel: () => string
  playMode: Ref<'live' | 'history'>
  /** 历史模式可播时长（播放列表实际时长）。 */
  frozenDuration: Ref<number>
  firstSessionStartTime: Ref<number | null>
  sessionStartTime: Ref<number>
  sessionMap: Ref<SessionMapEntry[]>
  records: Ref<DetectionRecord[]>
  onDebug: (eventType: string, details?: Record<string, unknown>) => void
}

export function useHistoryLoader(options: HistoryLoaderOptions) {
  const loadingHistory = ref(false)
  let historyController: AbortController | null = null
  let requestSeq = 0

  async function loadHistory() {
    // 不做"加载中就跳过"：换通道/扩展快照时必须拿到最新汇总，
    // 跳过会让进度条继续用上一条通道的时长。改为中止旧请求 + 序号判过期。
    if (historyController) historyController.abort()
    const controller = new AbortController()
    historyController = controller
    const seq = ++requestSeq
    loadingHistory.value = true

    const taskId = options.getTaskId()
    const channel = options.getChannel()
    try {
      const res = await tasksApi.getHistoryVideos(taskId, {
        signal: controller.signal,
        channel,
      })
      if (seq !== requestSeq) return

      const totalDurationFromServer = Number(res.total_duration || 0)
      // 必须无条件覆盖：换通道/空通道时若保留上一条流的时长与锚点，
      // 进度条右端和检测框时间都会串通道（“切换模态后时间对不上”）。
      options.frozenDuration.value = totalDurationFromServer > 0 ? totalDurationFromServer : 0

      if (res.first_session_start_time) {
        options.firstSessionStartTime.value = new Date(res.first_session_start_time).getTime()
        options.sessionStartTime.value = options.firstSessionStartTime.value
      } else {
        options.firstSessionStartTime.value = null
        options.sessionStartTime.value = 0
      }

      options.sessionMap.value = (res.session_map as SessionMapEntry[] | undefined) ?? []

      if (options.playMode.value !== 'history' && options.records.value.length === 0) {
        try {
          const recordsRes = await tasksApi.getDetectionRecords(taskId, { limit: 1000 })
          if (seq !== requestSeq) return
          options.records.value = recordsRes.records || []
        } catch (e) {
          logger.warn('api', 'Detection records failed to load', { taskId, error: String(e) })
        }
      }
      options.onDebug('LOAD_HISTORY_SUCCESS', {
        total: res.total,
        duration: totalDurationFromServer,
        channel,
      })
    } catch (e: unknown) {
      if (axios.isCancel(e) || (e instanceof Error && (e.name === 'AbortError' || e.message === 'canceled'))) {
        return
      }
      const message = e instanceof Error ? e.message : String(e)
      logger.error('api', 'History failed to load', { taskId, channel, error: message })
      options.onDebug('LOAD_HISTORY_ERROR', { error: message, channel })
    } finally {
      if (seq === requestSeq) loadingHistory.value = false
    }
  }

  return { loadHistory, loadingHistory }
}
