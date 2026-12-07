<template>
  <div class="video-player-container" role="region" :aria-label="t('player.aria.videoPlayer')">
    <PlayerStatusOverlay
      v-if="streamState === 'exception'"
      :error-msg="errorMsg"
    />

    <div class="frame-container">
      <video
        ref="videoPlayerRef"
        autoplay
        :muted="isMuted"
        playsinline
        preload="auto"
        class="video-frame"
        :class="{ 'playback-video': playMode === 'history' }"
        @timeupdate="onTimeUpdate"
        @ended="handleVideoEnded"
        @playing="onVideoPlaying"
        @pause="onVideoPause"
        @waiting="onVideoWaiting"
        @error="onVideoError"
        @seeked="onVideoSeeked"
      ></video>

      <!-- 实时观看原始流时由前端叠框；历史/证据流已烧框，画布保持空白。 -->
      <canvas ref="detectionCanvasRef" class="detection-canvas"></canvas>

      <PlayerFrameOverlay
        :stream-state="streamState"
        :is-detection-stale="isDetectionStale"
        :show-video-overlay="showVideoOverlay"
        :is-video-actually-playing="isVideoActuallyPlaying"
        :retry-attempt="retryAttempt"
        :retry-max="retryMax"
      />

      <PlayerControls
        :can-control="canControl"
        :play-mode="playMode"
        :is-actually-playing="isActuallyPlaying"
        :is-dual-stream="isDualStream"
        :current-channel="currentChannel"
        @toggle-play="handleUnifiedPlayPause"
        @jump-to-live="jumpToLive"
        @toggle-channel="toggleChannel"
      />
    </div>

    <PlayerTimeline
      :visible="shouldShowTimeline"
      :current-time-str="displayCurrentTimeStr"
      :max-time-str="displayMaxTimeStr"
      :slider-value="sliderValue"
      :max-seconds="timelineMax"
      @change="handleGlobalSeek"
      @after-change="handleSeekAfterChange"
    />

    <div class="detection-records-panel" v-show="showRecordsPanel">
      <DetectionEventsPanel
        :task-id="taskId"
        :events="detectionEvents"
        :active-tracks="activeTracks"
        :total="eventTotal"
        v-model:filter="eventFilter"
        v-model:page="eventPage"
        v-model:page-size="eventPageSize"
      />
    </div>
  </div>
</template>

<script setup lang="ts">
import { ref, computed, onMounted, onUnmounted, watch } from 'vue'
import Hls from 'hls.js'
import { useTaskStore } from '@/stores/task'
import { tasksApi, type DetectionRecord } from '@/api/tasks'
import { authApi } from '@/api/auth'
import axios from 'axios'
import { terminatingTasks } from '@/api/request'
import { logger } from '@/utils/logger'
import { diagLogger } from '@/utils/diagLogger'
import { useDetectionFeed } from '@/composables/useDetectionFeed'
import { useMediaClock } from '@/composables/useMediaClock'
import { bindHlsErrorHandler, createHlsForMedia, destroyHls } from '@/composables/useHlsPlayer'
import { useDetectionBuffer } from '@/composables/useDetectionBuffer'
import { useLiveDrift } from '@/composables/useLiveDrift'
import { usePlayerPoller } from '@/composables/usePlayerPoller'
import { usePlaybackTimeline } from '@/composables/usePlaybackTimeline'
import { useChannelState } from '@/composables/useChannelState'
import { useHistoricalDetection } from '@/composables/useHistoricalDetection'
import { useDetectionStale } from '@/composables/useDetectionStale'
import { useDetectionRenderer } from '@/composables/useDetectionRenderer'
import { useSeekController } from '@/composables/useSeekController'
import PlayerStatusOverlay from '@/components/player/PlayerStatusOverlay.vue'
import PlayerFrameOverlay from '@/components/player/PlayerFrameOverlay.vue'
import PlayerControls from '@/components/player/PlayerControls.vue'
import PlayerTimeline from '@/components/player/PlayerTimeline.vue'
import DetectionEventsPanel from '@/components/DetectionEventsPanel.vue'
import { message } from 'ant-design-vue'
import { t } from '@/i18n/zh-CN'

type StreamState = 'connecting' | 'retry' | 'loading' | 'model_loading' | 'running' | 'exception' | 'recovering' | 'paused_end' | 'buffering'

const props = defineProps<{
  taskId: string
  wsUrl: string
  showRecordsPanel?: boolean
}>()

const emit = defineEmits(['close', 'status-change', 'time-update', 'playback-absolute-time', 'play-mode-change'])

const videoPlayerRef = ref<HTMLVideoElement | null>(null)
const detectionCanvasRef = ref<HTMLCanvasElement | null>(null)
// 检测框坐标系（采集管线分辨率），来自 WS 检测批次；用于把框缩放到原始流分辨率。
const detectionFrameSize = ref<{ width: number; height: number } | null>(null)
// 当前观看流类型：raw = 原始流（前端叠框），annotated = 烧框流（画面已含框）。
const watchMode = ref<'raw' | 'annotated'>('raw')
const streamState = ref<StreamState>('connecting')
const errorMsg = ref('')
const retryAttempt = ref(0)
const retryMax = ref(5)
const isMuted = ref(true)

const isVideoActuallyPlaying = ref(false)
const isVideoPaused = ref(false)
// 用户主动暂停（区别于切流/换源时被内部 pause() 打断）。
// 只有它为 true 时才阻止自动续播，避免"暂停后画面每隔几秒又动了"。
const userPaused = ref(false)
// 暂停时冻结的画面位置：实时模式下滑块停在这里，总时长继续增长。
const pausedAtSeconds = ref<number | null>(null)
const lastConfirmedPlayingTime = ref(0)

const taskStore = useTaskStore()
const poller = usePlayerPoller()

let ws: WebSocket | null = null
let isActive = true
let historyController: AbortController | null = null
let connectionTimeout: number | null = null
const wsReconnectCount = ref(0)
const WS_MAX_RECONNECT = 5
let lastRecoveredTime = 0
const RECOVERED_DEBOUNCE_MS = 3000
let lastDetectionMessageTime = Date.now()

let isSwitchingStream = false
let pendingHlsSeek: number | undefined = undefined

let hls: Hls | null = null

const eventsPollingEnabled = ref(false)

// ── 时间轴状态（总时长、播放位置、实时/历史模式、滑块比例）──
const {
  playMode,
  frozenDuration,
  frozenRealTime,
  totalDuration,
  currentGlobalTime,
  isUserSeeking,
  pendingSeekSeconds,
  lastSeekTarget,
  timelineMax,
  sliderValue,
  displayCurrentTimeStr,
  displayMaxTimeStr,
  startRunningSecondsCounter,
  stopRunningSecondsCounter,
  isRunningSeconds,
  freezeRecordingClock,
} = usePlaybackTimeline({
  poller,
  getVideo: () => videoPlayerRef.value,
  isSwitching: () => isSwitchingStream,
  isUserPaused: () => userPaused.value,
  getPausedAtSeconds: () => pausedAtSeconds.value,
  onTimeUpdate: (seconds) => emit('time-update', seconds),
  onFreezeRecording: () => { void loadHistory() },
})

