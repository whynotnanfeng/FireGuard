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
import { useLowLatencyPlayer, type LowLatencyPlayer } from '@/composables/useLowLatencyPlayer'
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
// 观看通道类型由后端决定：默认烧框流（画面与框同源同帧，不需要前端对齐时间）；
// 只有后端显式开启原始录制并声明 watch_mode=raw 时，前端才叠框。
const serverWatchMode = ref<'raw' | 'annotated'>('annotated')

let isActive = true
let lastDetectionMessageTime = Date.now()

let isSwitchingStream = false

/**
 * 低延迟实时观看状态：`idle` = 未使用；`connecting`/`playing` = 使用 WS-fMP4(MSE) 通道；
 * `fallback` = 已回退 HLS 直播窗口（记录原因，下一次进入实时会重新尝试）。
 */
const llState = ref<'idle' | 'connecting' | 'playing' | 'fallback'>('idle')
const llChannel = ref<'rgb' | 'ir'>('rgb')
const llActive = computed(() =>
  playMode.value === 'live' && (llState.value === 'connecting' || llState.value === 'playing'))
let ll: LowLatencyPlayer | null = null

const eventsPollingEnabled = ref(false)

// ── 时间轴状态（总时长、播放位置、实时/历史模式、滑块比例）──
const {
  playMode,
  frozenDuration,
  frozenRealTime,
  totalDuration,
  currentGlobalTime,
  isUserSeeking,
  timelineMax,
  sliderValue,
  displayCurrentTimeStr,
  displayMaxTimeStr,
  startRunningSecondsCounter,
  stopRunningSecondsCounter,
  isRunningSeconds,
  freezeRecordingClock,
  setSeekTarget,
  setCurrentTime,
  seekTarget,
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
  getLiveTransport: () => (llActive.value ? 'll' : 'hls'),
  getLowLatencyAbsTime: () => ll?.getDisplayedAbsMs() ?? 0,
})
const { offsetToAbsTime, absToOffsetTime, getVideoAbsTime, cachedBufferDelay, lastAbsTimeSource, reset: resetMediaClock } = mediaClock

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

// 历史录像信息：时长、会话映射与首帧绝对时间（按当前通道汇总）。
const { loadHistory } = useHistoryLoader({
  getTaskId: () => props.taskId,
  getChannel: () => historyChannelName(),
  playMode,
  frozenDuration,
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
  // 实时：低延迟通道（干净帧）或 HLS 原始流都需要前端叠框；历史回放播的是烧框证据流。
  isOverlayEnabled: () => playMode.value === 'live'
    && (llActive.value || hlsSource.watchMode.value === 'raw'),
  // 低延迟通道的画面时间由分片 meta 映射得到，容差放宽到 320ms、旧框保留 800ms。
  getOverlayToleranceMs: () => (llActive.value ? 320 : 150),
  getOverlayHoldMs: () => (llActive.value ? 800 : 400),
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
  // 只有后端声明 raw 时才走原始流 + 前端叠框；默认烧框流。
  isRawWatch: () => serverWatchMode.value === 'raw',
  // 实时换通道：追直播边缘，不能沿用另一条流的播放位置。
  seekToLive: () => { seekToLiveAndPlay() },
  // 历史换通道：先记下新通道按绝对时间换算出的偏移，再重建 VOD 源。
  reloadSource: (absMs) => { void reloadChannelHistory(absMs) },
  // 换通道前用旧通道的 session_map 把播放位置换成绝对时间。
  getCurrentAbsTime: () => offsetToAbsTime(videoPlayerRef.value?.currentTime ?? 0),
  onChannelSwap: (channel, time) => {
    resetChannelAnchors()
    sendDebugLog('CHANNEL_SWAP', { channel, time })
  },
  // 低延迟直播模式下切换通道：停旧通道 MSE/WS 并按新通道重启，不依赖 hls 实例。
  isLowLatency: () => llActive.value,
  restartLowLatency: (channel) => {
    void startLivePlayback(true, channel)
  },
})

/** 当前通道的播放列表名：历史汇总与 VOD 快照都按它取，两条通道时长/会话映射不同。 */
function historyChannelName(): string {
  return currentChannel.value === 'ir' ? 'ir_annotated' : 'annotated'
}

/** 换通道必须清掉上一条流的时间锚点与检测数据，否则框与进度条都会串通道。 */
function resetChannelAnchors() {
  firstSessionStartTime.value = null
  sessionStartTime.value = 0
  sessionMap.value = []
  detectionBuffer.value = []
  lastValidRecord.value = null
  detectionFrameSize.value = null
  setSeekTarget(null)
  renderer.resetOverlay()
  resetMediaClock()
}

