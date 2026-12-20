/**
 * 播放器 WebSocket：状态推送、检测批次与重连。
 *
 * 组件只负责渲染与 HLS；票据获取、断线重连、消息分类与状态机的
 * 细节集中在这里，避免 VideoPlayer 继续膨胀。
 */
import { ref, type Ref } from 'vue'
import type Hls from 'hls.js'
import { message } from 'ant-design-vue'
import { authApi } from '@/api/auth'
import { tasksApi, type Task, type DetectionRecord } from '@/api/tasks'
import { terminatingTasks } from '@/api/request'
import { logger } from '@/utils/logger'
import { diagLogger } from '@/utils/diagLogger'
import { t } from '@/i18n/zh-CN'
import type { DetectionBufferEntry } from './useDetectionBuffer'

export type StreamState =
  | 'connecting'
  | 'retry'
  | 'loading'
  | 'model_loading'
  | 'running'
  | 'exception'
  | 'recovering'
  | 'paused_end'
  | 'buffering'

interface DetectionPayload {
  timestamp: number
  timestamp_ms?: number
  /** 会话内媒体时间（毫秒）：原始流叠框按它匹配，避免墙钟/HLS 延迟造成漂移。 */
  media_pts_ms?: number
  wall_clock?: number
  boxes?: unknown[]
  frame_width?: number
  frame_height?: number
  is_history?: boolean
}

interface WsMessage {
  type?: string
  status?: string
  message?: string
  server_time?: number
  server_time_ms?: number
  video_pts_ms?: number
  cumulative_running_seconds?: number
  session_start_time?: string
  hls_url?: string
  annotated_hls_url?: string
  /** 观看通道类型：raw = 前端叠框；annotated = 画面已烧框。 */
  watch_mode?: 'raw' | 'annotated'
  attempt?: number
  max?: number
  records?: DetectionRecord[]
  record?: DetectionRecord
  batch?: DetectionPayload[]
  payload?: DetectionPayload | DetectionRecord
}

export interface PlayerSocketOptions {
  getTaskId: () => string
  getWsUrl: () => string
  isActive: () => boolean
  setActive: (value: boolean) => void
  streamState: Ref<StreamState>
  errorMsg: Ref<string>
  retryAttempt: Ref<number>
  retryMax: Ref<number>
  eventsPollingEnabled: Ref<boolean>
  playMode: Ref<'live' | 'history'>
  detectionBuffer: Ref<DetectionBufferEntry[]>
  pendingRecords: Ref<DetectionRecord[]>
  detectionFrameSize: Ref<{ width: number; height: number } | null>
  records: Ref<DetectionRecord[]>
  currentTask: Ref<Task | undefined>
  lastConfirmedPlayingTime: Ref<number>
  getClockOffset: () => number
  setClockOffset: (value: number) => void
  getLastDetectionMessageTime: () => number
  setLastDetectionMessageTime: (value: number) => void
  isRunningSeconds: () => boolean
  startRunningSecondsCounter: (seconds: number) => void
  freezeRecordingClock: () => void
  stopEventsPolling: () => void
  refreshDetectionEvents: () => void
  pruneDetectionBuffer: () => void
  initHls: (seekToSeconds?: number, overrideUrl?: string) => void
  /** 记录后端声明的观看通道类型（raw 需要前端叠框，annotated 画面已烧框）。 */
  setWatchMode: (mode: 'raw' | 'annotated') => void
  getHls: () => Hls | null
  getVideo: () => HTMLVideoElement | null
  seekToLiveAndPlay: () => void
  onClose: () => void
  onStatusChange: (status: string) => void
  /**
   * 任务被重新执行（停止后再次「执行」/续存）：页面此时可能还停在停止瞬间的
   * 历史或暂停画面，需要由组件统一清状态并重新加载实时流。
   */
  onResumeToLive: () => void
}