const currentFragProgramDateTime = ref<number>(0)
const currentFragVideoTime = ref<number>(0)
const firstSessionStartTime = ref<number | null>(null)
const sessionStartTime = ref<number>(0)
const sessionMap = ref<Array<{ index: number; start_offset_sec: number; start_abs_time_ms: number }>>([])

let clockOffset = 0

const mediaClock = useMediaClock({
  getVideo: () => videoPlayerRef.value,
  getHls: () => hls,
  // WebRTC 通道已下线（后端 webrtc_url 恒为空），播放始终走 HLS。
  getPlaybackMode: () => 'hls',
  getPlayMode: () => playMode.value,
  getClockOffset: () => clockOffset,
  getWebRtcLatencyMs: () => 0,
  isSwitching: () => isSwitchingStream,
  getFrozenRealTime: () => frozenRealTime.value,
  getSessionStartTime: () => sessionStartTime.value,
  getFirstSessionStartTime: () => firstSessionStartTime.value,
  getSessionMap: () => sessionMap.value,
})
const { offsetToAbsTime, getVideoAbsTime, cachedBufferDelay, lastAbsTimeSource, reset: resetMediaClock } = mediaClock

// ── 播放控件 / 通道 ──
const { seekToLiveAndPlay, startLiveDriftCorrection, stopLiveDriftCorrection } = useLiveDrift({
  videoRef: videoPlayerRef,
  getHls: () => hls,
  playMode,
  isVideoPaused,
  isUserSeeking,
})

const { detectionBuffer, lastValidRecord, pruneDetectionBuffer } = useDetectionBuffer(playMode, () => clockOffset)

const pendingRecords = ref<DetectionRecord[]>([])
const loadingHistory = ref(false)

const {
  records,
  detectionEvents,
  activeTracks,
  eventFilter,
  eventPage,
  eventPageSize,
  eventTotal,
  refreshRecords,
  refreshDetectionEvents,
  stopEventsPolling,
} = useDetectionFeed(() => props.taskId)

const { loadHistoricalBoxes, fetchHistoricalRecords, getLastFetchTime } = useHistoricalDetection({
  getTaskId: () => props.taskId,
  detectionBuffer,
  offsetToAbsTime,
  prune: pruneDetectionBuffer,
  onDebug: sendDebugLog,
})

const {
  isDetectionStale,
  evaluate: evaluateDetectionStale,
  reset: resetDetectionStale,
} = useDetectionStale({
  getPlayMode: () => playMode.value,
  isWsOpen: () => !!ws && ws.readyState === WebSocket.OPEN,
  getWsReadyState: () => ws?.readyState,
  reconnect: () => { connect() },
  refreshRecords,
})

// 检测框渲染循环（叠框 / 时间校准 / 记录释放）已抽离为 composable。
const renderer = useDetectionRenderer({
  isActive: () => isActive,
  getVideo: () => videoPlayerRef.value,
  playMode,
  isVideoPaused,
  isUserSeeking,
  isVideoActuallyPlaying,
  isDetectionStale,
  isSwitching: () => isSwitchingStream,
  detectionBuffer,
  lastValidRecord,
  records,
  pendingRecords,
  getVideoAbsTime,
  getCachedBufferDelay: cachedBufferDelay,
  getAbsTimeSource: lastAbsTimeSource,
  getLastDetectionMessageTime: () => lastDetectionMessageTime,
  getTaskResolution: () => `${currentTask.value?.resolution_width}x${currentTask.value?.resolution_height}`,
  getCanvas: () => detectionCanvasRef.value,
  getDetectionFrameSize: () => detectionFrameSize.value
    ?? (currentTask.value?.resolution_width && currentTask.value?.resolution_height
      ? { width: currentTask.value.resolution_width, height: currentTask.value.resolution_height }
      : null),
  // 只有实时 + 原始流需要前端叠框；历史回放播的是烧框证据流。
  isOverlayEnabled: () => playMode.value === 'live' && watchMode.value === 'raw',
  onEmitAbsoluteTime: (time) => emit('playback-absolute-time', time),
  onEvaluateStale: evaluateDetectionStale,
})

const { currentChannel, currentTask, isDualStream, toggleChannel, liveStreamUrl, vodStreamUrl } = useChannelState({
  taskId: props.taskId,
  videoRef: videoPlayerRef,
  getHls: () => hls,
  setSwitching: (value) => { isSwitchingStream = value },
  resetCalibration: renderer.resetCalibration,
  clearLastValidRecord: () => { lastValidRecord.value = null },
  getPlayMode: () => playMode.value,
  isRawWatch: () => watchMode.value === 'raw',
  reloadSource: (time) => { void initHls(time) },
  onChannelSwap: (channel, time) => {
    // 换通道后旧框属于上一条流，先清掉，等新流的检测批次到达再画。
    renderer.resetOverlay()
    detectionFrameSize.value = null
    sendDebugLog('CHANNEL_SWAP', { channel, time })
  },
})

// 进度条与“实时 ↔ 历史”切换状态机。
const {
  invalidate: invalidateSeek,
  cancelPendingSeek,
  handleGlobalSeek,
  handleSeekAfterChange,
  jumpToLive,
} = useSeekController({
  getTaskId: () => props.taskId,
  getVideo: () => videoPlayerRef.value,
  playMode,
  frozenDuration,
  frozenRealTime,
  totalDuration,
  currentGlobalTime,
  isUserSeeking,
  pendingSeekSeconds,
  lastSeekTarget,
  timelineMax,
  detectionBuffer,
  lastValidRecord,
  userPaused,
  pausedAtSeconds,
  getFirstSessionStartTime: () => firstSessionStartTime.value,
  getCurrentTask: () => currentTask.value,
  offsetToAbsTime,
  isRunningSeconds,
  loadHistoricalBoxes,
  loadHistory,
  initHls,
  startRunningSecondsCounter,
  resetMediaClock,
  resetDetectionStale,
  refreshDetectionEvents,
  refreshRecords,
  setSwitching: (value) => { isSwitchingStream = value },
  resetFirstFrame: renderer.resetFirstFrame,
  resetEmittedAbsoluteTime: renderer.resetEmittedAbsoluteTime,
  setSkipPlayModeWatchInit: (value) => { skipPlayModeWatchInit = value },
  sendDebugLog,
})

