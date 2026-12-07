/**
 * 进度条与“实时 ↔ 历史”切换状态机。
 *
 * 所有跳转都带一个自增序号：异步流程（拉历史、重建播放器）返回后若序号已变，
 * 说明用户又点了别处或已返回实时，本次结果必须丢弃，否则会互相抢播放位置。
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
  frozenDuration: Ref<number>
  frozenRealTime: Ref<number>
  totalDuration: Ref<number>
  currentGlobalTime: Ref<number>
  isUserSeeking: Ref<boolean>
  pendingSeekSeconds: Ref<number | null>
  lastSeekTarget: Ref<number | null>
  timelineMax: Ref<number>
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
}

export function useSeekController(options: SeekControllerOptions) {
  // 每次跳转递增，异步结果据此判定是否已过期。
  let switchSeq = 0

  function invalidate() {
    switchSeq++
  }

  const executeStreamSwitch = async (targetSeconds: number) => {
    const seq = ++switchSeq
    options.setSwitching(true)
    options.resetDetectionStale()

    const targetPhysicalTimeMs = Math.floor(options.offsetToAbsTime(targetSeconds))
    // 三层 fallback 确保 historyStartMs 始终有效。
    const historyStartMs = options.getFirstSessionStartTime()
      || (options.getCurrentTask()?.session_start_time ? new Date(options.getCurrentTask()!.session_start_time!).getTime() : null)
      || (targetPhysicalTimeMs - options.frozenDuration.value * 1000)
      || (targetPhysicalTimeMs - 3600000)

    if (options.playMode.value === 'live') {
      logger.info('playback', 'Freezing live timeline, entering history mode', { taskId: options.getTaskId() })
      options.setSkipPlayModeWatchInit(true)
      options.playMode.value = 'history'

      // 快照末端取点击那一刻的已录制时长；总时长本身继续增长（见 timelineMax），
      // 因此暂停后“当前位置/总时长”的比例会随时间相对变化。
      options.frozenDuration.value = Math.max(options.frozenDuration.value, options.totalDuration.value)
      options.pendingSeekSeconds.value = null
      options.frozenRealTime.value = options.offsetToAbsTime(targetSeconds)
      options.userPaused.value = false

      // 保留切换时刻的实时检测数据作为历史数据基底，标记为 history。
      options.detectionBuffer.value.forEach(d => d.is_history = true)
      options.lastValidRecord.value = null

      const video = options.getVideo()
      if (video) video.pause()

      await options.loadHistoricalBoxes(historyStartMs, options.frozenRealTime.value)
      if (seq !== switchSeq) return

      await options.loadHistory()
      if (seq !== switchSeq) return

      options.initHls(targetSeconds)
    } else {
      const video = options.getVideo()
      if (video) {
        video.currentTime = targetSeconds
        if (!options.userPaused.value) video.play().catch(() => {})
      }

      options.detectionBuffer.value = []
      options.lastValidRecord.value = null
      await options.loadHistoricalBoxes(targetPhysicalTimeMs - 30000, targetPhysicalTimeMs + 60000)
    }
  }

  function debounce<F extends (...args: any[]) => any>(fn: F, delay: number): F & { cancel: () => void } {
    let timer: any = null
    const wrapped = ((...args: any[]) => {
      if (timer) clearTimeout(timer)
      timer = setTimeout(() => {
        timer = null
        fn(...args)
      }, delay)
    }) as F & { cancel: () => void }
    wrapped.cancel = () => {
      if (timer) {
        clearTimeout(timer)
        timer = null
      }
    }
    return wrapped
  }

  // 暴露给进度条的防抖处理器（延迟 400ms，拖拽滑块期间不发请求）
  const debouncedSeek = debounce((targetSeconds: number) => {
    executeStreamSwitch(targetSeconds)
  }, 400)

  function cancelPendingSeek() {
    debouncedSeek.cancel()
  }

  // 历史模式下目标超出当前快照末端时，重新读盘拉一条更长的播放列表。
  // 不做这件事的话，右端永远停在进入历史那一刻，用户拖不过去只能看到滑块回弹。
  async function refreshSnapshotAndSeek(targetSeconds: number) {
    options.setSwitching(true)
    const seq = ++switchSeq
    try {
      await options.loadHistory()
      if (seq !== switchSeq) return
      options.frozenDuration.value = Math.max(options.totalDuration.value, targetSeconds + 1)
      await options.initHls(targetSeconds)
    } finally {
      window.setTimeout(() => {
        if (seq === switchSeq) options.setSwitching(false)
      }, 2000)
    }
  }

  // afterChange 在某些点击路径下不触发，卡住会让左侧时间再也不更新。
  // 每次 change 复位同一个定时器，避免拖拽期间堆一串待触发的回调。
  let seekReleaseTimer: number | null = null
  function scheduleSeekRelease() {
    if (seekReleaseTimer) clearTimeout(seekReleaseTimer)
    seekReleaseTimer = window.setTimeout(() => {
      seekReleaseTimer = null
      options.isUserSeeking.value = false
    }, 2000)
  }

  function releaseSeeking() {
    if (seekReleaseTimer) {
      clearTimeout(seekReleaseTimer)
      seekReleaseTimer = null
    }
    options.isUserSeeking.value = false
  }

  function handleGlobalSeek(targetPercent: number) {
    if (!options.getVideo() || isNaN(targetPercent)) return

    // 实时模式下点在最右端 = 本来就在直播边缘，不该切成历史再卡住。
    if (options.playMode.value === 'live' && targetPercent >= 99.5) {
      options.pendingSeekSeconds.value = null
      options.lastSeekTarget.value = null
      return
    }

    const max = options.timelineMax.value
    const targetSeconds = (targetPercent / 100) * max

    options.isUserSeeking.value = true
    scheduleSeekRelease()
    options.currentGlobalTime.value = targetSeconds
    options.lastSeekTarget.value = targetSeconds

    if (options.playMode.value === 'history') {
      // 拖拽过程先限制在已有快照内，松手后再决定是否扩大快照重新加载。
      const playable = options.frozenDuration.value > 0
        ? Math.min(targetSeconds, options.frozenDuration.value - 0.2)
        : targetSeconds
      const video = options.getVideo()
      if (video) video.currentTime = playable
      // 滑块跟着实际能播到的位置走，避免"点了右边却停在左边界"的割裂感。
      if (playable < targetSeconds) options.currentGlobalTime.value = playable
      const targetMs = Math.floor(options.offsetToAbsTime(playable))
      options.loadHistoricalBoxes(targetMs - 10000, targetMs + 60000)
    } else {
      // 让滑块立即停在点击位置（存秒数，总时长变化时不漂移）。
      options.pendingSeekSeconds.value = targetSeconds
      debouncedSeek(targetSeconds)
    }
  }

  function handleSeekAfterChange() {
    releaseSeeking()
    const target = options.lastSeekTarget.value
    options.lastSeekTarget.value = null
    if (target === null || options.playMode.value !== 'history') return
    // 只有录像仍在增长时才值得重建快照；已停止的任务拖到末端也没有新内容。
    if (options.isRunningSeconds() && options.frozenDuration.value > 0 && target > options.frozenDuration.value - 1) {
      void refreshSnapshotAndSeek(target)
    }
  }

  function jumpToLive() {
    const task = options.getCurrentTask()
    if (task && task.status !== 'running') {
      message.warning('任务已停止，请先执行任务连接视频源！')
      return
    }

    // 取消尚未执行的跳转并让在途的异步切换作废：
    // 否则回到实时 400ms 后，那次迟到的 seek 会把画面又拽回历史位置。
    debouncedSeek.cancel()
    switchSeq++
    options.lastSeekTarget.value = null

    options.setSwitching(true)
    options.resetDetectionStale()

    options.playMode.value = 'live'
    options.isUserSeeking.value = false
    options.frozenDuration.value = 0
    options.frozenRealTime.value = 0
    options.resetMediaClock()
    options.resetFirstFrame()

    options.detectionBuffer.value = []
    options.lastValidRecord.value = null
    options.pendingSeekSeconds.value = null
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
    options.initHls()
  }

  return {
    invalidate,
    cancelPendingSeek,
    handleGlobalSeek,
    handleSeekAfterChange,
    jumpToLive,
  }
}
