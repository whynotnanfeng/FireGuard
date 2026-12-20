<template>
  <div class="dashboard-container">
    <div class="monitor-header">
      <div>
        <span class="monitor-title">监控看板</span>
        <span class="monitor-count">{{ runningTasks.length }} 个执行中任务</span>
      </div>
      <button class="fullscreen-btn" id="fullscreenBtn" @click="toggleFullscreen">
        <svg viewBox="0 0 24 24" fill="currentColor">
            <path d="M7 14H5v5h5v-2H7v-3zm-2-4h2V7h3V5H5v5zm12 7h-3v2h5v-5h-2v3zM14 5v2h3v3h2V5h-5z"/>
        </svg>
        {{ isFullscreen ? '退出全屏' : '全屏' }}
      </button>
    </div>

    <div
      class="video-grid"
      :class="{ fullscreen: isFullscreen }"
      :style="fullscreenGridStyle"
      id="videoGrid"
    >
      <!-- 看板级全屏：右上角热区悬停才显示"退出全屏"按钮，平时隐藏不挡画面 -->
      <div v-if="isFullscreen" class="fs-hotspot grid-hotspot" title="退出全屏" @click="toggleFullscreen">
        <button class="fs-float-btn" type="button" aria-label="退出全屏">
          <svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor">
            <path d="M5 16h3v3h2v-5H5v2zm3-8H5v2h5V5H8v3zm6 11h2v-3h3v-2h-5v5zm2-11V5h-2v5h5V8h-3z"/>
          </svg>
          退出全屏
        </button>
      </div>

      <div
        class="video-cell"
        v-for="task in runningTasks"
        :key="task.id"
        :class="{ 'single-fullscreen': fullscreenTaskId === task.id }"
      >
        <div class="video-cell-media" ref="mediaContainers" :data-task-id="task.id">
          <!-- 核心缩放适配层：使用等比例 transform scale 完美还原大型播放器的内部比例 -->
          <div class="video-scale-wrapper">
            <div class="video-scale-inner" :style="getScaleStyle(task.id)">
              <VideoPlayer 
                :task-id="task.id" 
                :ws-url="wsStreamUrl" 
                :show-records-panel="false" 
                class="dashboard-video-player" 
                @time-update="(time) => streamTimes[task.id] = time"
              />
            </div>
          </div>
          
          <span class="live-badge"><span class="dot"></span>LIVE</span>

          <!-- 单屏全屏按钮：左上角/右上角热区悬停显示；单屏全屏时仅右上角热区显示"缩小" -->
          <div class="fs-hotspot cell-hotspot">
            <button
              class="fs-float-btn cell-fs-btn"
              type="button"
              :aria-label="fullscreenTaskId === task.id ? '缩小' : '全屏'"
              @click.stop="toggleCellFullscreen(task.id)"
            >
              <svg v-if="fullscreenTaskId === task.id" viewBox="0 0 24 24" width="14" height="14" fill="currentColor">
                <path d="M5 16h3v3h2v-5H5v2zm3-8H5v2h5V5H8v3zm6 11h2v-3h3v-2h-5v5zm2-11V5h-2v5h5V8h-3z"/>
              </svg>
              <svg v-else viewBox="0 0 24 24" width="14" height="14" fill="currentColor">
                <path d="M7 14H5v5h5v-2H7v-3zm-2-4h2V7h3V5H5v5zm12 7h-3v2h5v-5h-2v3zM14 5v2h3v3h2V5h-5z"/>
              </svg>
              {{ fullscreenTaskId === task.id ? '缩小' : '全屏' }}
            </button>
          </div>

          <div class="video-cell-overlay">
            <span class="video-cell-task-name">{{ task.name }}</span>
            <span class="video-cell-duration">{{ formatDuration(streamTimes[task.id] ?? task.cumulative_running_seconds) }}</span>
          </div>
        </div>
      </div>
      
      <!-- Empty states if no tasks -->
      <div class="video-cell empty-cell" v-if="runningTasks.length === 0">
        <div class="video-cell-media">
          <div class="video-cell-placeholder">
            <div class="icon">
              <svg viewBox="0 0 24 24" width="18" height="18" fill="currentColor">
                <path d="M12 2C6.48 2 2 6.48 2 12s4.48 10 10 10 10-4.48 10-10S17.52 2 12 2zm-2 15l-5-5 1.41-1.41L10 14.17l7.59-7.59L19 8l-9 9z"/>
              </svg>
            </div>
            <div class="text">暂无执行中的监控任务</div>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch, type CSSProperties } from 'vue'