async function reloadChannelHistory(absMs: number) {
  resetChannelAnchors()
  await loadHistory()
  // 两条通道的播放列表起点不同：用新通道的 session_map 把绝对时间换成偏移。
  const targetSeconds = absToOffsetTime(absMs)
  // 先锁住滑块显示目标，避免换源期间进度点停在旧通道的数值上再突然跳。
  setSeekTarget(targetSeconds > 0 ? targetSeconds : null)
  await hlsSource.initHls(targetSeconds)
}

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
  // 定位重试结束（成功或放弃）后才放开进度条锁定；先同步到视频实际落点，避免闪回旧位置。
  onSeekSettled: (actualSeconds?: number) => {
    if (actualSeconds !== undefined) setCurrentTime(actualSeconds)
    setSeekTarget(null)
  },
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
  initHls: (seek, override) => { void initLiveOrHls(seek, override) },
  getHls: () => hlsSource.getHls(),
  getVideo: () => videoPlayerRef.value,
  setWatchMode: (mode) => { serverWatchMode.value = mode },
  seekToLiveAndPlay,
  onClose: () => emit('close'),
  onStatusChange: (status) => emit('status-change', status),
  onResumeToLive: () => { returnToLive() },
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
  timelineMax,
  setSeekTarget,
  setCurrentTime,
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
  initHls: initLiveOrHls,
  stopLowLatency: () => { stopLowLatency() },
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

// ── 低延迟实时观看（WS-fMP4 + MSE；HLS 只负责录像与历史回放）──
ll = useLowLatencyPlayer({
  getTaskId: () => props.taskId,
  getWsUrl: () => props.wsUrl,
  getVideo: () => videoPlayerRef.value,
  isActive: () => isActive,
  getChannel: () => (currentChannel.value === 'ir' ? 'ir' : 'rgb'),
  onFirstFrame: () => {
    llState.value = 'playing'
    streamState.value = 'running'
    isVideoActuallyPlaying.value = true
    lastConfirmedPlayingTime.value = Date.now()
    renderer.start()
  },
  onFallback: () => {
    // 低延迟通道不可用（WS 断开/MSE 不支持）：清理后回退 HLS 直播窗口（烧框流）。
    llState.value = 'fallback'
    logger.warn('stream', '低延迟观看不可用，已回退 HLS 直播窗口', { taskId: props.taskId })
    streamState.value = 'connecting'
    void hlsSource.initHls()
  },
})

/** 停掉低延迟通道（进入历史/卸载/切回 HLS 前调用）。幂等。 */
function stopLowLatency() {
  if (llState.value !== 'idle') {
    ll?.stop()
    llState.value = 'idle'
  }
}

/**
 * 开始（或重启）实时低延迟观看：干净帧 + 前端按媒体时钟叠框，延迟约 0.3–0.6s。
 * MSE 不支持或低延迟通道不可用时自动回退 HLS 直播窗口。
 */
async function startLivePlayback(restart = false, channel?: 'rgb' | 'ir') {
  if (!isActive || playMode.value !== 'live') return
  const target = channel ?? (currentChannel.value === 'ir' ? 'ir' : 'rgb')
  if (!restart && llActive.value && llChannel.value === target) return
  if (!ll || !ll.isSupported()) {
    llState.value = 'idle'
    await hlsSource.initHls()
    return
  }
  // 同一 <video> 不能同时挂 MSE 与 hls.js：切到低延迟前先彻底销毁 HLS 播放器。
  cancelPendingSeek()
  invalidateSeek()
  hlsSource.destroyPlayer()
  detectionBuffer.value = []
  lastValidRecord.value = null
  renderer.resetOverlay()
  userPaused.value = false
  pausedAtSeconds.value = null
  llChannel.value = target
  llState.value = 'connecting'
  streamState.value = 'connecting'
  await ll.start(target)
}

/**
 * 统一入口：实时模式（无定位参数）走低延迟通道；历史/指定 seek 走 HLS。
 * 供启动引导、WebSocket 状态推送、进度条、视频事件与手动播放入口共用。
 */
