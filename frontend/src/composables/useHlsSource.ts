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
  pendingSeekSeconds: Ref<number | null>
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
  sendDebugLog: (eventType: string, details?: Record<string, unknown>) => void
}

export function useHlsSource(options: HlsSourceOptions) {
  const watchMode = ref<'raw' | 'annotated'>('raw')
  let hls: Hls | null = null
  let pendingHlsSeek: number | undefined

  function getHls(): Hls | null {
    return hls
  }

  function destroyPlayer() {
    options.stopLiveDriftCorrection()
    hls = destroyHls(hls)
    options.isVideoActuallyPlaying.value = false
    options.isDetectionStale.value = false
    options.detectionFrameSize.value = null
    options.resetMediaClock()
    options.resetCalibration()
    options.resetFirstFrame()
    options.resetOverlay()
    options.stopRunningSecondsCounter()
  }

  async function initHls(seekToSeconds?: number, overrideUrl?: string) {
    const video = options.getVideo()
    if (!video || !options.isActive()) return

    let streamUrl = overrideUrl || ''
    if (!streamUrl) {
      streamUrl = options.playMode.value === 'live'
        ? options.liveStreamUrl()
        : options.vodStreamUrl(options.frozenDuration.value || options.totalDuration.value)
    }

    // 以实际加载的地址判定叠框：烧框流（annotated）画面自带框，只有原始流才需要前端画。
    watchMode.value = streamUrl.includes('annotated') ? 'annotated' : 'raw'
    options.streamState.value = options.playMode.value === 'history' ? 'loading' : 'connecting'

    if (Hls.isSupported()) {
      if (hls && hls.media === video) {
        pendingHlsSeek = seekToSeconds
        hls.loadSource(streamUrl)
        setTimeout(() => {
          if (options.isSwitching()) {
            logger.warn('playback', 'isSwitchingStream timeout (hot-switch), forcing reset', {
              taskId: options.getTaskId(),
            })
            options.setSwitching(false)
            options.lastValidRecord.value = null
          }
          options.pendingSeekSeconds.value = null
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
              const performSeek = () => {
                const target = options.getVideo()
                if (!target || !options.isActive()) return
                if (target.duration && isFinite(target.duration)) {
                  target.currentTime = effectiveSeek
                  if (!options.userPaused.value) target.play().catch(() => {})
                  hls?.off(Hls.Events.FRAG_LOADED, performSeek)
                }
              }
              if (player.duration && isFinite(player.duration)) {
                player.currentTime = effectiveSeek
                if (!options.userPaused.value) player.play().catch(() => {})
              } else {
                hls?.on(Hls.Events.FRAG_LOADED, performSeek)
              }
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
          options.pendingSeekSeconds.value = null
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
    pendingHlsSeek = undefined
  }

  return { watchMode, initHls, destroyPlayer, getHls, resetPendingSeek }
}
