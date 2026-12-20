/**
 * HLS 播放源：创建/换源/销毁与错误恢复。
 *
 * 观看流类型（原始流 vs 烧框流）由实际加载的 URL 决定；播放位置恢复、
 * 直播边缘纠偏与首帧超时兜底都在这里，避免 VideoPlayer 继续膨胀。
 */
import { ref, type Ref } from 'vue'
import Hls from 'hls.js'
import { logger } from '@/utils/logger'
import { bindHlsErrorHandler, createHlsForMedia, destroyHls } from './useHlsPlayer'
import type { Task } from '@/api/tasks'
import type { StreamState } from './usePlayerSocket'

export interface HlsSourceOptions {
  getTaskId: () => string
  getVideo: () => HTMLVideoElement | null
  isActive: () => boolean
  playMode: Ref<'live' | 'history'>
  streamState: Ref<StreamState>
  errorMsg: Ref<string>
  currentTask: Ref<Task | undefined>
  frozenDuration: Ref<number>
  totalDuration: Ref<number>
  lastValidRecord: Ref<unknown>
  userPaused: Ref<boolean>
  isVideoPaused: Ref<boolean>
  isVideoActuallyPlaying: Ref<boolean>
  firstSessionStartTime: Ref<number | null>
  sessionStartTime: Ref<number>
  detectionFrameSize: Ref<{ width: number; height: number } | null>
  isDetectionStale: Ref<boolean>
  isSwitching: () => boolean
  setSwitching: (value: boolean) => void
  setSkipPlayModeWatchInit: (value: boolean) => void
  liveStreamUrl: () => string
  vodStreamUrl: (endSeconds: number) => string
  loadHistory: () => void
  fetchHistoricalRecords: (startSec: number, endSec: number) => Promise<void> | void
  seekToLiveAndPlay: () => void
  stopLiveDriftCorrection: () => void
  resetMediaClock: () => void
  stopRunningSecondsCounter: () => void
  resetCalibration: () => void
  resetFirstFrame: () => void
  resetOverlay: () => void
  /** 定位流程结束（成功或放弃）时回调，附带视频实际落点（秒），组件据此释放进度条锁定并同步显示。 */
  onSeekSettled?: (actualSeconds?: number) => void
  sendDebugLog: (eventType: string, details?: Record<string, unknown>) => void
}

