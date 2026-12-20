/**
 * 播放时间轴状态机。
 *
 * 设计约束（改过一次，务必保持）：
 * - **时间轴右端只有一个事实源**。实时模式右端 = 已录制时长（墙钟累计，只用于显示）；
 *   历史模式右端 = 当前 VOD 播放列表的实际时长（`frozenDuration`，由 `/videos` 汇总给出）。
 *   旧实现用 `max(墙钟, 快照)`，任务跑久了播放列表窗口滚动，两者能差出整个保留窗口，
 *   表现为进度条与可播范围对不上、点右边却播不到。
 * - **播放位置只有一个写者**：`currentGlobalTime` 只由 `<video>` 的 timeupdate 写，
 *   定时器不再参与；seek 期间由 `seekTarget` 接管显示，`seeked` 之后交还给 video。
 *   多个写者互相覆盖是"进度点左右跳动"的直接原因。
 * - 实时模式滑块恒为 100%（本来就在直播边缘），不参与任何比例计算。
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
  /**
   * 历史模式可播时长（秒）：当前 VOD 快照覆盖的播放列表总时长。
   * 进入历史、换通道、扩展快照时由 `loadHistory()` 刷新。
   */
  const frozenDuration = ref(0)
  /** 进入历史那一刻对应的绝对时间（epoch ms），供媒体时钟在换源期间保持稳定。 */
  const frozenRealTime = ref(0)

  /** 已录制总时长（墙钟累计）：只用于实时显示与"已运行"，不参与历史进度计算。 */
  const totalDuration = ref(0)
  /** 当前播放位置（秒）：只由 timeupdate 写。 */
  const currentGlobalTime = ref(0)
  /** seek 期间锁定的显示目标（秒）；非空时滑块显示它，`seeked` 后清空。 */
  const seekTarget = ref<number | null>(null)
  const isUserSeeking = ref(false)

  let runningBase: number | null = null
  let runningStartTime = 0

  const timelineMax = computed(() =>
    playMode.value === 'live' ? totalDuration.value : frozenDuration.value,
  )

  const sliderValue = computed(() => {
    const max = timelineMax.value
    if (seekTarget.value !== null && max > 0) {
      return Math.min(100, Math.max(0, (seekTarget.value / max) * 100))
    }
    if (playMode.value === 'live') return 100
    return max > 0 ? Math.min(100, Math.max(0, (currentGlobalTime.value / max) * 100)) : 0
  })

  const displayCurrentTimeStr = computed(() => {
    if (seekTarget.value !== null) return formatDuration(seekTarget.value)
    if (playMode.value === 'live') return formatDuration(totalDuration.value)
    return formatDuration(currentGlobalTime.value)
  })

  const displayMaxTimeStr = computed(() => formatDuration(timelineMax.value))

  function tick() {
    if (runningBase === null) return
    const elapsed = (Date.now() - runningStartTime) / 1000
    totalDuration.value = runningBase + elapsed
    options.onTimeUpdate(totalDuration.value)
  }

  options.poller.register({ name: 'running-clock', intervalMs: 200, run: tick })

  // 历史模式下 hls.js 的延迟控制可能抑制 timeupdate，进度点会“卡住再跳”。
  // 用同一 poller 低频兜底读 currentTime；定位/换源期间让位给 seekTarget。
  options.poller.register({
    name: 'position-sync',
    intervalMs: 200,
    enabled: () => playMode.value === 'history',
    run: () => {
      if (seekTarget.value !== null || options.isSwitching()) return
      const video = options.getVideo()
      if (video && Number.isFinite(video.currentTime)) {
        currentGlobalTime.value = video.currentTime
      }
    },
  })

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

  /** seek 期间锁定显示目标；传 null 交还给 video.currentTime。 */
  function setSeekTarget(seconds: number | null) {
    seekTarget.value = seconds
    isUserSeeking.value = seconds !== null
  }

  /**
   * 直接写入当前显示位置。
   *
   * 用于 seek 命中目标、解锁显示之前同步落点：否则解锁瞬间滑块会先用旧的
   * `currentGlobalTime` 算一次百分比（视觉上"回退一截再跳回来"）。
   */
  function setCurrentTime(seconds: number) {
    if (Number.isFinite(seconds)) currentGlobalTime.value = Math.max(0, seconds)
  }

  return {
    playMode,
    frozenDuration,
    frozenRealTime,
    totalDuration,
    currentGlobalTime,
    isUserSeeking,
    seekTarget,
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
  }
}

export function formatDuration(seconds: number): string {
  const safe = Number.isFinite(seconds) && seconds > 0 ? seconds : 0
  const h = Math.floor(safe / 3600)
  const m = Math.floor((safe % 3600) / 60)
  const s = Math.floor(safe % 60)
  const parts = [m, s].map(v => v.toString().padStart(2, '0'))
  if (h > 0) parts.unshift(h.toString())
  return parts.join(':')
}

export type PlaybackTimeline = ReturnType<typeof usePlaybackTimeline>
