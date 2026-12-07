/**
 * 播放时间轴状态机：已录制总时长、当前播放位置、实时/历史模式与滑块比例。
 *
 * 关键约束（与五位一体同步相关）：
 * - totalDuration 代表“已录制总时长”，不受 playMode 影响，持续递增；
 *   历史模式靠它让“当前位置/总时长”的比例随时间相对变化。
 * - 时间轴右端在实时模式等于 totalDuration，在历史模式取 max(totalDuration, frozenDuration)，
 *   任务仍在录像时继续增长，而不是被进入历史那一刻永久冻结。
 * - 用户主动暂停时停在暂停位置；总时长继续增长，比例自然从 1/1 变成 1/3、1/4。
 */
import { computed, ref } from 'vue'
import type { PollerLike } from './usePlayerPoller'

export interface PlaybackTimelineOptions {
  poller: PollerLike
  getVideo: () => HTMLVideoElement | null
  isSwitching: () => boolean
  isUserPaused: () => boolean
  getPausedAtSeconds: () => number | null
  onTimeUpdate: (totalSeconds: number) => void
  /** 录像停止（任务终止/异常）时回调，组件用它把右端收尾到磁盘真实时长。 */
  onFreezeRecording: () => void
}

export function usePlaybackTimeline(options: PlaybackTimelineOptions) {
  const playMode = ref<'live' | 'history'>('live')
  // 历史模式下“当前快照末端”（可播放的最大位置）。进入历史时冻结，
  // 需要拖到更新的录像时由 refreshSnapshotAndSeek() 扩大。
  const frozenDuration = ref(0)
  const frozenRealTime = ref(0)

  const totalDuration = ref(0)
  const currentGlobalTime = ref(0)
  const isUserSeeking = ref(false)

  // 从实时切历史时，用户点击的位置要立刻反映在滑块上。
  // 存秒数而不是百分比：历史模式下总时长（已录制时长）还在增长，
  // 按百分比回算会让滑块慢慢漂移，观感像“先跳一下再回去”。
  const pendingSeekSeconds = ref<number | null>(null)
  // 最近一次点击/拖拽的目标秒数，松手后用它决定是否需要扩大历史快照。
  const lastSeekTarget = ref<number | null>(null)

  let runningBase: number | null = null
  let runningStartTime = 0

  const timelineMax = computed(() => {
    if (playMode.value === 'live') return totalDuration.value
    return Math.max(totalDuration.value, frozenDuration.value)
  })

  const sliderValue = computed(() => {
    if (pendingSeekSeconds.value !== null && timelineMax.value > 0) {
      return Math.min(100, (pendingSeekSeconds.value / timelineMax.value) * 100)
    }
    if (playMode.value === 'live') {
      if (options.isUserPaused() && options.getPausedAtSeconds() !== null && totalDuration.value > 0) {
        return Math.min(100, (options.getPausedAtSeconds()! / totalDuration.value) * 100)
      }
      return 100
    }
    const max = timelineMax.value
    return max > 0 ? Math.min(100, (currentGlobalTime.value / max) * 100) : 0
  })

  const displayCurrentTimeStr = computed(() => {
    if (playMode.value === 'live') {
      if (options.isUserPaused() && options.getPausedAtSeconds() !== null) {
        return formatDuration(options.getPausedAtSeconds()!)
      }
      return formatDuration(totalDuration.value)
    }
    return formatDuration(currentGlobalTime.value)
  })

  const displayMaxTimeStr = computed(() => formatDuration(timelineMax.value))

  function tick() {
    if (runningBase === null) return
    const elapsed = (Date.now() - runningStartTime) / 1000
    totalDuration.value = runningBase + elapsed
    options.onTimeUpdate(totalDuration.value)
    const video = options.getVideo()
    const pausedAt = options.getPausedAtSeconds()
    if (playMode.value === 'live' && video && !isUserSeeking.value && !options.isSwitching()) {
      currentGlobalTime.value = options.isUserPaused() && pausedAt !== null ? pausedAt : video.currentTime
    }
  }

  options.poller.register({ name: 'running-clock', intervalMs: 200, run: tick })

  function startRunningSecondsCounter(baseSeconds: number) {
    runningBase = baseSeconds
    runningStartTime = Date.now()
    totalDuration.value = baseSeconds
  }

  function stopRunningSecondsCounter() {
    runningBase = null
  }

  function isRunningSeconds(): boolean {
    return runningBase !== null
  }

  // 任务停止/异常：录像不再增长，时间轴右端改用磁盘上的真实总时长收尾。
  function freezeRecordingClock() {
    if (runningBase === null) return
    stopRunningSecondsCounter()
    options.onFreezeRecording()
  }

  return {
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
  }
}

export function formatDuration(seconds: number): string {
  const h = Math.floor(seconds / 3600)
  const m = Math.floor((seconds % 3600) / 60)
  const s = Math.floor(seconds % 60)
  const parts = [m, s].map(v => v.toString().padStart(2, '0'))
  if (h > 0) parts.unshift(h.toString())
  return parts.join(':')
}

export type PlaybackTimeline = ReturnType<typeof usePlaybackTimeline>