export function useHlsSource(options: HlsSourceOptions) {
  const watchMode = ref<'raw' | 'annotated'>('raw')
  let hls: Hls | null = null
  let pendingHlsSeek: number | undefined
  // 换源/进入历史时的定位必须持续重试到 `video.duration` 就绪：
  // `hls.loadSource()` 复用同一实例时不会重新走 MANIFEST_PARSED 分支，
  // 旧实现只记下 pendingHlsSeek 却从不应用，表现为“先回退到 0 再到定位点”。
  let pendingSeekTimer: number | null = null
  let pendingSeekToken = 0
  // 每次 loadSource 递增：旧的清单事件/定位重试不能作用到新播放源上。
  let sourceEpoch = 0

  function getHls(): Hls | null {
    return hls
  }

  function cancelPendingSeek() {
    pendingHlsSeek = undefined
    pendingSeekToken++
    if (pendingSeekTimer !== null) {
      clearTimeout(pendingSeekTimer)
      pendingSeekTimer = null
    }
  }

  function isSeekPending(): boolean {
    return pendingHlsSeek !== undefined
  }

  /**
   * 应用定位目标：等媒体时长可用后设置 currentTime，并校准最多 3 次。
   *
   * 只设一次会在分片尚未 append 时被浏览器丢弃（duration 还是 0），
   * 表现就是目标丢失、从 0 开始播。这里 150ms 轮询到 12 秒上限。
   */
  function schedulePendingSeek(target: number | undefined) {
    if (target === undefined || !Number.isFinite(target) || target <= 0) {
      if (isSeekPending()) options.onSeekSettled?.(options.getVideo()?.currentTime)
      pendingHlsSeek = undefined
      return
    }
    pendingHlsSeek = target
    const token = ++pendingSeekToken
    const startedAt = Date.now()
    let applied = 0
    let settledAt: number | null = null

    const tick = () => {
      if (!options.isActive() || token !== pendingSeekToken) return
      const video = options.getVideo()
      const desired = pendingHlsSeek
      if (!video || desired === undefined) return

      if (video.duration && Number.isFinite(video.duration) && video.duration > 0) {
        const goal = Math.min(desired, Math.max(0, video.duration - 0.1))
        const diff = Math.abs(video.currentTime - goal)
        if (diff > 1.5 && applied < 3) {
          // 换源瞬间可能先把旧时间线 seek 到目标，新清单加载后又回到 0；
          // 继续重试并重新计时，直到稳定落在目标附近。
          video.currentTime = goal
          applied++
          settledAt = null
        } else if (diff <= 1.5) {
          if (settledAt === null) settledAt = Date.now()
        }
        if (!options.userPaused.value) video.play().catch(() => {})
        // 稳定 0.8 秒才算完成，避免换源缓冲把位置重新打回 0 后提前解锁。
        if (settledAt !== null && Date.now() - settledAt >= 800) {
          pendingHlsSeek = undefined
          options.onSeekSettled?.(video.currentTime)
          return
        }
      }

      if (Date.now() - startedAt > 12000) {
        pendingHlsSeek = undefined
        const videoAtEnd = options.getVideo()
        options.onSeekSettled?.(videoAtEnd?.currentTime)
        return
      }
      pendingSeekTimer = window.setTimeout(tick, 150)
    }

    tick()
  }

  function destroyPlayer() {
    options.stopLiveDriftCorrection()
    cancelPendingSeek()
    hls = destroyHls(hls)
    options.isVideoActuallyPlaying.value = false
    options.isDetectionStale.value = false
    options.detectionFrameSize.value = null
    options.resetMediaClock()
    options.resetCalibration()
    options.resetFirstFrame()
    options.resetOverlay()
    // 注意：这里不能停录制时长计时器。换源/切历史/换通道都会走 destroyPlayer，
    // 停了之后"已运行"和"是否仍在录制"的判断全错（曾导致历史快照无法扩展）。
    // 录制真正停止由任务状态推送（freezeRecordingClock）负责。
  }

  async function initHls(seekToSeconds?: number, overrideUrl?: string) {
    const video = options.getVideo()
    if (!video || !options.isActive()) return

    let streamUrl = overrideUrl || ''
    if (!streamUrl) {
      streamUrl = options.playMode.value === 'live'
        ? options.liveStreamUrl()
        // end_time 传播放列表时长；0 表示"整条列表"，避免用墙钟时长截断可播范围。
        : options.vodStreamUrl(options.frozenDuration.value)
    }

    // 以实际加载的地址判定叠框：烧框流（annotated）画面自带框，只有原始流才需要前端画。
    watchMode.value = streamUrl.includes('annotated') ? 'annotated' : 'raw'
    options.streamState.value = options.playMode.value === 'history' ? 'loading' : 'connecting'

    // 回实时/换直播源时清掉历史定位目标，避免迟到的 seek 把画面拽回历史位置。
    if (options.playMode.value === 'live') {
      cancelPendingSeek()
    }

    if (Hls.isSupported()) {
      if (hls && hls.media === video) {
        const epoch = ++sourceEpoch
        cancelPendingSeek()
        if (seekToSeconds !== undefined && seekToSeconds > 0) {
          pendingHlsSeek = seekToSeconds
          let started = false
          const startSchedule = () => {
            if (started || epoch !== sourceEpoch || !isSeekPending()) return
            started = true
            schedulePendingSeek(seekToSeconds)
          }
          // 必须等新播放列表解析完再定位：历史→历史/扩快照时旧时间线仍可播，
          // 立刻 seek 会落在旧媒体上，随后新源重置到 0，进度点又被打回去。
          // 再等 300ms 让缓冲区重置完成（hls.js 在 level 加载后重建 MediaSource）。
          hls.once(Hls.Events.LEVEL_LOADED, () => {
            window.setTimeout(startSchedule, 300)
          })
          // 清单事件可能已提前触发（缓存/已加载），1.5 秒后兜底重试。
          window.setTimeout(startSchedule, 1500)
        }
        hls.loadSource(streamUrl)
        setTimeout(() => {
          if (options.isSwitching()) {
            logger.warn('playback', 'isSwitchingStream timeout (hot-switch), forcing reset', {
              taskId: options.getTaskId(),
            })
            options.setSwitching(false)
            options.lastValidRecord.value = null
          }
        }, 1500)
      } else {
        destroyPlayer()
        pendingHlsSeek = seekToSeconds

        hls = createHlsForMedia(video, streamUrl)

        hls.on(Hls.Events.MANIFEST_PARSED, () => {
          options.sendDebugLog('HLS_MANIFEST_PARSED')
          const player = options.getVideo()
          if (!player) return

          const taskStatus = options.currentTask.value?.status

          if (options.playMode.value === 'live') {
            // 仅当 taskStatus 和 currentTask.status 双重确认为终态时才切历史模式
            const terminalStatuses = ['pending', 'failed', 'exception']
            const confirmedTerminal = taskStatus && terminalStatuses.includes(taskStatus)
              && options.currentTask.value?.status
              && terminalStatuses.includes(options.currentTask.value.status)
            if (confirmedTerminal) {
              options.setSkipPlayModeWatchInit(true)
              options.playMode.value = 'history'
              options.frozenDuration.value = hls?.levels[0]?.details?.totalduration || player.duration
              player.currentTime = 0
              if (!options.userPaused.value) player.play().catch(() => {})
              options.loadHistory()
              void options.fetchHistoricalRecords(0, options.frozenDuration.value)
            } else {
              options.seekToLiveAndPlay()
              options.streamState.value = 'running'
            }
            options.lastValidRecord.value = null
          } else {
            options.streamState.value = 'running'

            const effectiveSeek = pendingHlsSeek
            pendingHlsSeek = undefined
            if (effectiveSeek !== undefined && effectiveSeek > 0) {
              player.pause()
              // duration 就绪前设置 currentTime 会被浏览器吞掉；统一交给重试器。
              schedulePendingSeek(effectiveSeek)
            } else if (!options.userPaused.value) {
              player.play().catch(() => {})
            }
            options.lastValidRecord.value = null
          }

          setTimeout(() => {
            // 用户主动暂停的不能自动恢复；历史模式下也没有“直播边缘”可追，
            // 否则会把历史画面莫名拉回第 0 秒。
            const target = options.getVideo()
            if (
              options.isActive() &&
              !options.userPaused.value &&
              options.streamState.value === 'running' &&
              !options.isVideoActuallyPlaying.value &&
              target
            ) {
              if (target.readyState < 3) {
                if (options.playMode.value === 'live') {
                  logger.warn('stream', 'First frame timeout, forcing seek to live edge')
                  const newPos = (hls?.liveSyncPosition || 0) - 1
                  target.currentTime = Math.max(0, newPos)
                } else {
                  target.currentTime = Math.max(0, target.currentTime)
                }
                target.play().catch(() => {})
              }
            }
          }, 8000) // 8s 超时：给予后端 HLS 管道充足的冷启动时间

          if (options.playMode.value === 'live') {
            setTimeout(() => {
              const target = options.getVideo()
              if (
                options.isActive() &&
                !options.isVideoPaused.value &&
                hls?.liveSyncPosition &&
                target
              ) {
                const diff = hls.liveSyncPosition - target.currentTime
                if (diff > 5) {
                  logger.info('stream', 'Late seekToLive: correcting large drift', { diff: diff.toFixed(1) })
                  options.seekToLiveAndPlay()
                }
              }
            }, 2000)
          }
        })

        setTimeout(() => {
          if (options.isSwitching()) {
            logger.warn('playback', 'isSwitchingStream timeout, forcing reset', {
              taskId: options.getTaskId(),
            })
            options.setSwitching(false)
            options.lastValidRecord.value = null
          }
        }, 1500)

        hls.on(Hls.Events.FRAG_CHANGED, (_event, data) => {
          if (data.frag.programDateTime && options.firstSessionStartTime.value === null) {
            options.firstSessionStartTime.value = data.frag.programDateTime - (data.frag.start * 1000)
            options.sessionStartTime.value = options.firstSessionStartTime.value
          }
        })

        bindHlsErrorHandler(hls, streamUrl, {
          taskId: options.getTaskId(),
          isActive: options.isActive,
          onManifestRetry: () => {
            if (options.streamState.value !== 'loading' && options.streamState.value !== 'model_loading') {
              options.streamState.value = 'loading'
            }
          },
          onFragmentBuffering: () => {
            if (options.streamState.value !== 'buffering') options.streamState.value = 'buffering'
          },
          onFatal: (message) => {
            options.streamState.value = 'exception'
            options.errorMsg.value = message
            destroyPlayer()
          },
          onDispose: () => destroyPlayer(),
        })
      }
    } else if (video.canPlayType('application/vnd.apple.mpegurl')) {
      video.src = streamUrl
      video.play().catch(() => {})
    }
  }

  function resetPendingSeek() {
    cancelPendingSeek()
  }

  return { watchMode, initHls, destroyPlayer, getHls, resetPendingSeek, isSeekPending }
}