const showRecordsPanel = computed(() => {
  if (props.showRecordsPanel !== undefined) return props.showRecordsPanel
  return ['connecting', 'retry', 'loading', 'model_loading', 'running', 'recovering', 'buffering', 'paused_end', 'exception'].includes(streamState.value)
})

const showVideoOverlay = computed(() => {
  if (streamState.value === 'exception') return false

  const loadingStates: StreamState[] = ['connecting', 'retry', 'loading', 'model_loading', 'recovering']
  if (loadingStates.includes(streamState.value)) return true

  if (isVideoPaused.value) return false

  if (streamState.value === 'running') {
    const video = videoPlayerRef.value
    if (!video) return true
    const recentlyPlaying = (Date.now() - lastConfirmedPlayingTime.value) < 5000
    if (recentlyPlaying) return false
    if (video.readyState < 2 || !isVideoActuallyPlaying.value) return true
  }

  if (streamState.value === 'buffering') {
    const recentlyPlaying = (Date.now() - lastConfirmedPlayingTime.value) < 5000
    if (recentlyPlaying) return false
    return true
  }

  return false
})

const shouldShowTimeline = computed(() =>
  ['running', 'connecting', 'retry', 'loading', 'recovering', 'buffering', 'model_loading', 'paused_end'].includes(streamState.value)
)

const canControl = computed(() => streamState.value !== 'exception' || playMode.value === 'history')

const isActuallyPlaying = computed(() => !isVideoPaused.value)

function sendDebugLog(event_type: string, details: Record<string, unknown> = {}) {
  if (!props.taskId) return
  tasksApi.logPlayback(props.taskId, event_type, {
    playbackMode: playMode.value === 'history',
    streamState: streamState.value,
    currentTime: videoPlayerRef.value?.currentTime,
    duration: videoPlayerRef.value?.duration,
    paused: videoPlayerRef.value?.paused,
    totalDuration: totalDuration.value,
    currentGlobalTime: currentGlobalTime.value,
    isUserSeeking: isUserSeeking.value,
    ...details,
  }).catch(() => {})
}

function onVideoError(e: Event) {
  const v = e.target as HTMLVideoElement
  sendDebugLog('VIDEO_ERROR', {
    errorCode: v.error?.code,
    errorMsg: v.error?.message,
    networkState: v.networkState,
    readyState: v.readyState,
  })
}

function onVideoPlaying() {
  isVideoActuallyPlaying.value = true
  lastConfirmedPlayingTime.value = Date.now()
  if (streamState.value === 'buffering') {
    streamState.value = 'running'
  }
  isVideoPaused.value = false
  userPaused.value = false
  pausedAtSeconds.value = null
  if (playMode.value === 'live') {
    startLiveDriftCorrection()
  }

  setTimeout(() => {
    if (isMuted.value) {
      isMuted.value = false
      logger.info('stream', 'Smart unmute attempted on playing')
    }
  }, 500)

  renderer.start()
}

function onVideoSeeked() {
  if (isSwitchingStream) {
    isSwitchingStream = false
    detectionBuffer.value = []
    lastValidRecord.value = null
    logger.info('playback', 'Seek completed, resuming detection rendering', {
      taskId: props.taskId,
      currentTime: videoPlayerRef.value?.currentTime?.toFixed(2),
    })
  }
}

function onVideoPause() {
  isVideoActuallyPlaying.value = false
  isVideoPaused.value = true
  // 只有用户按暂停才冻结位置；换源/切历史时我们也调 pause()，
  // 那不是用户意图，位置由后续 seek 决定。
  if (userPaused.value) {
    pausedAtSeconds.value = videoPlayerRef.value?.currentTime ?? null
  }
  // 暂停期间禁止直播追帧，否则画面会被漂移纠正悄悄改写。
  stopLiveDriftCorrection()
}

function onVideoWaiting() {
  isVideoActuallyPlaying.value = false
  // 视频缓冲用 'buffering' 状态，不污染 'loading'。
  if (streamState.value === 'running') {
    streamState.value = 'buffering'
  }
  sendDebugLog('VIDEO_WAITING', { msg: 'Buffer empty, waiting...' })
}

let pendingUnifiedReadyTimeout: number | null = null

function waitForFirstDetection(timeoutId: number) {
  if (pendingUnifiedReadyTimeout !== null) {
    clearTimeout(pendingUnifiedReadyTimeout)
  }
  pendingUnifiedReadyTimeout = timeoutId
}

function checkUnifiedReady() {
  if (pendingUnifiedReadyTimeout !== null && detectionBuffer.value.length > 0) {
    clearTimeout(pendingUnifiedReadyTimeout)
    pendingUnifiedReadyTimeout = null
    if (streamState.value === 'loading' || streamState.value === 'model_loading' || streamState.value === 'connecting') {
      streamState.value = 'running'
      errorMsg.value = ''
      logger.info('stream', 'Transitioning to running state from connecting/loading (Unified Ready)', { taskId: props.taskId })
      lastConfirmedPlayingTime.value = Date.now()
      const liveSyncPos = hls?.liveSyncPosition
      if (liveSyncPos && videoPlayerRef.value) {
        const diff = liveSyncPos - videoPlayerRef.value.currentTime
        if (diff > 3) {
          seekToLiveAndPlay()
        }
      }
      logger.info('system', 'Unified ready: detection data arrived, switching to running')
    }
  }
}

let diagWsLogCounter = 0

// 历史模式下滑动窗口的边界由 useHistoricalDetection 维护，这里只读。