import { tasksApi, type Task } from '@/api/tasks'
import VideoPlayer from '@/components/VideoPlayer.vue'

const runningTasks = ref<Task[]>([])
/** 看板整体全屏（网格铺满视口）。 */
const isFullscreen = ref(false)
/** 单个小屏全屏（只把某一路画面放大到整个视口）。 */
const fullscreenTaskId = ref<string | null>(null)
let pollTimer: any = null
const mediaContainers = ref<HTMLElement[]>([])
const scaleMap = ref<Record<string, number>>({})
const streamTimes = ref<Record<string, number>>({})
let resizeObserver: ResizeObserver | null = null

const wsStreamUrl = computed(() => {
  const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
  const host = window.location.host
  return `${protocol}//${host}/ws/stream`
})

// 基准尺寸：我们采用 1024x640 (16:10) 的比例，这样 16:9 的视频在垂直居中时，底部会自然留出黑边，用来放置文字 overlay，避免遮挡画面。
const NATIVE_WIDTH = 1024
const NATIVE_HEIGHT = 640

/**
 * 仅看板级全屏时启用自动排版：1 路 = 1 列；2~4 路 = 2 列；5~9 路 = 3 列；
 * 10 路及以上 = 4 列（MAX_STREAM_TASKS 最大 16，即 4×4），并按 rows = ceil(count / cols)
 * 等分视口高度，保证所有画面都在屏幕内。
 *
 * 普通页面保持默认的 4 列小屏网格（由 CSS `.video-grid` 决定），不因任务数量变少而把
 * 单个小屏放大铺满整页；需要大画面时由用户主动点右上角“全屏”或单屏全屏。
 */
const fullscreenGridStyle = computed<CSSProperties>(() => {
  if (!isFullscreen.value) return {}
  const count = Math.max(1, runningTasks.value.length)
  const cols = count <= 1 ? 1 : count <= 4 ? 2 : count <= 9 ? 3 : 4
  const rows = Math.ceil(count / cols)
  return {
    gridTemplateColumns: `repeat(${cols}, minmax(0, 1fr))`,
    gridTemplateRows: `repeat(${rows}, minmax(0, 1fr))`,
  }
})

async function fetchRunningTasks() {
  try {
    const res = await tasksApi.list({ limit: 100, status: 'running', task_type: 'stream' })
    runningTasks.value = res.items
    // 正在单屏全屏的任务停止后自动退出全屏，避免停在一张不再更新的画面上。
    if (fullscreenTaskId.value && !res.items.some((task) => task.id === fullscreenTaskId.value)) {
      fullscreenTaskId.value = null
    }
    nextTick(() => {
      updateObservers()
    })
  } catch (e) {
    console.error('Failed to fetch running tasks', e)
  }
}

function updateObservers() {
  if (resizeObserver) {
    resizeObserver.disconnect()
  }
  
  resizeObserver = new ResizeObserver((entries) => {
    for (const entry of entries) {
      const target = entry.target as HTMLElement
      const taskId = target.getAttribute('data-task-id')
      if (taskId) {
        // 同时按宽高取较小比例：全屏后小屏可能是宽屏比例（如 16:9 视口中的 2×2），
        // 只按宽度缩放会把画面高度放大到超出容器，导致看板整体溢出屏幕。
        const { width, height } = entry.contentRect
        const scale = Math.min(width / NATIVE_WIDTH, height / NATIVE_HEIGHT)
        scaleMap.value[taskId] = Math.max(scale, 0.01)
      }
    }
  })
  
  if (mediaContainers.value) {
    mediaContainers.value.forEach(el => {
      if (el) resizeObserver!.observe(el)
    })
  }
}

