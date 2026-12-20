/**
 * `<video>` 元素事件与播放控制。
 *
 * 状态标记、暂停语义、历史末端冻结与直播追帧的触发条件集中在这里，
 * 组件只负责把事件绑到元素上。
 */
import { type Ref } from 'vue'
import type Hls from 'hls.js'
import { message } from 'ant-design-vue'
import { logger } from '@/utils/logger'
import { t } from '@/i18n/zh-CN'
import type { StreamState } from './usePlayerSocket'

export interface VideoElementOptions {
  getTaskId: () => string
  getVideo: () => HTMLVideoElement | null
  getHls: () => Hls | null
  streamState: Ref<StreamState>
  isMuted: Ref<boolean>
  isVideoPaused: Ref<boolean>
  isVideoActuallyPlaying: Ref<boolean>
  lastConfirmedPlayingTime: Ref<number>
  userPaused: Ref<boolean>
  pausedAtSeconds: Ref<number | null>
  playMode: Ref<'live' | 'history'>
  frozenDuration: Ref<number>
  currentGlobalTime: Ref<number>
  isUserSeeking: Ref<boolean>
  /** seek 完成后把进度条显示交还给 video。 */
  setSeekTarget: (seconds: number | null) => void
  /** 直接同步当前显示位置（解锁前先对齐到实际落点）。 */
  setCurrentTime: (seconds: number) => void
  /** 当前定位目标（秒）；seeked 只有落到目标附近才算完成。 */
  getSeekTarget: () => number | null
  /** HLS 换源定位是否仍在重试（期间不能解锁进度条）。 */
  isSeekPending: () => boolean
  isSwitching: () => boolean
  setSwitching: (value: boolean) => void
  detectionBuffer: { value: unknown[] }
  clearLastValidRecord: () => void
  startLiveDriftCorrection: () => void
  stopLiveDriftCorrection: () => void
  startRenderer: () => void
  initHls: () => void
  offsetToAbsTime: (offsetSec: number) => number
  getLastFetchTime: () => number
  loadHistoricalBoxes: (startMs: number, endMs: number) => void
  sendDebugLog: (eventType: string, details?: Record<string, unknown>) => void
}

