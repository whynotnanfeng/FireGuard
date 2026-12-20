/**
 * 播放器热启动：挂载时的任务快照、实时/历史分支与首帧数据预载。
 *
 * 组件只负责挂载/卸载生命周期，快照判定的细节集中在这里，
 * 避免 VideoPlayer 继续膨胀。
 */
import { type Ref } from 'vue'
import { tasksApi, type DetectionRecord, type Task } from '@/api/tasks'
import { logger } from '@/utils/logger'
import { t } from '@/i18n/zh-CN'
import type { DetectionBufferEntry } from './useDetectionBuffer'
import type { StreamState } from './usePlayerSocket'

interface CachedDetectionItem {
  frame_width?: number
  frame_height?: number
  boxes?: unknown[]
  timestamp?: number
  timestamp_ms?: number
  media_pts_ms?: number
}

interface CachedDetectionMessage {
  type?: string
  batch?: CachedDetectionItem[]
  payload?: CachedDetectionItem
}

export interface PlayerBootstrapOptions {
  getTaskId: () => string
  taskStore: { tasks: Task[] }
  setActive: (value: boolean) => void
  startPoller: () => void
  records: Ref<DetectionRecord[]>
  detectionBuffer: Ref<DetectionBufferEntry[]>
  detectionFrameSize: Ref<{ width: number; height: number } | null>
  streamState: Ref<StreamState>
  errorMsg: Ref<string>
  playMode: Ref<'live' | 'history'>
  frozenDuration: Ref<number>
  totalDuration: Ref<number>
  firstSessionStartTime: Ref<number | null>
  sessionStartTime: Ref<number>
  getClockOffset: () => number
  setClockOffset: (value: number) => void
  startRunningSecondsCounter: (seconds: number) => void
  isRunningSeconds: () => boolean
  armUnifiedReadyTimeout: () => void
  initHls: (seekToSeconds?: number, overrideUrl?: string) => void
  /** 记录后端声明的观看通道类型（raw 需要前端叠框，annotated 画面已烧框）。 */
  setWatchMode: (mode: 'raw' | 'annotated') => void
  connect: () => void
  loadHistory: () => Promise<void>
  loadHistoricalBoxes: (startMs: number, endMs: number) => Promise<void> | void
  refreshDetectionEvents: () => void
  setSkipPlayModeWatchInit: (value: boolean) => void
  startRenderer: () => void
  sendDebugLog: (eventType: string, details?: Record<string, unknown>) => void
}