export function usePlayerSocket(options: PlayerSocketOptions) {
  let ws: WebSocket | null = null
  let connectionTimeout: number | null = null
  const wsReconnectCount = ref(0)
  const WS_MAX_RECONNECT = 5
  let lastRecoveredTime = 0
  const RECOVERED_DEBOUNCE_MS = 3000
  let diagWsLogCounter = 0
  let pendingUnifiedReadyTimeout: number | null = null

  function getWs(): WebSocket | null {
    return ws
  }

  function isOpen(): boolean {
    return !!ws && ws.readyState === WebSocket.OPEN
  }

  function waitForFirstDetection(timeoutId: number) {
    if (pendingUnifiedReadyTimeout !== null) {
      clearTimeout(pendingUnifiedReadyTimeout)
    }
    pendingUnifiedReadyTimeout = timeoutId
  }

  /** 热启动路径：检测数据未到时最多等 30s，到点仍无数据也进入 running。 */
  function armUnifiedReadyTimeout() {
    const timeoutId = window.setTimeout(() => {
      if (options.streamState.value === 'model_loading') {
        options.streamState.value = 'running'
      }
      pendingUnifiedReadyTimeout = null
    }, 30000)
    waitForFirstDetection(timeoutId)
  }

  function checkUnifiedReady() {    if (pendingUnifiedReadyTimeout !== null && options.detectionBuffer.value.length > 0) {
      clearTimeout(pendingUnifiedReadyTimeout)
      pendingUnifiedReadyTimeout = null
      if (
        options.streamState.value === 'loading' ||
        options.streamState.value === 'model_loading' ||
        options.streamState.value === 'connecting'
      ) {
        options.streamState.value = 'running'
        options.errorMsg.value = ''
        logger.info('stream', 'Transitioning to running state from connecting/loading (Unified Ready)', {
          taskId: options.getTaskId(),
        })
        options.lastConfirmedPlayingTime.value = Date.now()
        const liveSyncPos = options.getHls()?.liveSyncPosition
        const video = options.getVideo()
        if (liveSyncPos && video) {
          const diff = liveSyncPos - video.currentTime
          if (diff > 3) {
            options.seekToLiveAndPlay()
          }
        }
        logger.info('system', 'Unified ready: detection data arrived, switching to running')
      }
    }
  }

  function handleMessage(event: MessageEvent) {
    if (connectionTimeout !== null) clearTimeout(connectionTimeout)
    if (!options.isActive()) {
      ;(event.currentTarget as WebSocket | null)?.close()
      return
    }

    try {
      const data = JSON.parse(event.data) as WsMessage
      if (data.type !== 'heartbeat' && data.type !== 'detection') {
        logger.debug('websocket', `Received message type: ${data.type}`, {
          taskId: options.getTaskId(),
          dataType: data.type,
        })
      }

      switch (data.type) {
        case 'time_sync':
          if (data.server_time_ms && data.video_pts_ms) {
            const t1 = Date.now()
            const serverTime = data.server_time_ms
            const videoPts = data.video_pts_ms

            // 计算时钟偏移（简化版 NTP 算法）
            const newOffset = serverTime - t1

            // 使用指数移动平均平滑偏移量
            const prevOffset = options.getClockOffset()
            const offset = Math.round(prevOffset * 0.9 + newOffset * 0.1)
            options.setClockOffset(offset)

            if (Math.abs(offset - prevOffset) > 10) {
              diagLogger.log('DIAG-TIME-SYNC', JSON.stringify({
                serverTime,
                clientTime: t1,
                videoPts,
                rawOffset: newOffset,
                smoothedOffset: offset,
                drift: Math.abs(offset - prevOffset),
              }))
            }
          }
          break
        case 'connecting':
        case 'rtsp_connecting':
          options.streamState.value = 'connecting'
          if (data.message) options.errorMsg.value = data.message
          break
        case 'loading':
          options.streamState.value = 'loading'
          if (data.message) options.errorMsg.value = data.message
          break
        case 'model_loading':
          if (Date.now() - lastRecoveredTime < RECOVERED_DEBOUNCE_MS) {
            break
          }
          options.streamState.value = 'model_loading'
          if (data.message) options.errorMsg.value = data.message
          break
        case 'retry':
          options.streamState.value = 'retry'
          options.retryAttempt.value = data.attempt || 0
          options.retryMax.value = data.max || 5
          break
        case 'recovered':
          lastRecoveredTime = Date.now()
          options.streamState.value = 'recovering'
          break
        case 'running':
          // 任务从 stopped/pending 重新进入 running（续存）：播放器此时停在 stopped 对应的
          // paused_end 状态，必须切回实时，而不是继续停在停止瞬间的旧画面上。
          // 注意不能仅凭 playMode==='history' 判断：用户主动拖进度条回看历史时 WS 重连
          // 也会收到 running 推送，那种情况不应把用户拽回实时。
          if (options.streamState.value === 'paused_end') {
            options.onResumeToLive()
            return
          }
          if (data.server_time) {
            options.setClockOffset(data.server_time - Date.now())
          }
          options.errorMsg.value = ''
          if (!options.isRunningSeconds()) {
            const baseSeconds =
              data.cumulative_running_seconds ?? options.currentTask.value?.cumulative_running_seconds ?? 0
            const sessionStart = data.session_start_time ?? options.currentTask.value?.session_start_time
            if (sessionStart) {
              const sessionStartMs = new Date(sessionStart).getTime()
              const currentRunningSeconds = baseSeconds + (Date.now() - sessionStartMs) / 1000
              options.startRunningSecondsCounter(currentRunningSeconds)
            } else {
              options.startRunningSecondsCounter(baseSeconds)
            }
          }
          // 观看通道由后端决定：默认烧框流（画面与框同源同帧）；
          // 只有后端明确声明 raw（显式开启原始录制）才走原始流 + 前端叠框。
          const watchMode = data.watch_mode
            ?? (data.hls_url?.includes('annotated') ? 'annotated' : 'raw')
          options.setWatchMode(watchMode)
          // 统一走 `/live-stream` 短窗口地址：后端下发的归档 m3u8 可能包含数万条分片，
          // 直播模式下每秒重载会拖死前端。通道选择由前端 liveStreamUrl() 决定。
          if (!options.getHls()) {
            options.initHls()
          }
          if (options.detectionBuffer.value.length > 0) {
            options.streamState.value = 'running'
          } else {
            options.streamState.value = 'model_loading'
            const unifiedReadyTimeout = window.setTimeout(() => {
              if (options.streamState.value === 'model_loading') {
                options.streamState.value = 'running'
              }
              pendingUnifiedReadyTimeout = null
            }, 30000)
            waitForFirstDetection(unifiedReadyTimeout)
          }
          break
        case 'error':
          options.streamState.value = 'exception'
          options.errorMsg.value = data.message || t('player.error.unknownVideoError')
          break
        case 'snapshot':
          if (data.records) options.records.value = data.records
          break
        case 'record_event': {
          diagLogger.log('DIAG-RE', JSON.stringify({
            event: 'received',
            count: (data.records || []).length,
            playMode: options.playMode.value,
            recordsLen: options.records.value.length,
            pendingLen: options.pendingRecords.value.length,
          }))
          const newRecords = data.records || (data.record ? [data.record] : [])
          if (newRecords.length > 0) {
            // 【双时间戳架构】：为每条记录添加 timestamp_ms 用于五位一体同步
            const sorted = [...newRecords].sort((a, b) => {
              const tsA = a.timestamp_ms || new Date(a.detected_at).getTime()
              const tsB = b.timestamp_ms || new Date(b.detected_at).getTime()
              return tsA - tsB
            })
            // 无论 live 还是 history，统一将记录写入待释放队列进行绝对时间戳物理同步
            sorted.forEach((record) => {
              if (!record.timestamp_ms) {
                record.timestamp_ms = new Date(record.detected_at).getTime()
              }
              options.pendingRecords.value.push(record)
            })
            if (options.pendingRecords.value.length > 2000) {
              options.pendingRecords.value.splice(0, options.pendingRecords.value.length - 2000)
            }
            diagLogger.log('DIAG-RE', JSON.stringify({
              event: 'pushed_to_pending',
              newLen: options.pendingRecords.value.length,
            }))
          }
          break
        }
        case 'detection': {
          const items = data.batch || (data.payload ? [data.payload as DetectionPayload] : [])
          options.setLastDetectionMessageTime(Date.now())
          // 每批都带帧尺寸：原始流分辨率与采集管线不一致时用它换算框坐标。
          const sized = items.find((item) => item?.frame_width && item?.frame_height)
          if (sized?.frame_width && sized?.frame_height) {
            options.detectionFrameSize.value = {
              width: sized.frame_width,
              height: sized.frame_height,
            }
          }

          if (options.playMode.value === 'history') {
            // 历史模式下实时检测数据也进入 detectionBuffer（标记为 history），避免 buffer 清空后无数据
            items.forEach((item) => {
              if (item && item.boxes) {
                options.detectionBuffer.value.push({
                  timestamp: item.timestamp,
                  timestamp_ms: item.timestamp_ms || Math.round(item.timestamp * 1000),
                  media_pts_ms: item.media_pts_ms,
                  wall_clock: item.wall_clock || (Date.now() / 1000),
                  boxes: item.boxes,
                  is_history: true,
                })
              }
            })
            options.pruneDetectionBuffer()
            return
          }

          let addedCount = 0
          items.forEach((item) => {
            if (item && item.boxes) {
              options.detectionBuffer.value.push({
                timestamp: item.timestamp,
                timestamp_ms: item.timestamp_ms || Math.round(item.timestamp * 1000),
                media_pts_ms: item.media_pts_ms,
                wall_clock: item.wall_clock || (Date.now() / 1000),
                boxes: item.boxes,
                is_history: item.is_history ?? false,
              })
              addedCount++
            }
          })

          if (diagWsLogCounter % 50 === 0) {
            diagLogger.log('DIAG-WS-DETECT', JSON.stringify({
              receivedItems: items.length,
              addedToBuffer: addedCount,
              bufferSizeAfter: options.detectionBuffer.value.length,
              firstTs: items[0]?.timestamp,
              lastTs: items[items.length - 1]?.timestamp,
            }))
          }
          diagWsLogCounter++

          options.pruneDetectionBuffer()
          checkUnifiedReady()
          if (options.pendingRecords.value.length > 2000) {
            options.pendingRecords.value.splice(0, options.pendingRecords.value.length - 2000)
          }
          break
        }
        case 'status':
          if (data.status === 'deleted') {
            terminatingTasks.add(options.getTaskId())
            message.warning(t('player.message.taskRemoved'))
            options.onClose()
            return
          }
          if (data.status === 'exception' || data.status === 'error') {
            // 录像已经停止，时间轴右端不能再跟着墙钟长下去。
            options.freezeRecordingClock()
            options.streamState.value = 'exception'
            options.errorMsg.value = data.message || ''
            options.onStatusChange('exception')
          } else if (data.status === 'pending') {
            // 任务停止时转换到 paused_end 状态，这是任务重启后 WebSocket 重连的关键触发条件。
            options.freezeRecordingClock()
            options.streamState.value = 'paused_end'
            options.onStatusChange('pending')
          } else if (data.status === 'running') {
            if (options.streamState.value === 'paused_end') {
              options.onResumeToLive()
            }
          }
          break
      }
    } catch (e) {
      logger.error('websocket', 'Failed to parse message', {
        taskId: options.getTaskId(),
        error: String(e),
      })
    }
  }

  /** 重试耗尽：按任务真实状态给出可操作原因（未能握手可能只是 403/404，
   * 不能再笼统地报“后端服务已重启”）。
   * 若 HLS 画面其实仍在正常播放（烧框流不依赖 WS），不切 exception 遮住画面，
   * 只停止重连；检测过期由右上角“检测恢复中”小徽标提示。 */
  function failAfterRetries(taskId: string) {
    const video = options.getVideo()
    const playing = !!video && !video.paused && video.readyState >= 2
    tasksApi.get(taskId).then(task => {
      if (task.status === 'running' && playing) {
        logger.warn('websocket', 'WS 重连耗尽但画面仍在播放，保持当前状态', { taskId })
        if (options.streamState.value === 'recovering') options.streamState.value = 'running'
        return
      }
      options.streamState.value = 'exception'
      options.errorMsg.value = task.status === 'running'
        ? t('player.error.connectionUnstable')
        : t('player.error.connectionClosedTaskStopped')
      options.onStatusChange('exception')
    }).catch(() => {
      if (playing) {
        if (options.streamState.value === 'recovering') options.streamState.value = 'running'
        return
      }
      options.streamState.value = 'exception'
      options.errorMsg.value = t('player.error.connectionClosedNoState')
      options.onStatusChange('exception')
    })
  }

  /**
   * 安排一次内部重连（消耗重试预算）。
   *
   * 预算只在外部重新发起 connect() 或握手成功（onopen）时清零；内部重试一律
   * 走这里累加，保证 5 次上限真正生效。此前 connect() 开头每次归零，WS 持续
   * 失败（如权限 403 / 任务不可见）会每 3s 无限重连，遮罩永远停在
   * “网络不稳定，尝试重连中”。
   */
  function scheduleReconnect(taskId: string, isBackendRestart: boolean) {
    if (wsReconnectCount.value >= WS_MAX_RECONNECT) {
      failAfterRetries(taskId)
      return
    }
    wsReconnectCount.value++
    // 画面正常播放（running）时 WS 断开只影响检测推送：不要切到 recovering，
    // 否则每轮重试都会把“网络不稳定，尝试重连中”重新盖回画面上；检测过期另有
    // 右上角“检测恢复中”小徽标（useDetectionStale）。只有非 running 状态（无画面）
    // 才需要 recovering 全屏遮罩。
    if (options.streamState.value !== 'running') {
      options.streamState.value = 'recovering'
    }
    const baseDelay = isBackendRestart ? 3000 : 1000
    const delay = Math.min(baseDelay * wsReconnectCount.value, 15000)
    setTimeout(() => {
      if (options.isActive()) {
        void connect(true)
      }
    }, delay)
  }

  async function connect(isRetry = false) {
    options.setActive(true)

    if (!isRetry) {
      // 外部主动发起（首次连接 / 切任务 / 续存回实时 / 过期看门狗）：重新给足预算。
      wsReconnectCount.value = 0
    }
    if (options.streamState.value !== 'running') {
      options.streamState.value = isRetry ? 'recovering' : 'connecting'
    }
    options.errorMsg.value = ''
    options.retryAttempt.value = 0
    options.pendingRecords.value = []

    // 长时间停留在 connecting（例如 15s）时给出明确错误，而不是一直显示灰罩。
    if (connectionTimeout) clearTimeout(connectionTimeout)
    connectionTimeout = window.setTimeout(() => {
      if (options.streamState.value === 'connecting' && options.isActive()) {
        logger.warn('websocket', 'Initial connection timed out', { taskId: options.getTaskId() })
        options.streamState.value = 'exception'
        options.errorMsg.value = t('player.error.connectTimeout')
      }
    }, 15000)

    const taskId = options.getTaskId()
    logger.info('websocket', 'Attempting to connect', { taskId, url: `${options.getWsUrl()}/${taskId}` })
    // 短期票据替代长期 JWT：票据只用于本次握手，过期后重连会重新申请。
    let ticket = ''
    try {
      ticket = (await authApi.wsTicket()).ticket
    } catch (e) {
      logger.error('websocket', 'Failed to obtain ws ticket', { taskId })
      if (options.isActive()) scheduleReconnect(taskId, false)
      return
    }
    if (!options.isActive()) return
    ws = new WebSocket(`${options.getWsUrl()}/${taskId}?ticket=${encodeURIComponent(ticket)}`)

    ws.onopen = () => {
      logger.info('websocket', 'Connected', { taskId })
      // 握手成功：重连预算清零（之后若再断开又是新的 5 次）。
      wsReconnectCount.value = 0
      // 事件驱动检测记录轮询：由统一 poller 按面板可见性执行。
      options.eventsPollingEnabled.value = true
      options.refreshDetectionEvents()
    }

    ws.onmessage = handleMessage

    ws.onclose = (event) => {
      if (connectionTimeout) {
        clearTimeout(connectionTimeout)
        connectionTimeout = null
      }
      if (!options.isActive()) return

      if (options.streamState.value === 'exception' || options.streamState.value === 'paused_end') {
        return
      }

      // 检测后端重启（code 1006 = 异常关闭），延长重连间隔避免请求堆积。
      const isBackendRestart = event.code === 1006 || event.code === 1011
      scheduleReconnect(taskId, isBackendRestart)
    }

    ws.onerror = () => {
      logger.error('websocket', 'WebSocket error', { taskId })
    }
  }

  function forceDisconnect() {
    options.setActive(false)
    wsReconnectCount.value = 0
    options.eventsPollingEnabled.value = false
    options.stopEventsPolling()

    if (ws) {
      ws.onopen = null
      ws.onmessage = null
      ws.onclose = null
      ws.onerror = null
      try {
        ws.close()
      } catch (e) {}
      ws = null
    }
  }

  /** 组件卸载时清理内部定时器（不关闭连接，调用方另行 forceDisconnect）。 */
  function dispose() {
    if (connectionTimeout) {
      clearTimeout(connectionTimeout)
      connectionTimeout = null
    }
    if (pendingUnifiedReadyTimeout !== null) {
      clearTimeout(pendingUnifiedReadyTimeout)
      pendingUnifiedReadyTimeout = null
    }
  }

  return { connect, forceDisconnect, dispose, armUnifiedReadyTimeout, getWs, isOpen, wsReconnectCount }
}