onMounted(async () => {
  isActive = true
  poller.start()
  diagLogger.setTaskId(props.taskId)
  diagLogger.log('DIAG-MOUNT', JSON.stringify({ taskId: props.taskId }))
  sendDebugLog('COMPONENT_MOUNTED')

  try {
    // 任务详情与快照并行请求：串行等待会让播放器在首帧前多顿一个 RTT。
    const [task, snapshot] = await Promise.all([
      tasksApi.get(props.taskId),
      tasksApi.getSnapshot(props.taskId),
    ])

    // 1. 任务详情（配置信息与状态同步）
    void task

    // 2. 快照 (Hot Start)
    if (snapshot) {
      if (snapshot.task) {
        const idx = taskStore.tasks.findIndex(t => t.id === props.taskId)
        if (idx >= 0) {
          taskStore.tasks[idx] = { ...taskStore.tasks[idx], ...snapshot.task }
        }
      }
      const taskStatus = snapshot.task?.status
      const lastStatus = snapshot.last_status
      const hlsReady = snapshot.hls_ready || false
      const hasHistory = snapshot.has_history || false

      // 核心原则：taskStatus=running 时永远走实时模式；仅非 running 状态才考虑历史回放。
      const isTaskRunning = taskStatus === 'running' || taskStatus === 'initializing'
      const isTerminalStatus = ['pending', 'failed', 'exception'].includes(taskStatus)

      if (isTaskRunning) {
        // ===== 实时模式（任务运行中）=====
        records.value = snapshot.recent_records || []

        if (snapshot.server_time) {
          clockOffset = snapshot.server_time - Date.now()
        }

        const taskData = snapshot.task
        const baseSeconds = taskData?.cumulative_running_seconds || 0
        const sessionStart = taskData?.session_start_time
        if (sessionStart) {
          const sessionStartMs = new Date(sessionStart).getTime()
          sessionStartTime.value = sessionStartMs
          firstSessionStartTime.value = sessionStartMs
          const currentRunningSeconds = baseSeconds + (Date.now() - sessionStartMs) / 1000
          startRunningSecondsCounter(currentRunningSeconds)
        } else {
          startRunningSecondsCounter(baseSeconds)
        }

        if (hlsReady) {
          // HLS 就绪：加载实时检测框
          if (snapshot.recent_detections?.length > 0) {
            const allBoxes: any[] = []
            const cutoffTime = Date.now() + clockOffset - 30000
            snapshot.recent_detections.forEach((msg: any) => {
              if (msg.type === 'detection') {
                const batch = msg.batch || (msg.payload ? [msg.payload] : [])
                batch.forEach((item: any) => {
                  if (item?.frame_width && item?.frame_height) {
                    detectionFrameSize.value = { width: item.frame_width, height: item.frame_height }
                  }
                  if (item && item.boxes && item.timestamp && item.timestamp > cutoffTime) {
                    allBoxes.push({
                      timestamp: item.timestamp,
                      timestamp_ms: item.timestamp_ms || Math.round(item.timestamp * 1000),
                      boxes: item.boxes,
                      is_history: false,
                    })
                  }
                })
              }
            })
            detectionBuffer.value = allBoxes
            logger.info('system', `Hot start: Pre-loaded ${detectionBuffer.value.length} detection frames from ${snapshot.recent_detections.length} cached messages`)
          }

          const hasDetectionData = detectionBuffer.value.length > 0

          if (lastStatus && lastStatus.type === 'running' && lastStatus.hls_url) {
            if (hasDetectionData) {
              streamState.value = 'running'
            } else {
              streamState.value = 'model_loading'
              const unifiedReadyTimeout = window.setTimeout(() => {
                if (streamState.value === 'model_loading') {
                  streamState.value = 'running'
                }
                pendingUnifiedReadyTimeout = null
              }, 30000)
              waitForFirstDetection(unifiedReadyTimeout)
            }
            if (lastStatus.server_time) clockOffset = lastStatus.server_time - Date.now()
            // 观看流类型由 initHls 按实际加载的 URL 判定，避免消息乱序导致叠框开关错位。
            initHls(undefined, lastStatus.hls_url)
          } else {
            streamState.value = 'model_loading'
          }
        } else {
          // HLS 未就绪（初始化中/模型加载中）：等待 WebSocket 推送 running 状态
          streamState.value = taskStatus === 'initializing' ? 'connecting' : 'model_loading'
        }
      } else if (isTerminalStatus && hasHistory) {
        // ===== 历史回放模式（任务已终止且有历史数据）=====
        skipPlayModeWatchInit = true
        playMode.value = 'history'
        streamState.value = 'loading'

        records.value = snapshot.recent_records || []

        await loadHistory()

        // loadHistory() 可能无 segments，此时用 snapshot 中的时间信息作为 fallback。
        const startMs = firstSessionStartTime.value
          || (snapshot.task?.session_start_time ? new Date(snapshot.task.session_start_time).getTime() : null)
          || (Date.now() - (snapshot.task?.cumulative_running_seconds || 0) * 1000)
        const endMs = Date.now()
        await loadHistoricalBoxes(startMs, endMs)

        // 历史模式也需要加载检测事件（右侧面板）
        refreshDetectionEvents()

        if (totalDuration.value > 0 || frozenDuration.value > 0) {
          initHls()
        } else {
          streamState.value = 'exception'
          errorMsg.value = t('player.error.historyUnavailable')
        }
      } else if (isTerminalStatus) {
        // ===== 任务已终止但无历史数据 =====
        records.value = snapshot.recent_records || []
        detectionBuffer.value = []
        streamState.value = 'exception'
        errorMsg.value = t('player.error.taskEndedNoHistory')
      } else {
        // ===== 其他未知状态 =====
        records.value = snapshot.recent_records || []
        detectionBuffer.value = []
        streamState.value = 'exception'
        errorMsg.value = t('player.error.noVideoData')
      }
    }

    // 3. 仅在任务运行中且非历史模式时建立 WebSocket 连接
    if (snapshot?.task?.status === 'running' && playMode.value !== 'history') {
      connect()
      // fallback — 确保 totalDuration 计数器在 WebSocket 连接后启动
      if (!isRunningSeconds()) {
        const taskData = snapshot.task
        const baseSeconds = taskData?.cumulative_running_seconds || 0
        const sessionStart = taskData?.session_start_time
        if (sessionStart) {
          const sessionStartMs = new Date(sessionStart).getTime()
          startRunningSecondsCounter(baseSeconds + (Date.now() - sessionStartMs) / 1000)
        } else {
          startRunningSecondsCounter(baseSeconds)
        }
      }
    }

    // 有检测数据但渲染循环未启动时立即启动，防止视频缓冲期间检测框不显示。
    if (detectionBuffer.value.length > 0) {
      renderer.start()
    }
  } catch (e) {
    logger.error('system', 'Failed to perform Hot Start', { error: String(e) })
    // 回退：尝试直接连接
    if (playMode.value !== 'history') {
      connect()
    }
  }
})

watch(streamState, (newState) => {
  if (newState === 'running' && !hls && videoPlayerRef.value) {
    sendDebugLog('STATE_RECOVERY_INIT')
    initPlayer()
  }
})

onUnmounted(() => {
  try {
    isActive = false

    if (connectionTimeout) {
      clearTimeout(connectionTimeout)
      connectionTimeout = null
    }

    if (pendingUnifiedReadyTimeout !== null) {
      clearTimeout(pendingUnifiedReadyTimeout)
      pendingUnifiedReadyTimeout = null
    }

    forceDisconnect()
    destroyPlayer()
    renderer.stop()

    if (videoPlayerRef.value) {
      videoPlayerRef.value.pause()
      videoPlayerRef.value.src = ''
      videoPlayerRef.value.load()
    }

    stopEventsPolling()
    resetDetectionStale()
    stopRunningSecondsCounter()
    cancelPendingSeek()
    poller.stop()
    invalidateSeek()
  } catch (e) {
    logger.error('system', 'Component unmount failure', { error: String(e) })
  }
})

let skipPlayModeWatchInit = false