export function usePlayerBootstrap(options: PlayerBootstrapOptions) {
  async function run() {
    const taskId = options.getTaskId()
    try {
      // 任务详情与快照并行请求：串行等待会让播放器在首帧前多顿一个 RTT。
      const [task, snapshot] = await Promise.all([
        tasksApi.get(taskId),
        tasksApi.getSnapshot(taskId),
      ])

      // 1. 任务详情（配置信息与状态同步）
      void task

      // 2. 快照 (Hot Start)
      if (snapshot) {
        if (snapshot.task) {
          const idx = options.taskStore.tasks.findIndex(item => item.id === taskId)
          if (idx >= 0) {
            options.taskStore.tasks[idx] = { ...options.taskStore.tasks[idx], ...snapshot.task }
          }
        }
        const taskStatus = snapshot.task?.status
        const lastStatus = snapshot.last_status
        const hlsReady = snapshot.hls_ready || false
        const hasHistory = snapshot.has_history || false

        // 核心原则：taskStatus=running 时永远走实时模式；仅非 running 状态才考虑历史回放。
        const isTaskRunning = taskStatus === 'running' || taskStatus === 'initializing'
        const isTerminalStatus = ['pending', 'failed', 'exception'].includes(taskStatus ?? '')

        if (isTaskRunning) {
          // ===== 实时模式（任务运行中）=====
          options.records.value = snapshot.recent_records || []

          if (snapshot.server_time) {
            options.setClockOffset(snapshot.server_time - Date.now())
          }

          const taskData = snapshot.task
          const baseSeconds = taskData?.cumulative_running_seconds || 0
          const sessionStart = taskData?.session_start_time
          if (sessionStart) {
            const sessionStartMs = new Date(sessionStart).getTime()
            options.sessionStartTime.value = sessionStartMs
            options.firstSessionStartTime.value = sessionStartMs
            const currentRunningSeconds = baseSeconds + (Date.now() - sessionStartMs) / 1000
            options.startRunningSecondsCounter(currentRunningSeconds)
          } else {
            options.startRunningSecondsCounter(baseSeconds)
          }

          if (hlsReady) {
            // HLS 就绪：加载实时检测框
            if (snapshot.recent_detections?.length > 0) {
              const allBoxes: DetectionBufferEntry[] = []
              const cutoffTime = Date.now() + options.getClockOffset() - 30000
              ;(snapshot.recent_detections as CachedDetectionMessage[]).forEach((msg) => {
                if (msg.type === 'detection') {
                  const batch = msg.batch || (msg.payload ? [msg.payload] : [])
                  batch.forEach((item) => {
                    if (item?.frame_width && item?.frame_height) {
                      options.detectionFrameSize.value = {
                        width: item.frame_width,
                        height: item.frame_height,
                      }
                    }
                    if (item && item.boxes && item.timestamp && item.timestamp > cutoffTime) {
                      allBoxes.push({
                        timestamp: item.timestamp,
                        timestamp_ms: item.timestamp_ms || Math.round(item.timestamp * 1000),
                        media_pts_ms: item.media_pts_ms,
                        boxes: item.boxes,
                        is_history: false,
                      })
                    }
                  })
                }
              })
              options.detectionBuffer.value = allBoxes
              logger.info(
                'system',
                `Hot start: Pre-loaded ${options.detectionBuffer.value.length} detection frames from ${snapshot.recent_detections.length} cached messages`,
              )
            }

            const hasDetectionData = options.detectionBuffer.value.length > 0

            // 观看通道由后端决定：默认烧框流；只有显式声明 raw 才走原始流 + 前端叠框。
            if (lastStatus?.type === 'running' && lastStatus.hls_url) {
              const watchMode = lastStatus.watch_mode
                ?? (lastStatus.hls_url?.includes('annotated') ? 'annotated' : 'raw')
              options.setWatchMode(watchMode)
            }
            if (lastStatus?.server_time) {
              options.setClockOffset(lastStatus.server_time - Date.now())
            }
            if (hasDetectionData) {
              options.streamState.value = 'running'
            } else {
              options.streamState.value = 'model_loading'
              options.armUnifiedReadyTimeout()
            }
            // 任务已在运行：不等 WebSocket 的 running 推送，直接请求实时流（少一次
            // 票据 + 握手往返，首帧明显更快）；WS 仍会并行建立用于检测框与状态推送。
            // 使用前端统一的短窗口实时地址，避免直接加载后端下发的归档播放列表。
            options.initHls()
          } else {
            // HLS 未就绪（初始化中/模型加载中）：等待 WebSocket 推送 running 状态
            options.streamState.value = taskStatus === 'initializing' ? 'connecting' : 'model_loading'
          }
        } else if (isTerminalStatus && hasHistory) {
          // ===== 历史回放模式（任务已终止且有历史数据）=====
          options.setSkipPlayModeWatchInit(true)
          options.playMode.value = 'history'
          options.streamState.value = 'loading'

          options.records.value = snapshot.recent_records || []

          await options.loadHistory()

          // loadHistory() 可能无 segments，此时用 snapshot 中的时间信息作为 fallback。
          const startMs = options.firstSessionStartTime.value
            || (snapshot.task?.session_start_time ? new Date(snapshot.task.session_start_time).getTime() : null)
            || (Date.now() - (snapshot.task?.cumulative_running_seconds || 0) * 1000)
          const endMs = Date.now()
          await options.loadHistoricalBoxes(startMs, endMs)

          // 历史模式也需要加载检测事件（右侧面板）
          options.refreshDetectionEvents()

          if (options.totalDuration.value > 0 || options.frozenDuration.value > 0) {
            options.initHls()
          } else {
            options.streamState.value = 'exception'
            options.errorMsg.value = t('player.error.historyUnavailable')
          }
        } else if (isTerminalStatus) {
          // ===== 任务已终止但无历史数据 =====
          options.records.value = snapshot.recent_records || []
          options.detectionBuffer.value = []
          options.streamState.value = 'exception'
          options.errorMsg.value = t('player.error.taskEndedNoHistory')
        } else {
          // ===== 其他未知状态 =====
          options.records.value = snapshot.recent_records || []
          options.detectionBuffer.value = []
          options.streamState.value = 'exception'
          options.errorMsg.value = t('player.error.noVideoData')
        }
      }

      // 3. 仅在任务运行中（含 initializing，否则收不到随后的 running 推送）且非历史模式时建立 WebSocket 连接
      const runningOrStarting = snapshot?.task?.status === 'running' || snapshot?.task?.status === 'initializing'
      if (runningOrStarting && options.playMode.value !== 'history') {
        options.connect()
        // fallback — 确保 totalDuration 计数器在 WebSocket 连接后启动
        if (!options.isRunningSeconds()) {
          const taskData = snapshot.task
          const baseSeconds = taskData?.cumulative_running_seconds || 0
          const sessionStart = taskData?.session_start_time
          if (sessionStart) {
            const sessionStartMs = new Date(sessionStart).getTime()
            options.startRunningSecondsCounter(baseSeconds + (Date.now() - sessionStartMs) / 1000)
          } else {
            options.startRunningSecondsCounter(baseSeconds)
          }
        }
      }

      // 有检测数据但渲染循环未启动时立即启动，防止视频缓冲期间检测框不显示。
      if (options.detectionBuffer.value.length > 0) {
        options.startRenderer()
      }
    } catch (e) {
      logger.error('system', 'Failed to perform Hot Start', { error: String(e) })
      // 回退：尝试直接连接
      if (options.playMode.value !== 'history') {
        options.connect()
      }
    }
  }

  return { run }
}
