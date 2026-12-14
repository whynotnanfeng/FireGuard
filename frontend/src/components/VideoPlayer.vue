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
import { useTaskStore } from '@/stores/task'
import { tasksApi, type DetectionRecord } from '@/api/tasks'
import { logger } from '@/utils/logger'
import { diagLogger } from '@/utils/diagLogger'
import { useDetectionFeed } from '@/composables/useDetectionFeed'
import { useMediaClock } from '@/composables/useMediaClock'
import { useDetectionBuffer } from '@/composables/useDetectionBuffer'
import { useLiveDrift } from '@/composables/useLiveDrift'
import { usePlayerPoller } from '@/composables/usePlayerPoller'
import { usePlaybackTimeline } from '@/composables/usePlaybackTimeline'
import { useChannelState } from '@/composables/useChannelState'
import { useHistoricalDetection } from '@/composables/useHistoricalDetection'
import { useDetectionStale } from '@/composables/useDetectionStale'
import { useDetectionRenderer } from '@/composables/useDetectionRenderer'
import { useSeekController } from '@/composables/useSeekController'
import { usePlayerSocket, type StreamState } from '@/composables/usePlayerSocket'
import { useHlsSource } from '@/composables/useHlsSource'
import { useHistoryLoader } from '@/composables/useHistoryLoader'
import { useVideoElementEvents } from '@/composables/useVideoElementEvents'
import { usePlayerBootstrap } from '@/composables/usePlayerBootstrap'
import PlayerStatusOverlay from '@/components/player/PlayerStatusOverlay.vue'
import PlayerFrameOverlay from '@/components/player/PlayerFrameOverlay.vue'
import PlayerControls from '@/components/player/PlayerControls.vue'
import PlayerTimeline from '@/components/player/PlayerTimeline.vue'
import DetectionEventsPanel from '@/components/DetectionEventsPanel.vue'
import { t } from '@/i18n/zh-CN'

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
// 双光任务的 IR/RGB 未必同轴配准，框统一使用 RGB 坐标；这类任务实时观看走
// 服务端烧框流，避免把 RGB 框叠到未配准的 IR 画面上。单光任务仍走原始流 +
// 前端叠框（画质/延迟更好，坐标换算已用 4:3 源 + 1280x720 检测帧验证对齐）。
const currentTaskForWatch = computed(() => taskStore.tasks.find((task) => task.id === props.taskId))
const dualLightWatch = computed(() => currentTaskForWatch.value?.input_types?.includes('ir') ?? false)

let isActive = true
let lastDetectionMessageTime = Date.now()

let isSwitchingStream = false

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

const firstSessionStartTime = ref<number | null>(null)
const sessionStartTime = ref<number>(0)
const sessionMap = ref<Array<{ index: number; start_offset_sec: number; start_abs_time_ms: number }>>([])

let clockOffset = 0

const mediaClock = useMediaClock({
  getVideo: () => videoPlayerRef.value,
  getHls: () => hlsSource.getHls(),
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
  getHls: () => hlsSource.getHls(),
  playMode,
  isVideoPaused,
  isUserSeeking,
})

const { detectionBuffer, lastValidRecord, pruneDetectionBuffer } = useDetectionBuffer(playMode, () => clockOffset)

const pendingRecords = ref<DetectionRecord[]>([])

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

// 历史录像信息：时长、会话映射与首帧绝对时间。
const { loadHistory } = useHistoryLoader({
  getTaskId: () => props.taskId,
  playMode,
  totalDuration,
  firstSessionStartTime,
  sessionStartTime,
  sessionMap,
  records,
  onDebug: sendDebugLog,
})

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
  isWsOpen: () => socket.isOpen(),
  getWsReadyState: () => socket.getWs()?.readyState,
  reconnect: () => { void socket.connect() },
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
  isOverlayEnabled: () => playMode.value === 'live' && hlsSource.watchMode.value === 'raw',
  onEmitAbsoluteTime: (time) => emit('playback-absolute-time', time),
  onEvaluateStale: evaluateDetectionStale,
})

