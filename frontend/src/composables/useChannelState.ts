/**
 * 通道状态：RGB / IR 标注流的切换与流地址生成。
 *
 * 组件只关心“当前播哪个通道”和“点切换后如何换源”，
 * HLS 换源时的播放位置保留、切换标志位复位等细节集中在这里。
 */
import { computed, ref, type Ref } from 'vue'
import Hls from 'hls.js'
import { message } from 'ant-design-vue'
import { useTaskStore } from '@/stores/task'

export type ChannelId = 'annotated' | 'ir_annotated'

export interface ChannelStateOptions {
  taskId: string
  videoRef: Ref<HTMLVideoElement | null>
  getHls: () => Hls | null
  setSwitching: (value: boolean) => void
  resetCalibration: () => void
  clearLastValidRecord: () => void
  onChannelSwap?: (channel: ChannelId, time: number) => void
}

export function useChannelState(options: ChannelStateOptions) {
  const taskStore = useTaskStore()
  // V5.1: 检测框由服务端烧录进标注流，前端只选通道。
  const currentChannel = ref<ChannelId>('annotated')
  const currentTask = computed(() => taskStore.tasks.find(t => t.id === options.taskId))
  const isDualStream = computed(() => currentTask.value?.input_types?.includes('ir') || false)

  function liveStreamUrl(): string {
    return `/storage/${options.taskId}/stream_${currentChannel.value}.m3u8`
  }

  function vodStreamUrl(endSeconds: number): string {
    return `/api/tasks/${options.taskId}/vod-stream?channel=${currentChannel.value}&end_time=${endSeconds}`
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

    currentChannel.value = currentChannel.value === 'annotated' ? 'ir_annotated' : 'annotated'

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

    message.success(`已切换至 ${currentChannel.value === 'ir_annotated' ? 'IR标注流' : 'RGB标注流'}`)
    options.onChannelSwap?.(currentChannel.value, timeToRestore)
  }

  return { currentChannel, currentTask, isDualStream, toggleChannel, liveStreamUrl, vodStreamUrl }
}