watch(playMode, (newMode) => {
  emit('play-mode-change', newMode)
  if (newMode === 'history') {
    stopLiveDriftCorrection()
    tasksApi.getDetectionRecords(props.taskId, { limit: 1000 }).then(res => {
      records.value = res.records || []
    }).catch(e => logger.warn('api', 'Failed to load detection records', { error: String(e) }))

    if (!skipPlayModeWatchInit) {
      loadHistory()
    }
    skipPlayModeWatchInit = false
  } else {
    startLiveDriftCorrection()
  }
}, { immediate: false })

watch(() => props.taskId, (newId) => {
  if (newId) {
    forceDisconnect()
    playMode.value = 'live'
    // 切换任务必须清掉上一任务的记录，否则右侧面板会显示别的任务的数据。
    records.value = []
    detectionEvents.value = []
    activeTracks.value = 0
    eventPage.value = 1
    detectionBuffer.value = []
    lastValidRecord.value = null
    pendingRecords.value = []
    pendingSeekSeconds.value = null
    pendingHlsSeek = undefined
    lastSeekTarget.value = null
    userPaused.value = false
    pausedAtSeconds.value = null
    frozenDuration.value = 0
    cancelPendingSeek()
    invalidateSeek()
    destroyPlayer()
    connect()
    loadHistory()
    initPlayer()
  }
})

watch(() => currentTask.value?.status, (status) => {
  // 任务重新运行时，如果 streamState 不在 running 状态或 WebSocket 未连接，则重连。
  const shouldReconnect = status === 'running' && (
    streamState.value === 'paused_end' ||
    streamState.value === 'exception' ||
    !ws || ws.readyState !== WebSocket.OPEN
  )
  if (shouldReconnect) {
    destroyPlayer()
    forceDisconnect()
    detectionBuffer.value = []
    lastValidRecord.value = null
    pendingRecords.value = []
    // 任务重新执行后回到实时：历史快照与暂停态都要清掉，否则滑块会留在旧位置。
    playMode.value = 'live'
    frozenDuration.value = 0
    pendingSeekSeconds.value = null
    lastSeekTarget.value = null
    userPaused.value = false
    pausedAtSeconds.value = null
    cancelPendingSeek()
    invalidateSeek()
    // 不清空 records.value — 续存模式下保留历史记录
    connect()
    initPlayer()
  }
})