function getScaleStyle(taskId: string): CSSProperties {
  const scale = scaleMap.value[taskId] ?? 1
  return {
    position: 'absolute',
    left: '50%',
    top: '50%',
    width: `${NATIVE_WIDTH}px`,
    height: `${NATIVE_HEIGHT}px`,
    transform: `translate(-50%, -50%) scale(${scale})`,
  }
}

function formatDuration(seconds: number) {
  if (!seconds || isNaN(seconds)) return '00:00:00'
  const h = Math.floor(seconds / 3600)
  const m = Math.floor((seconds % 3600) / 60)
  const s = Math.floor(seconds % 60)
  return `${h.toString().padStart(2, '0')}:${m.toString().padStart(2, '0')}:${s.toString().padStart(2, '0')}`
}

function toggleFullscreen() {
  fullscreenTaskId.value = null
  isFullscreen.value = !isFullscreen.value
}

function toggleCellFullscreen(taskId: string) {
  if (fullscreenTaskId.value === taskId) {
    fullscreenTaskId.value = null
  } else {
    // 单屏全屏时先退出看板级全屏，避免两层 fixed 叠在一起。
    isFullscreen.value = false
    fullscreenTaskId.value = taskId
  }
  // 全屏切换后容器尺寸变化，ResizeObserver 会自动重算缩放；这里再补一次兜底。
  nextTick(() => {
    setTimeout(updateObservers, 60)
  })
}

function handleKeydown(e: KeyboardEvent) {
  if (e.key !== 'Escape') return
  if (fullscreenTaskId.value) {
    fullscreenTaskId.value = null
  } else if (isFullscreen.value) {
    isFullscreen.value = false
  }
}

watch([fullscreenTaskId, isFullscreen], () => {
  nextTick(() => {
    setTimeout(updateObservers, 60)
  })
})

onMounted(() => {
  fetchRunningTasks()
  pollTimer = setInterval(fetchRunningTasks, 5000)
  document.addEventListener('keydown', handleKeydown)
})

onUnmounted(() => {
  if (pollTimer) clearInterval(pollTimer)
  if (resizeObserver) resizeObserver.disconnect()
  document.removeEventListener('keydown', handleKeydown)
})
</script>

<style scoped>
:root {
    --primary-blue: #4a90d9;
    --primary-hover: #3a7bc8;
    --primary-light: rgba(74, 144, 217, 0.08);
    --danger-red: #e85d26;
    --danger-light: rgba(232, 93, 38, 0.08);
    --bg-primary: #f5f7fa;
    --bg-card: #ffffff;
    --bg-media: #0a0a0a;
    --text-primary: #1e293b;
    --text-secondary: #64748b;
    --text-muted: #94a3b8;
    --border-color: #e2e8f0;
    --shadow-card: 0 1px 3px rgba(0, 0, 0, 0.06), 0 1px 2px rgba(0, 0, 0, 0.04);
    --radius-sm: 6px;
    --font-body: 'Inter', -apple-system, BlinkMacSystemFont, sans-serif;
    --font-mono: 'SF Mono', 'Fira Code', 'Consolas', monospace;
}

.dashboard-container {
    max-width: 100%;
}

@keyframes pulse {
    0%, 100% { opacity: 1; box-shadow: 0 0 0 0 rgba(232, 93, 38, 0.4); }
    50% { opacity: 0.7; box-shadow: 0 0 0 4px rgba(232, 93, 38, 0); }
}