function initLiveOrHls(seekToSeconds?: number, overrideUrl?: string): Promise<void> {
  if (playMode.value === 'live' && seekToSeconds === undefined && !overrideUrl) {
    return startLivePlayback()
  }
  stopLowLatency()
  return hlsSource.initHls(seekToSeconds, overrideUrl)
}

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
  setSeekTarget,
  setCurrentTime,
  getSeekTarget: () => seekTarget.value,
  isSeekPending: () => hlsSource.isSeekPending(),
  isSwitching: () => isSwitchingStream,
  setSwitching: (value) => { isSwitchingStream = value },
  detectionBuffer,
  clearLastValidRecord: () => { lastValidRecord.value = null },
  startLiveDriftCorrection,
  stopLiveDriftCorrection,
  startRenderer: renderer.start,
  initHls: () => { void initLiveOrHls() },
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
  // 视频已经能播时，模型初始化不能再用全屏遮罩挡住画面；
  // 检测状态改由右上角小徽标提示（PlayerFrameOverlay 内）。
  if (streamState.value === 'model_loading') {
    const video = videoPlayerRef.value
    if (video && video.readyState >= 2 && isVideoActuallyPlaying.value) return false
  }
  // 重连只影响检测数据通道（WS）；HLS 画面仍在正常播放时不能用“网络不稳定”
  // 全屏遮罩盖住画面——WS 断开可能是暂时的或与画面无关，检测过期另有右上角小徽标提示。
  if (streamState.value === 'recovering') {
    const video = videoPlayerRef.value
    if (video && video.readyState >= 2 && isVideoActuallyPlaying.value) return false
  }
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
  initHls: (seek, override) => { void initLiveOrHls(seek, override) },
  setWatchMode: (mode) => { serverWatchMode.value = mode },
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
  if (newState === 'running' && !hlsSource.getHls() && !llActive.value && videoPlayerRef.value) {
    sendDebugLog('STATE_RECOVERY_INIT')
    void initLiveOrHls()
  }
})

onUnmounted(() => {
  try {
    isActive = false
    socket.dispose()
    socket.forceDisconnect()
    stopLowLatency()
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
    stopLowLatency()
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
    setSeekTarget(null)
    hlsSource.resetPendingSeek()
    userPaused.value = false
    pausedAtSeconds.value = null
    frozenDuration.value = 0
    cancelPendingSeek()
    invalidateSeek()
    stopLowLatency()
    llState.value = 'idle'
    hlsSource.destroyPlayer()
    void socket.connect()
    void loadHistory()
    void initLiveOrHls()
  }
})

/**
 * 任务停止后再次「执行」（续存）时回到实时观看。
 *
 * 停止瞬间播放器会进入 paused_end / 历史模式，进度条与画面都停在上一轮录像；
 * 续存后必须清掉历史快照与定位锁定，重新挂实时短窗口流并追到直播边缘，
 * 否则会一直回放上一轮的录像、进度条也停在旧的起点状态。
 */
function returnToLive() {
  if (!isActive) return
  // 任务重新执行后回到实时：历史快照与暂停态都要清掉，否则滑块会留在旧位置。
  cancelPendingSeek()
  invalidateSeek()
  playMode.value = 'live'
  frozenDuration.value = 0
  frozenRealTime.value = 0
  setSeekTarget(null)
  setCurrentTime(0)
  userPaused.value = false
  pausedAtSeconds.value = null
  detectionBuffer.value = []
  lastValidRecord.value = null
  pendingRecords.value = []
  resetDetectionStale()
  resetChannelAnchors()
  stopLowLatency()
  hlsSource.destroyPlayer()
  // 重新计时：实时右端 = 历史累计运行时长 + 本次会话已运行秒数，必须从最新快照取
  // cumulative_running_seconds / session_start_time；否则停止后计时器一直停着，
  // 续执行后会停在旧值或只剩新会话几秒。
  stopRunningSecondsCounter()
  startRunningSecondsCounter(currentTask.value?.cumulative_running_seconds || 0)
  const taskId = props.taskId
  tasksApi.getSnapshot(taskId).then((snapshot) => {
    if (!isActive || playMode.value !== 'live') return
    const taskData = snapshot?.task
    const baseSeconds = taskData?.cumulative_running_seconds ?? currentTask.value?.cumulative_running_seconds ?? 0
    const sessionStart = taskData?.session_start_time ?? currentTask.value?.session_start_time
    if (sessionStart) {
      const sessionStartMs = new Date(sessionStart).getTime()
      sessionStartTime.value = sessionStartMs
      startRunningSecondsCounter(baseSeconds + Math.max(0, (Date.now() - sessionStartMs) / 1000))
    } else {
      startRunningSecondsCounter(baseSeconds)
    }
  }).catch(() => {})
  // 不清空 records.value — 续存模式下保留历史记录
  if (!socket.isOpen()) void socket.connect()
  void startLivePlayback(true)
}

watch(() => currentTask.value?.status, (status) => {
  if (status !== 'running') return
  // 任务重新运行时，若仍停在历史/暂停画面或连接已断，则统一回到实时。
  const shouldReturnLive = playMode.value === 'history'
    || streamState.value === 'paused_end'
    || streamState.value === 'exception'
    || !socket.isOpen()
  if (shouldReturnLive) {
    returnToLive()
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