const { currentChannel, currentTask, isDualStream, toggleChannel, liveStreamUrl, vodStreamUrl } = useChannelState({
  taskId: props.taskId,
  videoRef: videoPlayerRef,
  getHls: () => hlsSource.getHls(),
  setSwitching: (value) => { isSwitchingStream = value },
  resetCalibration: renderer.resetCalibration,
  clearLastValidRecord: () => { lastValidRecord.value = null },
  getPlayMode: () => playMode.value,
  // 单光走原始流 + 前端叠框；双光走服务端烧框，规避 IR 未配准导致的框偏移。
  isRawWatch: () => !dualLightWatch.value,
  reloadSource: (time) => { void hlsSource.initHls(time) },
  onChannelSwap: (channel, time) => {
    // 换通道后旧框属于上一条流，先清掉，等新流的检测批次到达再画。
    renderer.resetOverlay()
    detectionFrameSize.value = null
    sendDebugLog('CHANNEL_SWAP', { channel, time })
  },
})

// HLS 播放源：创建、换源、销毁与错误恢复。
const hlsSource = useHlsSource({
  getTaskId: () => props.taskId,
  getVideo: () => videoPlayerRef.value,
  isActive: () => isActive,
  playMode,
  streamState,
  errorMsg,
  currentTask,
  frozenDuration,
  totalDuration,
  pendingSeekSeconds,
  lastValidRecord,
  userPaused,
  isVideoPaused,
  isVideoActuallyPlaying,
  firstSessionStartTime,
  sessionStartTime,
  detectionFrameSize,
  isDetectionStale,
  isSwitching: () => isSwitchingStream,
  setSwitching: (value) => { isSwitchingStream = value },
  setSkipPlayModeWatchInit: (value) => { skipPlayModeWatchInit = value },
  liveStreamUrl,
  vodStreamUrl,
  loadHistory: () => { void loadHistory() },
  fetchHistoricalRecords,
  seekToLiveAndPlay,
  stopLiveDriftCorrection,
  resetMediaClock,
  stopRunningSecondsCounter,
  resetCalibration: renderer.resetCalibration,
  resetFirstFrame: renderer.resetFirstFrame,
  resetOverlay: renderer.resetOverlay,
  sendDebugLog,
})