.monitor-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    margin-bottom: 0;
    background: var(--bg-card, #ffffff);
    border: 1px solid var(--border-color, #e2e8f0);
    border-bottom: none;
    padding: 12px 16px;
    border-radius: 0;
}

.monitor-title {
    font-size: 14px;
    font-weight: 600;
    color: var(--text-primary, #1e293b);
}

.monitor-count {
    font-size: 12px;
    color: var(--text-muted, #94a3b8);
    margin-left: 8px;
    font-weight: 400;
}

.fullscreen-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 6px 14px;
    border: 1px solid var(--border-color, #e2e8f0);
    background: var(--bg-card, #ffffff);
    border-radius: var(--radius-sm, 6px);
    font-size: 12px;
    color: var(--text-secondary, #64748b);
    cursor: pointer;
    transition: all 0.15s;
    font-family: var(--font-body);
}

.fullscreen-btn:hover {
    border-color: var(--primary-blue, #4a90d9);
    color: var(--primary-blue, #4a90d9);
    background: var(--primary-light, rgba(74, 144, 217, 0.08));
}

.fullscreen-btn svg {
    width: 14px;
    height: 14px;
}

.video-grid {
    display: grid;
    grid-template-columns: repeat(4, 1fr);
    gap: 0;
    border: 1px solid var(--border-color, #e2e8f0);
    border-top: none;
    border-radius: 0;
    overflow: hidden;
}

.video-cell {
    background: var(--bg-card, #ffffff);
    border: 1px solid var(--border-color, #e2e8f0);
    border-radius: 0;
    overflow: hidden;
    box-shadow: var(--shadow-card, 0 1px 3px rgba(0, 0, 0, 0.06));
    transition: all 0.15s;
}

.video-cell:hover {
    border-color: var(--primary-blue, #4a90d9);
    box-shadow: var(--shadow-card, 0 1px 3px rgba(0, 0, 0, 0.06)), 0 0 0 1px var(--primary-blue, #4a90d9);
}

.video-cell-media {
    position: relative;
    aspect-ratio: 16 / 10;
    background: var(--bg-media, #0a0a0a);
    display: flex;
    align-items: center;
    justify-content: center;
    overflow: hidden;
}

/* 核心缩放容器 */
.video-scale-wrapper {
    position: absolute;
    inset: 0;
    overflow: hidden;
}

.video-scale-inner {
    transform-origin: center center;
}

.dashboard-video-player {
    width: 100%;
    height: 100%;
    pointer-events: none; /* 在缩小面板中禁用误触原生控制栏 */
}

/* 移除原生播放器的多余内外边距和底色，保证纯净贴合 */
:deep(.dashboard-video-player .video-player-container) {
    height: 100% !important;
    min-height: 0 !important;
    gap: 0;
}
:deep(.dashboard-video-player .video-player) {
    border-radius: 0 !important;
    border: none !important;
    box-shadow: none !important;
    background: transparent !important;
}

/* 强制隐藏原生的控制按钮，因为看板统一由外部叠加 UI 管理 */
:deep(.dashboard-video-player .controls),
:deep(.dashboard-video-player .history-seekbar-container),
:deep(.dashboard-video-player .detection-records-panel) {
    display: none !important;
}

.video-cell-placeholder {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    color: rgba(255, 255, 255, 0.25);
    gap: 6px;
    z-index: 2;
}

.video-cell-placeholder .icon {
    width: 32px;
    height: 32px;
    border: 1.5px dashed rgba(255, 255, 255, 0.12);
    border-radius: 8px;
    display: flex;
    align-items: center;
    justify-content: center;
    font-size: 14px;
}

.video-cell-placeholder .text {
    font-size: 11px;
}

.live-badge {
    position: absolute;
    top: 8px;
    left: 8px;
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 3px 8px;
    background: rgba(232, 93, 38, 0.15);
    border: 1px solid rgba(232, 93, 38, 0.3);
    border-radius: 20px;
    color: var(--danger-red, #e85d26);
    font-size: 9px;
    font-weight: 700;
    letter-spacing: 0.5px;
    backdrop-filter: blur(4px);
    z-index: 10;
}

.live-badge .dot {
    width: 4px;
    height: 4px;
    border-radius: 50%;
    background: var(--danger-red, #e85d26);
    animation: pulse 1.5s infinite;
}

.video-cell-overlay {
    position: absolute;
    bottom: 0;
    left: 0;
    right: 0;
    padding: 6px 10px;
    background: linear-gradient(transparent, rgba(0, 0, 0, 0.75));
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
    z-index: 10;
}

.video-cell-task-name {
    font-size: 11px;
    font-weight: 500;
    color: #fff;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
}

.video-cell-duration {
    font-size: 10px;
    font-family: var(--font-mono, 'SF Mono', monospace);
    color: rgba(255, 255, 255, 0.7);
    flex-shrink: 0;
}

/* Fullscreen mode：网格等分视口，单元格铺满但不溢出屏幕 */
.video-grid.fullscreen {
    position: fixed;
    inset: 0;
    width: 100vw;
    height: 100vh;
    box-sizing: border-box;
    z-index: 9999;
    background: #0a0a0a;
    padding: 12px;
    display: grid;
    gap: 8px;
    overflow: hidden;
}

.video-grid.fullscreen .video-cell {
    width: auto;
    height: 100%;
    min-width: 0;
    min-height: 0;
    display: flex;
    box-sizing: border-box;
    border: 1px solid rgba(40, 40, 40, 0.8);
    border-radius: 6px;
    box-shadow: none;
    overflow: hidden;
}

.video-grid.fullscreen .video-cell-media {
    width: 100%;
    height: 100%;
    aspect-ratio: auto;
}

.video-grid.fullscreen .video-cell:hover {
    border-color: rgba(74, 144, 217, 0.5);
}

/* 全屏悬浮按钮：右上角热区，悬停才出现，平时完全透明不遮挡画面 */
.fs-hotspot {
    position: absolute;
    top: 0;
    right: 0;
    z-index: 40;
    padding: 8px;
    display: flex;
    justify-content: flex-end;
    align-items: flex-start;
}

.grid-hotspot {
    position: fixed;
    top: 8px;
    right: 8px;
    z-index: 10001;
    width: 132px;
    height: 56px;
}

.fs-float-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 6px 12px;
    border-radius: 6px;
    border: 1px solid rgba(255, 255, 255, 0.22);
    background: rgba(15, 23, 42, 0.72);
    color: #fff;
    font-size: 12px;
    line-height: 1;
    cursor: pointer;
    backdrop-filter: blur(6px);
    opacity: 0;
    pointer-events: none;
    transition: opacity 0.18s ease, background 0.18s ease;
    font-family: var(--font-body);
}

.fs-float-btn:hover {
    background: rgba(74, 144, 217, 0.9);
    border-color: rgba(74, 144, 217, 0.9);
}

/* 看板级全屏按钮：悬停右上角热区显示 */
.grid-hotspot:hover .fs-float-btn,
.grid-hotspot:focus-within .fs-float-btn {
    opacity: 1;
    pointer-events: auto;
}

/* 小屏全屏按钮：平时隐藏，鼠标移入该小屏才显示 */
.video-cell:hover .cell-fs-btn {
    opacity: 1;
    pointer-events: auto;
}

/* 单屏全屏状态下：整屏悬停不显示，只有移到右上角热区才显示"缩小" */
.video-cell.single-fullscreen .cell-fs-btn {
    opacity: 0;
    pointer-events: none;
}

.video-cell.single-fullscreen .cell-hotspot:hover .cell-fs-btn,
.video-cell.single-fullscreen .cell-hotspot:focus-within .cell-fs-btn {
    opacity: 1;
    pointer-events: auto;
}

/* 单屏全屏：该小屏铺满视口，位于最上层 */
.video-cell.single-fullscreen {
    position: fixed;
    inset: 0;
    width: 100vw;
    height: 100vh;
    box-sizing: border-box;
    z-index: 10000;
    border: none;
    border-radius: 0;
    background: #000;
    box-shadow: none;
}

.video-cell.single-fullscreen .video-cell-media {
    width: 100%;
    height: 100%;
    aspect-ratio: auto;
    border-radius: 0;
}

.video-cell.single-fullscreen .cell-hotspot {
    padding: 14px;
    width: 140px;
    height: 64px;
}
</style>
