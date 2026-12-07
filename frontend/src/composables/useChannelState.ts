/**
 * 通道状态：RGB / IR 通道的切换与流地址生成。
 *
 * 观看与证据分离后，同一通道在不同模式下指向不同文件：
 * - 实时观看：原始流 `stream_{rgb|ir}.m3u8`，检测框由前端叠加；
 * - 历史回放：烧框证据流 `stream_{rgb|ir}_annotated`（框已烧录在画面里）。
 *
 * 组件只关心“当前播哪个通道”和“点切换后如何换源”，
 * HLS 换源时的播放位置保留、切换标志位复位等细节集中在这里。
 */
import { computed, ref, type Ref } from 'vue'
import Hls from 'hls.js'
import { message } from 'ant-design-vue'
import { useTaskStore } from '@/stores/task'

/** 物理通道：rgb / ir。观看流与证据流都基于它派生。 */
export type ChannelId = 'rgb' | 'ir'

export interface ChannelStateOptions {
  taskId: string
  videoRef: Ref<HTMLVideoElement | null>
  getHls: () => Hls | null
  setSwitching: (value: boolean) => void
  resetCalibration: () => void
  clearLastValidRecord: () => void
  /** 当前播放模式：实时切原始流，历史切烧框证据流。 */
  getPlayMode?: () => 'live' | 'history'
  /**
   * 实时观看是否使用原始流。原始通道不可用时后端会回退烧框流，
   * 这里必须跟着回退，否则会请求不存在的原始分片。
   */
  isRawWatch?: () => boolean
  /** 历史模式下换通道需要重建 VOD 播放列表（不能直接换实时地址）。 */
  reloadSource?: (timeSeconds: number) => void
  onChannelSwap?: (channel: ChannelId, time: number) => void
}

export function useChannelState(options: ChannelStateOptions) {
  const taskStore = useTaskStore()
  const currentChannel = ref<ChannelId>('rgb')
  const currentTask = computed(() => taskStore.tasks.find(t => t.id === options.taskId))
  const isDualStream = computed(() => currentTask.value?.input_types?.includes('ir') || false)

  /** 实时观看：原始流（前端叠框）；原始通道不可用时退回烧框流。 */
  function liveStreamUrl(): string {
    const raw = options.isRawWatch?.() ?? true
    const channel = raw
      ? currentChannel.value
      : currentChannel.value === 'ir' ? 'ir_annotated' : 'annotated'
    return `/storage/${options.taskId}/stream_${channel}.m3u8`
  }

  /** 烧框证据通道名：RGB 用 `annotated`，IR 用 `ir_annotated`（后端白名单固定）。 */
  function evidenceChannel(): string {
    return currentChannel.value === 'ir' ? 'ir_annotated' : 'annotated'
  }

  /** 历史回放：烧框证据流（框已烧录，无需前端再叠）。 */
  function vodStreamUrl(endSeconds: number): string {
    return `/api/tasks/${options.taskId}/vod-stream?channel=${evidenceChannel()}&end_time=${endSeconds}`
  }

  function toggleChannel() {
    const hls = options.getHls()
    const video = options.videoRef.value
    if (!hls || !video) return

    const timeToRestore = video.currentTime
    const isPaused = video.paused

    options.setSwitching(true)
    options.clearLastValidRecord()
    options.resetCalibration()

    currentChannel.value = currentChannel.value === 'rgb' ? 'ir' : 'rgb'

    // 历史模式换通道要重新生成对应通道的 VOD 列表；直接 loadSource 会拿到实时地址。
    if (options.getPlayMode?.() === 'history' && options.reloadSource) {
      options.reloadSource(timeToRestore)
      setTimeout(() => {
        options.setSwitching(false)
        options.clearLastValidRecord()
      }, 1500)
    } else {
      hls.loadSource(liveStreamUrl())

      hls.once(Hls.Events.MANIFEST_PARSED, () => {
        if (options.videoRef.value) {
          options.videoRef.value.currentTime = timeToRestore
          if (!isPaused) {
            options.videoRef.value.play().catch(() => {})
          }
        }
        setTimeout(() => options.setSwitching(false), 1500)
      })

      setTimeout(() => {
        options.setSwitching(false)
        options.clearLastValidRecord()
      }, 1500)
    }

    message.success(currentChannel.value === 'ir' ? '已切换至 IR 原始流' : '已切换至 RGB 原始流')
    options.onChannelSwap?.(currentChannel.value, timeToRestore)
  }

  return { currentChannel, currentTask, isDualStream, toggleChannel, liveStreamUrl, vodStreamUrl }
}
