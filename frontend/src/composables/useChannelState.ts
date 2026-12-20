/**
 * 通道状态：RGB / IR 通道的切换与流地址生成。
 *
 * 两条通道各自独立录制，时间线互不通约：
 * - 实时观看默认走烧框流 `stream_{annotated|ir_annotated}.m3u8`（画面自带框，时间基同源）；
 *   只有后端明确告知 `watch_mode=raw` 时才走原始流并由前端叠框。
 * - 历史回放走烧框证据流，VOD 播放列表按通道分别生成。
 *
 * 换通道的三条硬规则（都是踩过的坑）：
 * 1. 旧通道的时间锚点、检测缓冲、叠框偏移必须先清掉，否则会把 RGB 的框画到 IR 画面上；
 * 2. 实时模式**不能**用另一条流的 `currentTime` 恢复位置——两条播放列表起点不同，
 *    恢复等于跳到任意位置（曾表现为"切换模态后时间错乱"）；
 * 3. 历史模式必须按新通道重新汇总播放列表（时长/会话映射各通道不同），再重建 VOD 源。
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
  /** 当前播放模式：实时与历史走不同地址。 */
  getPlayMode?: () => 'live' | 'history'
  /**
   * 实时观看是否使用原始流。默认 false（烧框流）；
   * 只有后端 `watch_mode=raw` 时为 true，原始通道不可用时后端会降级回烧框流。
   */
  isRawWatch?: () => boolean
  /** 实时模式换源后追直播边缘（不能沿用另一条流的播放位置）。 */
  seekToLive?: () => void
  /** 当前画面对应的绝对时间；历史换通道用它换算新通道的播放偏移。 */
  getCurrentAbsTime?: () => number
  /** 历史模式下换通道：按目标绝对时间在新通道重新定位。 */
  reloadSource?: (absMs: number) => void
  /** 换通道的第一时间回调：调用方负责清时间锚点、检测缓冲与叠框状态。 */
  onChannelSwap?: (channel: ChannelId, time: number) => void
  /** 实时是否处于低延迟通道（MSE，不依赖 hls 实例）。 */
  isLowLatency?: () => boolean
  /** 低延迟模式下切换通道：按新通道重启低延迟播放。 */
  restartLowLatency?: (channel: ChannelId) => void
}

export function useChannelState(options: ChannelStateOptions) {
  const taskStore = useTaskStore()
  const currentChannel = ref<ChannelId>('rgb')
  const currentTask = computed(() => taskStore.tasks.find(t => t.id === options.taskId))
  const isDualStream = computed(() => currentTask.value?.input_types?.includes('ir') || false)

  /** 烧框证据通道名：RGB 用 `annotated`，IR 用 `ir_annotated`（后端白名单固定）。 */
  function evidenceChannel(): string {
    return currentChannel.value === 'ir' ? 'ir_annotated' : 'annotated'
  }

  /** 实时观看：默认烧框流；后端声明 raw 时才走原始流 + 前端叠框。 */
  function liveStreamUrl(): string {
    const raw = options.isRawWatch?.() ?? false
    const channel = raw ? currentChannel.value : evidenceChannel()
    // 只取最近 120 秒分片：归档播放列表按 12 小时保留，直播模式下每秒重载
    // 数万条分片会把浏览器主线程拖垮（画面卡死、切换模态迟钝）。
    return `/api/tasks/${options.taskId}/live-stream?channel=${channel}&window=120`
  }

  /** 历史回放：烧框证据流（框已烧录，无需前端再叠）。 */
  function vodStreamUrl(endSeconds: number): string {
    return `/api/tasks/${options.taskId}/vod-stream?channel=${evidenceChannel()}&end_time=${endSeconds}`
  }

  function toggleChannel() {
    const hls = options.getHls()
    const video = options.videoRef.value
    if (!video) return
    if (!hls && !options.isLowLatency?.()) return

    const timeToRestore = video.currentTime
    // 历史模式不能把旧通道的播放偏移直接套到新通道：两条播放列表窗口不同。
    // 先记下绝对时间，等新通道汇总加载完再换算成它的偏移。
    const absToRestore = options.getCurrentAbsTime?.() ?? 0

    options.setSwitching(true)
    options.clearLastValidRecord()
    options.resetCalibration()

    currentChannel.value = currentChannel.value === 'rgb' ? 'ir' : 'rgb'
    // 必须在新源加载之前清锚点与缓冲：晚一步旧框就会画到新通道画面上。
    options.onChannelSwap?.(currentChannel.value, timeToRestore)

    if (options.getPlayMode?.() === 'history' && options.reloadSource) {
      // 历史模式换通道要按新通道重新生成 VOD 列表；直接 loadSource 会拿到实时地址。
      options.reloadSource(absToRestore)
      setTimeout(() => {
        options.setSwitching(false)
        options.clearLastValidRecord()
      }, 1500)
    } else if (options.isLowLatency?.()) {
      // 低延迟通道：停掉旧通道 MSE/WS，按新通道重新握手。
      options.restartLowLatency?.(currentChannel.value)
      setTimeout(() => {
        options.setSwitching(false)
        options.clearLastValidRecord()
      }, 1500)
    } else if (hls) {
      hls.loadSource(liveStreamUrl())

      hls.once(Hls.Events.MANIFEST_PARSED, () => {
        // 实时模式追直播边缘：两条播放列表起点不同，恢复旧 currentTime 等于跳到任意位置。
        options.seekToLive?.()
        setTimeout(() => options.setSwitching(false), 1500)
      })

      setTimeout(() => {
        options.setSwitching(false)
        options.clearLastValidRecord()
      }, 1500)
    }

    message.success(currentChannel.value === 'ir' ? '已切换至 IR 通道' : '已切换至 RGB 通道')
  }

  return { currentChannel, currentTask, isDualStream, toggleChannel, liveStreamUrl, vodStreamUrl }
}