// WebSocket 连接与消息状态机：票据、重连、检测批次与任务状态推送。
const socket = usePlayerSocket({
  getTaskId: () => props.taskId,
  getWsUrl: () => props.wsUrl,
  isActive: () => isActive,
  setActive: (value) => { isActive = value },
  streamState,
  errorMsg,
  retryAttempt,
  retryMax,
  eventsPollingEnabled,
  playMode,
  detectionBuffer,
  pendingRecords,
  detectionFrameSize,
  records,
  currentTask,
  lastConfirmedPlayingTime,
  getClockOffset: () => clockOffset,
  setClockOffset: (value) => { clockOffset = value },
  getLastDetectionMessageTime: () => lastDetectionMessageTime,
  setLastDetectionMessageTime: (value) => { lastDetectionMessageTime = value },
  isRunningSeconds,
  startRunningSecondsCounter,
  freezeRecordingClock,
  stopEventsPolling,
  refreshDetectionEvents,
  pruneDetectionBuffer,
  initHls: (seek, override) => { void hlsSource.initHls(seek, override) },
  loadHistory: () => { void loadHistory() },
  getHls: () => hlsSource.getHls(),
  getVideo: () => videoPlayerRef.value,
  preferAnnotated: () => dualLightWatch.value,
  seekToLiveAndPlay,
  onClose: () => emit('close'),
  onStatusChange: (status) => emit('status-change', status),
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
  initHls: hlsSource.initHls,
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

// `<video>` 事件与播放/暂停控制。
const {
  onVideoError,
  onVideoPlaying,
  onVideoSeeked,
  onVideoPause,
  onVideoWaiting,
  onTimeUpdate,
  handleUnifiedPlayPause,
  handleVideoEnded,
} = useVideoElementEvents({
  getTaskId: () => props.taskId,
  getVideo: () => videoPlayerRef.value,
  getHls: () => hlsSource.getHls(),
  streamState,
  isMuted,
  isVideoPaused,
  isVideoActuallyPlaying,
  lastConfirmedPlayingTime,
  userPaused,
  pausedAtSeconds,
  playMode,
  frozenDuration,
  currentGlobalTime,
  isUserSeeking,
  isSwitching: () => isSwitchingStream,
  setSwitching: (value) => { isSwitchingStream = value },
  detectionBuffer,
  clearLastValidRecord: () => { lastValidRecord.value = null },
  startLiveDriftCorrection,
  stopLiveDriftCorrection,
  startRenderer: renderer.start,
  initHls: () => { void hlsSource.initHls() },
  offsetToAbsTime,
  getLastFetchTime,
  loadHistoricalBoxes,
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


// 历史模式下滑动窗口的边界由 useHistoricalDetection 维护，这里只读。

// 挂载热启动：快照 → 实时/历史分支 → 首帧数据预载。
const bootstrap = usePlayerBootstrap({
  getTaskId: () => props.taskId,
  taskStore: { tasks: taskStore.tasks },
  setActive: (value) => { isActive = value },
  startPoller: poller.start,
  records,
  detectionBuffer,
  detectionFrameSize,
  streamState,
  errorMsg,
  playMode,
  frozenDuration,
  totalDuration,
  firstSessionStartTime,
  sessionStartTime,
  getClockOffset: () => clockOffset,
  setClockOffset: (value) => { clockOffset = value },
  startRunningSecondsCounter,
  isRunningSeconds,
  armUnifiedReadyTimeout: socket.armUnifiedReadyTimeout,
  initHls: (seek, override) => { void hlsSource.initHls(seek, override) },
  preferAnnotated: () => dualLightWatch.value,
  connect: () => { void socket.connect() },
  loadHistory,
  loadHistoricalBoxes,
  refreshDetectionEvents,
  setSkipPlayModeWatchInit: (value) => { skipPlayModeWatchInit = value },
  startRenderer: renderer.start,
  sendDebugLog,
})

onMounted(async () => {
  isActive = true
  poller.start()
  diagLogger.setTaskId(props.taskId)
  diagLogger.log('DIAG-MOUNT', JSON.stringify({ taskId: props.taskId }))
  sendDebugLog('COMPONENT_MOUNTED')
  await bootstrap.run()
})
watch(streamState, (newState) => {
  if (newState === 'running' && !hlsSource.getHls() && videoPlayerRef.value) {
    sendDebugLog('STATE_RECOVERY_INIT')
    void hlsSource.initHls()
  }
})

onUnmounted(() => {
  try {
    isActive = false
    socket.dispose()
    socket.forceDisconnect()
    hlsSource.destroyPlayer()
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
    socket.forceDisconnect()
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
    hlsSource.resetPendingSeek()
    lastSeekTarget.value = null
    userPaused.value = false
    pausedAtSeconds.value = null
    frozenDuration.value = 0
    cancelPendingSeek()
    invalidateSeek()
    hlsSource.destroyPlayer()
    void socket.connect()
    void loadHistory()
    void hlsSource.initHls()
  }
})

watch(() => currentTask.value?.status, (status) => {
  // 任务重新运行时，如果 streamState 不在 running 状态或 WebSocket 未连接，则重连。
  const shouldReconnect = status === 'running' && (
    streamState.value === 'paused_end' ||
    streamState.value === 'exception' ||
    !socket.isOpen()
  )
  if (shouldReconnect) {
    hlsSource.destroyPlayer()
    socket.forceDisconnect()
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
    void socket.connect()
    void hlsSource.initHls()
  }
})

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
  enabled: () => isActive && socket.isOpen(),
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
