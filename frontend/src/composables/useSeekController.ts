/**
 * 进度条与“实时 ↔ 历史”切换状态机。
 *
 * 约束（都是踩过的坑，改动时务必保持）：
 * - **点击位置按百分比传递**。实时模式的时间轴右端是墙钟累计时长，历史模式右端是
 *   播放列表实际时长，两者可能不等（长跑裁剪、续存累计）。如果在实时模式下先按
 *   墙钟算出秒数再带进历史，滑块会落在点击位置之前/之后。所以实时 → 历史只记
 *   `percent`，等 `loadHistory()` 拿到历史时长后再换算成秒数，保证滑块停在点击处。
 * - **历史模式内跳转只改 `video.currentTime`，不重建播放器**。重建会把 currentTime
 *   先打回 0，表现就是"进度条回退一段然后才到定位位置"。
 * - **seek 期间由 `setSeekTarget` 锁定滑块显示**，`seeked` 之后才交还给 `video.currentTime`；
 *   松手就放开会让 timeupdate 用"还在路上的位置"覆盖目标，滑块先回退再跳回。
 * - 只有用户明确拖到最右端（≥99.5%）且任务仍在录制时，才扩展一次快照；快照没变长
 *   时绝不重建播放源。
 * - 所有异步流程带自增序号：返回后序号已变说明用户又操作了，本次结果必须丢弃。
 */
import { type Ref } from 'vue'
import { message } from 'ant-design-vue'
import { logger } from '@/utils/logger'
import { tasksApi, type Task } from '@/api/tasks'
import type { DetectionBufferEntry } from './useDetectionBuffer'

interface SeekValidator {
  timestamp: number
  boxes: any[]
}

export interface SeekControllerOptions {
  getTaskId: () => string
  getVideo: () => HTMLVideoElement | null
  playMode: Ref<'live' | 'history'>
  /** 历史模式可播时长（播放列表实际时长），时间轴右端的唯一来源。 */
  frozenDuration: Ref<number>
  frozenRealTime: Ref<number>
  totalDuration: Ref<number>
  timelineMax: Ref<number>
  /** seek 期间锁定滑块显示目标；传 null 交还给 video。 */
  setSeekTarget: (seconds: number | null) => void
  /** 直接同步当前显示位置（避免解锁瞬间闪回旧位置）。 */
  setCurrentTime: (seconds: number) => void
  detectionBuffer: Ref<DetectionBufferEntry[]>
  lastValidRecord: Ref<SeekValidator | null>
  userPaused: Ref<boolean>
  pausedAtSeconds: Ref<number | null>
  getFirstSessionStartTime: () => number | null
  getCurrentTask: () => Task | undefined
  offsetToAbsTime: (offsetSec: number) => number
  isRunningSeconds: () => boolean
  loadHistoricalBoxes: (startMs: number, endMs: number) => Promise<void>
  loadHistory: () => Promise<void>
  initHls: (seekToSeconds?: number, overrideUrl?: string) => Promise<void>
  startRunningSecondsCounter: (baseSeconds: number) => void
  resetMediaClock: () => void
  resetDetectionStale: () => void
  refreshDetectionEvents: () => void | Promise<void>
  refreshRecords: () => Promise<void>
  setSwitching: (value: boolean) => void
  resetFirstFrame: () => void
  resetEmittedAbsoluteTime: () => void
  setSkipPlayModeWatchInit: (value: boolean) => void
  sendDebugLog: (eventType: string, details?: Record<string, unknown>) => void
  /** 进入历史前停掉低延迟直播（MSE/WS），避免与 HLS 播放器争用同一 video 元素。 */
  stopLowLatency?: () => void
}