export function useVideoElementEvents(options: VideoElementOptions) {
  function onVideoError(e: Event) {
    const v = e.target as HTMLVideoElement
    options.sendDebugLog('VIDEO_ERROR', {
      errorCode: v.error?.code,
      errorMsg: v.error?.message,
      networkState: v.networkState,
      readyState: v.readyState,
    })
  }

  function onVideoPlaying() {
    options.isVideoActuallyPlaying.value = true
    options.lastConfirmedPlayingTime.value = Date.now()
    // 画面确实在播放：buffering 与 WS 重连中的 recovering 都应回到 running
    //（WS 断开不影响已烧框的 HLS 画面，否则“重连中”状态会一直挂着不消失）。
    if (options.streamState.value === 'buffering' || options.streamState.value === 'recovering') {
      options.streamState.value = 'running'
    }
    options.isVideoPaused.value = false
    options.userPaused.value = false
    options.pausedAtSeconds.value = null
    if (options.playMode.value === 'live') {
      options.startLiveDriftCorrection()
    }

    setTimeout(() => {
      if (options.isMuted.value) {
        options.isMuted.value = false
        logger.info('stream', 'Smart unmute attempted on playing')
      }
    }, 500)

    options.startRenderer()
  }

  function onVideoSeeked() {
    // 换源/定位过程中浏览器可能先发一次 currentTime=0 的 seeked。
    // 定位重试未结束时不解锁，否则进度点会先回退再跳回。
    if (options.isSeekPending()) {
      return
    }
    const video = options.getVideo()
    const target = options.getSeekTarget()
    // 换源过程中（isSwitching）可能先收到旧时间线 0 位置的 seeked，此时继续锁定；
    // 一旦定位稳定，即使浏览器把落点对齐到了别处（如分片边界），也以实际落点为准解锁，
    // 否则滑块会永久锁在点击位置、与画面脱节。
    if (target !== null && video && Math.abs(video.currentTime - target) > 1.5) {
      if (options.isSwitching()) return
    }
    // 解锁前先同步到实际落点：否则滑块会用旧位置渲染一帧再跳回来。
    if (video && Number.isFinite(video.currentTime)) {
      options.setCurrentTime(video.currentTime)
    }
    // seek 真正完成后才把显示交还给 video。
    options.setSeekTarget(null)
    if (options.isSwitching()) {
      options.setSwitching(false)
      options.detectionBuffer.value = []
      options.clearLastValidRecord()
      logger.info('playback', 'Seek completed, resuming detection rendering', {
        taskId: options.getTaskId(),
        currentTime: options.getVideo()?.currentTime?.toFixed(2),
      })
    }
  }

  function onVideoPause() {
    options.isVideoActuallyPlaying.value = false
    options.isVideoPaused.value = true
    // 只有用户按暂停才冻结位置；换源/切历史时我们也调 pause()，
    // 那不是用户意图，位置由后续 seek 决定。
    if (options.userPaused.value) {
      options.pausedAtSeconds.value = options.getVideo()?.currentTime ?? null
    }
    // 暂停期间禁止直播追帧，否则画面会被漂移纠正悄悄改写。
    options.stopLiveDriftCorrection()
  }

  function onVideoWaiting() {
    options.isVideoActuallyPlaying.value = false
    // 视频缓冲用 'buffering' 状态，不污染 'loading'。
    if (options.streamState.value === 'running') {
      options.streamState.value = 'buffering'
    }
    options.sendDebugLog('VIDEO_WAITING', { msg: 'Buffer empty, waiting...' })
  }

  function onTimeUpdate(e: Event) {
    const video = e.target as HTMLVideoElement

    // 播放位置的唯一写者：正常播放时以 video.currentTime 为准。
    // 拖拽/定位/换源期间不写：此时 currentTime 可能仍是旧位置或 0，
    // 写进去会让进度点先回退再跳回（旧实现同样有这层守卫）。
    if (!options.isUserSeeking.value && !options.isSwitching()) {
      options.currentGlobalTime.value = video.currentTime
    }

    // totalDuration 由运行时长计时器维护（已录制总时长），
    // 历史模式的时间轴右端用播放列表时长，都不能用 video.duration 覆盖。

    // 【滑动窗口机制】：历史模式下接近已加载数据边缘时，后台继续拉下一段。
    if (options.playMode.value === 'history' && !options.isSwitching() && !options.isUserSeeking.value) {
      const currentPhysicalTimeMs = options.offsetToAbsTime(video.currentTime)
      if (options.getLastFetchTime() - currentPhysicalTimeMs < 5000) {
        options.loadHistoricalBoxes(options.getLastFetchTime(), options.getLastFetchTime() + 30000)
      }
    }
  }

  function handleUnifiedPlayPause() {
    const video = options.getVideo()
    if (!video) return

    if (video.paused) {
      // 恢复播放
      options.userPaused.value = false
      const hls = options.getHls()
      // 实时模式下取消暂停，跳转到最新直播进度
      if (options.playMode.value !== 'history' && hls) {
        if (hls.liveSyncPosition !== null) {
          video.currentTime = Math.max(0, hls.liveSyncPosition)
        }
        options.startLiveDriftCorrection()
      } else if (
        options.playMode.value === 'history' &&
        video.duration > 0 &&
        video.currentTime >= video.duration - 0.5
      ) {
        video.currentTime = 0
      }

      // 恢复播放时如果 HLS 已销毁，重新初始化。
      if (!hls && options.streamState.value !== 'exception') {
        logger.info('playback', 'HLS instance missing, reinitializing before play', {
          taskId: options.getTaskId(),
        })
        options.initHls()
      }

      video.play().catch(e => {
        logger.error('playback', 'Playback failed', { taskId: options.getTaskId(), error: String(e) })
        message.error(t('player.message.playbackFailed'))
        // 播放失败时尝试重新连接
        if (options.streamState.value === 'running') {
          options.streamState.value = 'loading'
          setTimeout(() => options.initHls(), 1000)
        }
      })
      // @playing 事件会同步更新 isVideoPaused.value = false
    } else {
      // 暂停播放
      options.userPaused.value = true
      video.pause()
      // @pause 事件会同步更新 isVideoPaused.value = true
    }
  }

  function handleVideoEnded() {
    options.getVideo()?.pause()
    options.isVideoPaused.value = true
    options.streamState.value = 'paused_end'
    message.info(t('player.message.reachedEnd'))
    options.sendDebugLog('VIDEO_ENDED')
  }

  return {
    onVideoError,
    onVideoPlaying,
    onVideoSeeked,
    onVideoPause,
    onVideoWaiting,
    onTimeUpdate,
    handleUnifiedPlayPause,
    handleVideoEnded,
  }
}