async function connect() {
  isActive = true

  if (streamState.value !== 'running') {
    streamState.value = 'connecting'
  }
  errorMsg.value = ''
  retryAttempt.value = 0
  wsReconnectCount.value = 0
  pendingRecords.value = []

  // 长时间停留在 connecting（例如 15s）时给出明确错误，而不是一直显示灰罩。
  if (connectionTimeout) clearTimeout(connectionTimeout)
  connectionTimeout = window.setTimeout(() => {
    if (streamState.value === 'connecting' && isActive) {
      logger.warn('websocket', 'Initial connection timed out', { taskId: props.taskId })
      streamState.value = 'exception'
      errorMsg.value = t('player.error.connectTimeout')
    }
  }, 15000)

  logger.info('websocket', 'Attempting to connect', { taskId: props.taskId, url: `${props.wsUrl}/${props.taskId}` })
  // 短期票据替代长期 JWT：票据只用于本次握手，过期后重连会重新申请。
  let ticket = ''
  try {
    ticket = (await authApi.wsTicket()).ticket
  } catch (e) {
    logger.error('websocket', 'Failed to obtain ws ticket', { taskId: props.taskId })
    if (isActive) setTimeout(() => { if (isActive) connect() }, 3000)
    return
  }
  if (!isActive) return
  ws = new WebSocket(`${props.wsUrl}/${props.taskId}?ticket=${encodeURIComponent(ticket)}`)

  ws.onopen = () => {
    logger.info('websocket', 'Connected', { taskId: props.taskId })
    // 事件驱动检测记录轮询：由统一 poller 按面板可见性执行。
    eventsPollingEnabled.value = true
    refreshDetectionEvents()
  }

  ws.onmessage = (event) => {
    if (connectionTimeout !== null) clearTimeout(connectionTimeout)
    if (!isActive) {
      ;(event.currentTarget as WebSocket)?.close()
      return
    }

    try {
      const data = JSON.parse(event.data)
      if (data.type !== 'heartbeat' && data.type !== 'detection') {
        logger.debug('websocket', `Received message type: ${data.type}`, { taskId: props.taskId, dataType: data.type })
      }

      if (data.type === 'status') {
        if (data.status === 'deleted') {
          terminatingTasks.add(props.taskId)
          message.warning(t('player.message.taskRemoved'))
          emit('close')
          return
        }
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
            const prevOffset = clockOffset
            clockOffset = Math.round(prevOffset * 0.9 + newOffset * 0.1)

            if (Math.abs(clockOffset - prevOffset) > 10) {
              diagLogger.log('DIAG-TIME-SYNC', JSON.stringify({
                serverTime,
                clientTime: t1,
                videoPts,
                rawOffset: newOffset,
                smoothedOffset: clockOffset,
                drift: Math.abs(clockOffset - prevOffset),
              }))
            }
          }
          break
        case 'connecting':
        case 'rtsp_connecting':
          streamState.value = 'connecting'
          if (data.message) errorMsg.value = data.message
          break
        case 'loading':
          streamState.value = 'loading'
          if (data.message) errorMsg.value = data.message
          break
        case 'model_loading':
          if (Date.now() - lastRecoveredTime < RECOVERED_DEBOUNCE_MS) {
            break
          }
          streamState.value = 'model_loading'
          if (data.message) errorMsg.value = data.message
          break
        case 'retry':
          streamState.value = 'retry'
          retryAttempt.value = data.attempt || 0
          retryMax.value = data.max || 5
          break
        case 'recovered':
          lastRecoveredTime = Date.now()
          streamState.value = 'recovering'
          break
        case 'running':
          if (data.server_time) {
            clockOffset = data.server_time - Date.now()
          }
          errorMsg.value = ''
          if (!isRunningSeconds()) {
            const baseSeconds = data.cumulative_running_seconds ?? currentTask.value?.cumulative_running_seconds ?? 0
            const sessionStart = data.session_start_time ?? currentTask.value?.session_start_time
            if (sessionStart) {
              const sessionStartMs = new Date(sessionStart).getTime()
              const currentRunningSeconds = baseSeconds + (Date.now() - sessionStartMs) / 1000
              startRunningSecondsCounter(currentRunningSeconds)
            } else {
              startRunningSecondsCounter(baseSeconds)
            }
          }
          if (!hls && data.hls_url) {
            initHls(undefined, data.hls_url)
          }
          if (detectionBuffer.value.length > 0) {
            streamState.value = 'running'
          } else {
            streamState.value = 'model_loading'
            const unifiedReadyTimeout = window.setTimeout(() => {
              if (streamState.value === 'model_loading') {
                streamState.value = 'running'
              }
              pendingUnifiedReadyTimeout = null
            }, 30000)
            waitForFirstDetection(unifiedReadyTimeout)
          }
          break
        case 'error':
          streamState.value = 'exception'
          errorMsg.value = data.message || t('player.error.unknownVideoError')
          break
        case 'snapshot':
          if (data.records) records.value = data.records
          break
        case 'record_event':
          diagLogger.log('DIAG-RE', JSON.stringify({ event: 'received', count: (data.records || []).length, playMode: playMode.value, recordsLen: records.value.length, pendingLen: pendingRecords.value.length }))
          const newRecords = data.records || (data.record ? [data.record] : [])
          if (newRecords.length > 0) {
            // 【双时间戳架构】：为每条记录添加 timestamp_ms 用于五位一体同步
            const sorted = [...newRecords].sort((a: any, b: any) => {
              const tsA = a.timestamp_ms || new Date(a.detected_at).getTime()
              const tsB = b.timestamp_ms || new Date(b.detected_at).getTime()
              return tsA - tsB
            })
            // 无论 live 还是 history，统一将记录写入待释放队列进行绝对时间戳物理同步
            sorted.forEach((r: any) => {
              if (!r.timestamp_ms) {
                r.timestamp_ms = new Date(r.detected_at).getTime()
              }
              pendingRecords.value.push(r)
            })
            if (pendingRecords.value.length > 2000) {
              pendingRecords.value.splice(0, pendingRecords.value.length - 2000)
            }
            diagLogger.log('DIAG-RE', JSON.stringify({ event: 'pushed_to_pending', newLen: pendingRecords.value.length }))
          }
          break
        case 'detection':
          {
            const items = data.batch || (data.payload ? [data.payload] : [])
            lastDetectionMessageTime = Date.now()
            // 每批都带帧尺寸：原始流分辨率与采集管线不一致时用它换算框坐标。
            const sized = items.find((item: any) => item?.frame_width && item?.frame_height)
            if (sized) {
              detectionFrameSize.value = { width: sized.frame_width, height: sized.frame_height }
            }

            if (playMode.value === 'history') {
              // 历史模式下实时检测数据也进入 detectionBuffer（标记为 history），避免 buffer 清空后无数据
              items.forEach((item: any) => {
                if (item && item.boxes) {
                  detectionBuffer.value.push({
                    timestamp: item.timestamp,
                    timestamp_ms: item.timestamp_ms || Math.round(item.timestamp * 1000),
                    wall_clock: item.wall_clock || (Date.now() / 1000),
                    boxes: item.boxes,
                    is_history: true,
                  })
                }
              })
              pruneDetectionBuffer()
              return
            }

            let addedCount = 0
            items.forEach((item: any) => {
              if (item && item.boxes) {
                detectionBuffer.value.push({
                  timestamp: item.timestamp,
                  timestamp_ms: item.timestamp_ms || Math.round(item.timestamp * 1000),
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
                bufferSizeAfter: detectionBuffer.value.length,
                firstTs: items[0]?.timestamp,
                lastTs: items[items.length - 1]?.timestamp,
              }))
            }
            diagWsLogCounter++

            pruneDetectionBuffer()
            checkUnifiedReady()
            if (pendingRecords.value.length > 2000) {
              pendingRecords.value.splice(0, pendingRecords.value.length - 2000)
            }
          }
          break
        case 'status':
          if (data.status === 'exception' || data.status === 'error') {
            // 录像已经停止，时间轴右端不能再跟着墙钟长下去。
            freezeRecordingClock()
            streamState.value = 'exception'
            errorMsg.value = data.message || ''
            emit('status-change', 'exception')
          } else if (data.status === 'pending') {
            // 任务停止时转换到 paused_end 状态，这是任务重启后 WebSocket 重连的关键触发条件。
            freezeRecordingClock()
            streamState.value = 'paused_end'
            emit('status-change', 'pending')
          } else if (data.status === 'deleted') {
            terminatingTasks.add(props.taskId)
            message.warning(t('player.message.taskRemoved'))
            emit('close')
          }
          break
      }
    } catch (e) {
      logger.error('websocket', 'Failed to parse message', { taskId: props.taskId, error: String(e) })
    }
  }

  ws.onclose = (event) => {
    if (connectionTimeout) {
      clearTimeout(connectionTimeout)
      connectionTimeout = null
    }
    if (!isActive) return

    if (streamState.value === 'exception' ||
        streamState.value === 'paused_end') {
      return
    }

    // 检测后端重启（code 1006 = 异常关闭），延长重连间隔避免请求堆积。
    const isBackendRestart = event.code === 1006 || event.code === 1011

    if (wsReconnectCount.value < WS_MAX_RECONNECT) {
      wsReconnectCount.value++
      streamState.value = 'recovering'
      const baseDelay = isBackendRestart ? 3000 : 1000
      const delay = Math.min(baseDelay * wsReconnectCount.value, 15000)

      setTimeout(() => {
        if (isActive) {
          connect()
        }
      }, delay)
    } else {
      if (isBackendRestart) {
        streamState.value = 'exception'
        errorMsg.value = t('player.error.backendRestarted')
        emit('status-change', 'exception')
        return
      }
      tasksApi.get(props.taskId).then(task => {
        if (task.status === 'running') {
          streamState.value = 'exception'
          errorMsg.value = t('player.error.connectionUnstable')
          emit('status-change', 'exception')
        } else {
          streamState.value = 'exception'
          errorMsg.value = t('player.error.connectionClosedTaskStopped')
          emit('status-change', 'exception')
        }
      }).catch(() => {
        streamState.value = 'exception'
        errorMsg.value = t('player.error.connectionClosedNoState')
        emit('status-change', 'exception')
      })
    }
  }

  ws.onerror = () => {
    logger.error('websocket', 'WebSocket error', { taskId: props.taskId })
    loadHistory()
  }
}