export function useSeekController(options: SeekControllerOptions) {
  // 每次跳转递增，异步结果据此判定是否已过期。
  let switchSeq = 0
  // 最近一次点击/拖拽的百分比（松手后据此决定是否扩展快照）。
  let lastPercent: number | null = null
  // 实时 → 历史的防抖：拖拽期间不反复重建播放源。
  let liveSeekTimer: number | null = null

  function invalidate() {
    switchSeq++
  }

  function cancelPendingSeek() {
    if (liveSeekTimer !== null) {
      clearTimeout(liveSeekTimer)
      liveSeekTimer = null
    }
  }

  /** 目标不能超出当前快照末端；否则播放器会被拉回可播边界，滑块与画面脱节。 */
  function clampToSnapshot(target: number): number {
    const max = options.frozenDuration.value
    if (!(max > 0)) return Math.max(0, target)
    return Math.min(Math.max(0, target), Math.max(0, max - 0.2))
  }

  /** 当前快照下某百分比对应的可播秒数（同时受 video.duration 约束）。 */
  function percentToSeconds(percent: number): number {
    const pct = Math.max(0, Math.min(100, percent))
    let target = clampToSnapshot((pct / 100) * options.frozenDuration.value)
    const video = options.getVideo()
    if (video && video.duration && Number.isFinite(video.duration) && video.duration > 0) {
      target = Math.min(target, Math.max(0, video.duration - 0.1))
    }
    return Math.max(0, target)
  }

  /** 实时 → 历史：先按当前通道汇总播放列表，再重建播放源并跳到目标百分比对应的位置。 */
  async function enterHistoryByPercent(percent: number) {
    const seq = ++switchSeq
    options.stopLowLatency?.()
    options.setSwitching(true)
    options.resetDetectionStale()
    options.setSkipPlayModeWatchInit(true)
    options.playMode.value = 'history'
    options.userPaused.value = false
    options.pausedAtSeconds.value = null

    const video = options.getVideo()
    if (video) video.pause()

    logger.info('playback', 'Entering history mode from live', {
      taskId: options.getTaskId(),
      percent,
    })

    // 历史右端与可播范围都来自播放列表汇总，必须先拿它再换算目标秒数。
    await options.loadHistory()
    if (seq !== switchSeq) return

    const target = percentToSeconds(percent)
    options.setSeekTarget(target)
    options.setCurrentTime(target)
    options.frozenRealTime.value = options.offsetToAbsTime(target)

    const targetPhysicalTimeMs = Math.floor(options.frozenRealTime.value)
    // 三层 fallback 确保 historyStartMs 始终有效。
    const historyStartMs = options.getFirstSessionStartTime()
      || (options.getCurrentTask()?.session_start_time ? new Date(options.getCurrentTask()!.session_start_time!).getTime() : null)
      || (targetPhysicalTimeMs - options.frozenDuration.value * 1000)
      || (targetPhysicalTimeMs - 3600000)

    // 旧通道/旧会话的框不能带到新位置：先清空再按区间重拉。
    options.detectionBuffer.value = []
    options.lastValidRecord.value = null
    // 历史框并行拉取，不阻塞首帧：旧实现 await 它之后才 initHls，
    // 网络稍慢就会出现"点完进度条画面卡住才动"。
    void options.loadHistoricalBoxes(historyStartMs, options.frozenRealTime.value)

    await options.initHls(target)
    // 兜底：换源后若 12 秒仍没收到定位完成的 seeked（分片迟迟未就绪），放开显示，
    // 否则滑块会永久停在目标位置、与画面脱节。
    window.setTimeout(() => {
      if (seq === switchSeq) options.setSeekTarget(null)
    }, 12000)
  }

  /** 历史模式内跳转：只改播放位置，不重建播放器。 */
  function seekInHistoryByPercent(percent: number) {
    const target = percentToSeconds(percent)
    const video = options.getVideo()
    options.setSeekTarget(target)
    options.setCurrentTime(target)
    if (video) {
      video.currentTime = target
      if (!options.userPaused.value) video.play().catch(() => {})
    }
    options.detectionBuffer.value = []
    options.lastValidRecord.value = null
    const targetMs = Math.floor(options.offsetToAbsTime(target))
    void options.loadHistoricalBoxes(targetMs - 10000, targetMs + 60000)
  }

  /**
   * 用户把滑块拖到了最右端且任务仍在录制：重新汇总一次播放列表。
   * 只有播放列表真的变长（有新分片落盘）才重建播放源；没变长就保持当前位置，
   * 避免"拖到末端→整源重载→进度点跳一下"的抖动。
   */
  async function extendSnapshot(percent: number) {
    const seq = ++switchSeq
    const before = options.frozenDuration.value
    const video = options.getVideo()
    if (video) video.pause()

    await options.loadHistory()
    if (seq !== switchSeq) return

    const after = options.frozenDuration.value
    if (!(after > before + 0.3)) {
      // 没有新录像：退回当前快照末端继续播放，不重建源。
      seekInHistoryByPercent(Math.min(percent, 99.5))
      return
    }

    options.setSwitching(true)
    const target = percentToSeconds(percent)
    options.setSeekTarget(target)
    options.setCurrentTime(target)
    try {
      await options.initHls(target)
      window.setTimeout(() => {
        if (seq === switchSeq) options.setSeekTarget(null)
      }, 12000)
    } finally {
      window.setTimeout(() => {
        if (seq === switchSeq) options.setSwitching(false)
      }, 1500)
    }
  }

  function handleGlobalSeek(targetPercent: number) {
    const video = options.getVideo()
    if (!video || !Number.isFinite(targetPercent)) return

    const max = options.timelineMax.value
    if (!(max > 0)) return
    const percent = Math.max(0, Math.min(100, targetPercent))

    if (options.playMode.value === 'live') {
      // 实时模式下点在最右端 = 本来就在直播边缘，不该切成历史再卡住。
      if (percent >= 99.5) return
      lastPercent = percent
      // 滑块立刻停在点击百分比上（用当前实时时间轴），随后由切换流程接手。
      options.setSeekTarget((percent / 100) * max)
      cancelPendingSeek()
      liveSeekTimer = window.setTimeout(() => {
        liveSeekTimer = null
        void enterHistoryByPercent(percent)
      }, 260)
      return
    }

    lastPercent = percent
    seekInHistoryByPercent(percent)
  }

  function handleSeekAfterChange() {
    // 松手：实时切换立即执行，不再等防抖。
    if (liveSeekTimer !== null) {
      cancelPendingSeek()
      const pending = lastPercent
      lastPercent = null
      if (pending !== null && options.playMode.value === 'live') {
        void enterHistoryByPercent(pending)
      }
      return
    }

    const percent = lastPercent
    lastPercent = null
    if (percent === null || options.playMode.value !== 'history') return
    // 只有拖到最右端且录像仍在增长时才尝试扩展快照；已停止的任务没有新内容。
    if (percent >= 99.5
      && options.isRunningSeconds()
      && options.frozenDuration.value > 0) {
      void extendSnapshot(percent)
    }
  }

  function jumpToLive() {
    const task = options.getCurrentTask()
    if (task && task.status !== 'running') {
      message.warning('任务已停止，请先执行任务连接视频源！')
      return
    }

    // 取消尚未执行的跳转并让在途的异步切换作废：
    // 否则回到实时之后，那次迟到的 seek 会把画面又拽回历史位置。
    cancelPendingSeek()
    switchSeq++
    lastPercent = null

    options.setSwitching(true)
    options.resetDetectionStale()

    options.playMode.value = 'live'
    options.setSeekTarget(null)
    options.setCurrentTime(0)
    options.frozenDuration.value = 0
    options.frozenRealTime.value = 0
    options.resetMediaClock()
    options.resetFirstFrame()

    options.detectionBuffer.value = []
    options.lastValidRecord.value = null
    options.pausedAtSeconds.value = null
    options.userPaused.value = false
    options.resetEmittedAbsoluteTime()
    // 回到实时后立即刷新右侧事件，避免继续显示历史快照造成不同步。
    void options.refreshDetectionEvents()

    options.sendDebugLog('JUMP_TO_LIVE')

    const taskId = options.getTaskId()
    tasksApi.getSnapshot(taskId).then(snapshot => {
      if (snapshot?.task) {
        const baseSeconds = snapshot.task.cumulative_running_seconds || 0
        const sessionStart = snapshot.task.session_start_time
        if (sessionStart) {
          const sessionStartMs = new Date(sessionStart).getTime()
          const currentRunningSeconds = baseSeconds + (Date.now() - sessionStartMs) / 1000
          options.startRunningSecondsCounter(currentRunningSeconds)
        } else {
          options.startRunningSecondsCounter(baseSeconds)
        }
      }
    }).catch(() => {
      options.startRunningSecondsCounter(options.totalDuration.value)
    })

    void options.refreshRecords()
    void options.initHls()
  }

  return {
    invalidate,
    cancelPendingSeek,
    handleGlobalSeek,
    handleSeekAfterChange,
    jumpToLive,
  }
}