async function initHls(seekToSeconds?: number, overrideUrl?: string) {
  if (!videoPlayerRef.value || !isActive) return

  let streamUrl = overrideUrl || ''
  if (!streamUrl) {
    streamUrl = playMode.value === 'live'
      ? liveStreamUrl()
      : vodStreamUrl(frozenDuration.value || totalDuration.value)
  }

  // 以实际加载的地址判定叠框：烧框流（annotated）画面自带框，只有原始流才需要前端画。
  watchMode.value = streamUrl.includes('annotated') ? 'annotated' : 'raw'
  streamState.value = playMode.value === 'history' ? 'loading' : 'connecting'

  if (Hls.isSupported()) {
    if (hls && hls.media === videoPlayerRef.value) {
      pendingHlsSeek = seekToSeconds
      hls.loadSource(streamUrl)
      setTimeout(() => {
        if (isSwitchingStream) {
          logger.warn('playback', 'isSwitchingStream timeout (hot-switch), forcing reset', { taskId: props.taskId })
          isSwitchingStream = false
          lastValidRecord.value = null
        }
        pendingSeekSeconds.value = null
      }, 1500)
    } else {
      destroyPlayer()
      pendingHlsSeek = seekToSeconds

      hls = createHlsForMedia(videoPlayerRef.value, streamUrl)

      hls.on(Hls.Events.MANIFEST_PARSED, () => {
        sendDebugLog('HLS_MANIFEST_PARSED')
        if (!videoPlayerRef.value) return

        const taskStatus = currentTask.value?.status

        if (playMode.value === 'live') {
          // 仅当 taskStatus 和 currentTask.status 双重确认为终态时才切历史模式
          const terminalStatuses = ['pending', 'failed', 'exception']
          const confirmedTerminal = taskStatus && terminalStatuses.includes(taskStatus)
            && currentTask.value?.status && terminalStatuses.includes(currentTask.value.status)
          if (confirmedTerminal) {
            skipPlayModeWatchInit = true
            playMode.value = 'history'
            frozenDuration.value = hls?.levels[0]?.details?.totalduration || videoPlayerRef.value.duration
            videoPlayerRef.value.currentTime = 0
            if (!userPaused.value) videoPlayerRef.value.play().catch(() => {})
            loadHistory()
            fetchHistoricalRecords(0, frozenDuration.value)
          } else {
            seekToLiveAndPlay()
            streamState.value = 'running'
          }
          lastValidRecord.value = null
        } else {
          streamState.value = 'running'

          const effectiveSeek = pendingHlsSeek
          pendingHlsSeek = undefined

          if (effectiveSeek !== undefined && effectiveSeek > 0) {
            videoPlayerRef.value.pause()
            const performSeek = () => {
              if (!videoPlayerRef.value || !isActive) return
              if (videoPlayerRef.value.duration && isFinite(videoPlayerRef.value.duration)) {
                videoPlayerRef.value.currentTime = effectiveSeek
                if (!userPaused.value) videoPlayerRef.value.play().catch(() => {})
                hls?.off(Hls.Events.FRAG_LOADED, performSeek)
              }
            }
            if (videoPlayerRef.value.duration && isFinite(videoPlayerRef.value.duration)) {
              videoPlayerRef.value.currentTime = effectiveSeek
              if (!userPaused.value) videoPlayerRef.value.play().catch(() => {})
            } else {
              hls?.on(Hls.Events.FRAG_LOADED, performSeek)
            }
          } else if (!userPaused.value) {
            videoPlayerRef.value.play().catch(() => {})
          }
          lastValidRecord.value = null
        }

        setTimeout(() => {
          // 用户主动暂停的不能自动恢复；历史模式下也没有"直播边缘"可追，
          // 否则会把历史画面莫名拉回第 0 秒。
          if (isActive && !userPaused.value && streamState.value === 'running' && !isVideoActuallyPlaying.value && videoPlayerRef.value) {
            const v = videoPlayerRef.value
            if (v.readyState < 3) {
              if (playMode.value === 'live') {
                logger.warn('stream', 'First frame timeout, forcing seek to live edge')
                const newPos = (hls?.liveSyncPosition || 0) - 1
                v.currentTime = Math.max(0, newPos)
              } else {
                v.currentTime = Math.max(0, v.currentTime)
              }
              v.play().catch(() => {})
            }
          }
        }, 8000)  // 8s 超时：给予后端 HLS 管道充足的冷启动时间

        if (playMode.value === 'live') {
          setTimeout(() => {
            if (isActive && !isVideoPaused.value && hls?.liveSyncPosition && videoPlayerRef.value) {
              const diff = hls.liveSyncPosition - videoPlayerRef.value.currentTime
              if (diff > 5) {
                logger.info('stream', 'Late seekToLive: correcting large drift', { diff: diff.toFixed(1) })
                seekToLiveAndPlay()
              }
            }
          }, 2000)
        }
      })

      setTimeout(() => {
        if (isSwitchingStream) {
          logger.warn('playback', 'isSwitchingStream timeout, forcing reset', { taskId: props.taskId })
          isSwitchingStream = false
          lastValidRecord.value = null
        }
        pendingSeekSeconds.value = null
      }, 1500)

      hls.on(Hls.Events.FRAG_CHANGED, (event, data) => {
        if (data.frag.programDateTime) {
          currentFragProgramDateTime.value = data.frag.programDateTime
          currentFragVideoTime.value = data.frag.start

          if (firstSessionStartTime.value === null) {
            firstSessionStartTime.value = data.frag.programDateTime - (data.frag.start * 1000)
            sessionStartTime.value = firstSessionStartTime.value
          }
        }
      })

      bindHlsErrorHandler(hls, streamUrl, {
        taskId: props.taskId,
        isActive: () => isActive,
        onManifestRetry: () => {
          if (streamState.value !== 'loading' && streamState.value !== 'model_loading') {
            streamState.value = 'loading'
          }
        },
        onFragmentBuffering: () => {
          if (streamState.value !== 'buffering') streamState.value = 'buffering'
        },
        onFatal: (message) => {
          streamState.value = 'exception'
          errorMsg.value = message
          destroyPlayer()
        },
        onDispose: () => destroyPlayer(),
      })
    }
  } else if (videoPlayerRef.value.canPlayType('application/vnd.apple.mpegurl')) {
    videoPlayerRef.value.src = streamUrl
    videoPlayerRef.value.play().catch(() => {})
  }
}

// initHls 的别名，供状态恢复路径调用。
const initPlayer = initHls

function destroyPlayer() {
  stopLiveDriftCorrection()
  hls = destroyHls(hls)
  isVideoActuallyPlaying.value = false
  isDetectionStale.value = false
  detectionFrameSize.value = null
  resetMediaClock()
  renderer.resetCalibration()
  renderer.resetFirstFrame()
  renderer.resetOverlay()
  stopRunningSecondsCounter()
}

async function loadHistory() {
  if (loadingHistory.value) return
  if (historyController) historyController.abort()
  historyController = new AbortController()
  loadingHistory.value = true

  try {
    const res = await tasksApi.getHistoryVideos(props.taskId, { signal: historyController.signal })
    const totalDurationFromServer = Number(res.total_duration || 0)
    if (playMode.value === 'history' && totalDurationFromServer > 0) {
      // 历史模式使用服务端汇总时长；不再依赖 segments[0]（那只是单个分片）。
      totalDuration.value = totalDurationFromServer
    }

    if (res.first_session_start_time) {
      firstSessionStartTime.value = new Date(res.first_session_start_time).getTime()
      sessionStartTime.value = firstSessionStartTime.value
    }

    if (res.session_map && res.session_map.length > 0) {
      sessionMap.value = res.session_map
    }

    if (playMode.value !== 'history' && records.value.length === 0) {
      try {
        const recordsRes = await tasksApi.getDetectionRecords(props.taskId, { limit: 1000 })
        records.value = recordsRes.records || []
      } catch (e) {
        logger.warn('api', 'Detection records failed to load', { taskId: props.taskId, error: String(e) })
      }
    }
    sendDebugLog('LOAD_HISTORY_SUCCESS', { total: res.total, duration: totalDurationFromServer })
  } catch (e: any) {
    if (axios.isCancel(e) || e.name === 'AbortError' || e.message === 'canceled') return
    logger.error('api', 'History failed to load', { taskId: props.taskId, error: e.message })
    sendDebugLog('LOAD_HISTORY_ERROR', { error: e.message })
  } finally {
    loadingHistory.value = false
  }
}


function onTimeUpdate(e: Event) {
  const video = e.target as HTMLVideoElement

  // 先同步播放位置再判断是否到末端：以前的顺序会让"已到末端"的
  // 每次 timeupdate 都提前 return，左侧时间和滑块从此不再更新。
  if (!isUserSeeking.value && !isSwitchingStream) {
    currentGlobalTime.value = video.currentTime
  }

  // 历史模式播放到快照末端就停住，不越界播到未加载的区间。
  if (playMode.value === 'history' && frozenDuration.value > 0) {
    const cap = isFinite(video.duration) && video.duration > 0
      ? Math.min(frozenDuration.value, video.duration)
      : frozenDuration.value
    if (video.currentTime >= cap - 0.2) {
      video.pause()
      return
    }
  }

  // totalDuration 由运行时长计时器维护（已录制总时长），
  // 这里不再用 video.duration 覆盖它——那会把时间轴右端锁死在快照长度。

  // 【滑动窗口机制】：历史模式下接近已加载数据边缘时，后台继续拉下一段。
  if (playMode.value === 'history' && !isSwitchingStream) {
    const currentPhysicalTimeMs = offsetToAbsTime(video.currentTime)
    if (getLastFetchTime() - currentPhysicalTimeMs < 5000) {
      loadHistoricalBoxes(getLastFetchTime(), getLastFetchTime() + 30000)
    }
  }
}


function handleUnifiedPlayPause() {
  if (!videoPlayerRef.value) return

  if (videoPlayerRef.value.paused) {
    // 恢复播放
    userPaused.value = false
    // 实时模式下取消暂停，跳转到最新直播进度
    if (playMode.value !== 'history' && hls) {
      if (hls.liveSyncPosition !== null) {
        videoPlayerRef.value.currentTime = Math.max(0, hls.liveSyncPosition)
      }
      startLiveDriftCorrection()
    } else if (playMode.value === 'history' && videoPlayerRef.value.duration > 0 && videoPlayerRef.value.currentTime >= videoPlayerRef.value.duration - 0.5) {
      videoPlayerRef.value.currentTime = 0
    }

    // 恢复播放时如果 HLS 已销毁，重新初始化。
    if (!hls && streamState.value !== 'exception') {
      logger.info('playback', 'HLS instance missing, reinitializing before play', { taskId: props.taskId })
      initHls()
    }

    videoPlayerRef.value.play().catch(e => {
      logger.error('playback', 'Playback failed', { taskId: props.taskId, error: String(e) })
      message.error(t('player.message.playbackFailed'))
      // 播放失败时尝试重新连接
      if (streamState.value === 'running') {
        streamState.value = 'loading'
        setTimeout(() => initHls(), 1000)
      }
    })
    // @playing 事件会同步更新 isVideoPaused.value = false
  } else {
    // 暂停播放
    userPaused.value = true
    videoPlayerRef.value.pause()
    // @pause 事件会同步更新 isVideoPaused.value = true
  }
}


function handleVideoEnded() {
  if (videoPlayerRef.value) {
    videoPlayerRef.value.pause()
  }
  isVideoPaused.value = true
  streamState.value = 'paused_end'
  message.info(t('player.message.reachedEnd'))
  sendDebugLog('VIDEO_ENDED')
}

function forceDisconnect() {
  isActive = false
  wsReconnectCount.value = 0
  eventsPollingEnabled.value = false
  stopEventsPolling()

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

// ── 统一 poller 任务注册 ──
async function recalibrateClock() {
  try {
    const snapshot = await tasksApi.getSnapshot(props.taskId)
    if (snapshot?.server_time) {
      const newOffset = snapshot.server_time - Date.now()
      const drift = Math.abs(newOffset - clockOffset)
      if (drift > 500) {
        logger.info('websocket', `Clock offset recalibrated: drift=${drift}ms, new=${newOffset}ms`)
      }
      clockOffset = newOffset
    }
  } catch {
    // 静默忽略校准失败
  }
}

poller.register({
  name: 'events-poll',
  intervalMs: 2000,
  enabled: () => eventsPollingEnabled.value && showRecordsPanel.value,
  run: () => { void refreshDetectionEvents() },
})

poller.register({
  name: 'detection-buffer-prune',
  intervalMs: 5000,
  run: pruneDetectionBuffer,
})

poller.register({
  name: 'clock-calibration',
  intervalMs: 30000,
  enabled: () => isActive && !!ws && ws.readyState === WebSocket.OPEN,
  run: () => { void recalibrateClock() },
})
</script>

<style scoped>
.video-player-container {
  display: flex;
  gap: 16px;
  height: 100%;
  min-height: 0;
  overflow: hidden;
}

.video-player-container:has(.detection-records-panel) {
  height: 100%;
}

.video-player-container:not(:has(.detection-records-panel)) {
  height: 100%;
  min-height: 0;
  gap: 0;
}

.frame-container {
  flex: 1;
  min-width: 0;
  background: var(--bg-secondary, #1a1a2e);
  border-radius: 8px;
  overflow: hidden;
  position: relative;
  border: 1px solid var(--border-color, #333);
  box-shadow: inset 0 0 40px rgba(0, 0, 0, 0.15);
  display: flex;
  align-items: center;
  justify-content: center;
  background: #000;
}

.frame-container:hover :deep(.controls) {
  opacity: 1;
  transform: translateX(-50%) translateY(-5px);
}

video.video-frame {
  background-color: #000000 !important;
}

.video-frame {
  width: 100%;
  height: 100%;
  object-fit: contain;
  background: #000;
}

/* 与视频同容器、同透视：按 content-rect 把采集坐标系的框换算到 black-bar 内侧。 */
.detection-canvas {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  pointer-events: none;
  z-index: 5;
}

.playback-video {
  background: #000;
}

.detection-records-panel {
  width: 280px;
  flex-shrink: 0;
  background: var(--bg-secondary, #1a1a2e);
  border-radius: 8px;
  border: 1px solid var(--border-color, #333);
  display: flex;
  flex-direction: column;
  overflow: hidden;
  height: 100%;
}
</style>
