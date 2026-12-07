<template>
  <div v-if="visible" class="history-seekbar-container">
    <div class="seekbar-label" style="color: #eee; font-weight: 500; font-variant-numeric: tabular-nums;">
      {{ currentTimeStr }} / {{ maxTimeStr }}
    </div>
    <div
      ref="seekbarWrapRef"
      class="seekbar-wrap"
      style="position: relative;"
      @mousemove="handleHover"
      @mouseleave="showHoverTooltip = false"
    >
      <div v-if="showHoverTooltip" class="seekbar-tooltip" :style="{ left: hoverX + 'px' }">
        {{ hoverTimeAbs }}
      </div>
      <a-slider
        :value="sliderValue"
        :max="100"
        :tip-formatter="tipFormatter"
        @change="(v: number) => emit('change', v)"
        @afterChange="() => emit('after-change')"
      />
    </div>
  </div>
</template>

<script setup lang="ts">
import { ref } from 'vue'

const props = defineProps<{
  visible: boolean
  currentTimeStr: string
  maxTimeStr: string
  sliderValue: number
  /** 时间轴右端秒数，用于悬浮提示与滑块提示。 */
  maxSeconds: number
}>()

const emit = defineEmits<{
  (e: 'change', percent: number): void
  (e: 'after-change'): void
}>()

const seekbarWrapRef = ref<HTMLElement | null>(null)
const showHoverTooltip = ref(false)
const hoverX = ref(0)
const hoverTimeAbs = ref('')

function formatDuration(seconds: number): string {
  const h = Math.floor(seconds / 3600)
  const m = Math.floor((seconds % 3600) / 60)
  const s = Math.floor(seconds % 60)
  const parts = [m, s].map(v => v.toString().padStart(2, '0'))
  if (h > 0) parts.unshift(h.toString())
  return parts.join(':')
}

function tipFormatter(val: number) {
  return formatDuration((val / 100) * props.maxSeconds)
}

function handleHover(e: MouseEvent) {
  if (!seekbarWrapRef.value || props.maxSeconds <= 0) return

  const rect = seekbarWrapRef.value.getBoundingClientRect()
  const x = e.clientX - rect.left
  const percent = Math.max(0, Math.min(1, x / rect.width))

  const hoverSeconds = percent * props.maxSeconds

  hoverX.value = x
  showHoverTooltip.value = true
  // 必须格式化秒数，绝对不能传入 Epoch 时间戳。
  hoverTimeAbs.value = formatDuration(hoverSeconds)
}
</script>

<style scoped>
.history-seekbar-container {
  padding: 14px 24px;
  background: linear-gradient(to top, rgba(0,0,0,0.8) 0%, rgba(0,0,0,0.4) 100%);
  backdrop-filter: blur(20px);
  display: flex;
  align-items: center;
  gap: 20px;
  border-top: 1px solid rgba(255, 255, 255, 0.08);
  position: absolute;
  bottom: 0;
  left: 0;
  right: 0;
  z-index: 30;
  box-shadow: 0 -10px 30px rgba(0,0,0,0.5);
}

.seekbar-label {
  font-size: 12px;
  color: #888;
  white-space: nowrap;
}

.seekbar-wrap {
  flex: 1;
  position: relative;
}

.seekbar-tooltip {
  position: absolute;
  bottom: 40px;
  transform: translateX(-50%);
  background: rgba(0, 0, 0, 0.85);
  color: #fff;
  padding: 4px 12px;
  border-radius: 4px;
  font-size: 12px;
  white-space: nowrap;
  pointer-events: none;
  z-index: 100;
  border: 1px solid rgba(255, 255, 255, 0.2);
  box-shadow: 0 4px 15px rgba(0, 0, 0, 0.5);
  font-variant-numeric: tabular-nums;
  animation: tooltipFadeIn 0.2s ease-out;
}

.seekbar-tooltip::after {
  content: '';
  position: absolute;
  top: 100%;
  left: 50%;
  transform: translateX(-50%);
  border: 6px solid transparent;
  border-top-color: rgba(0, 0, 0, 0.85);
}

@keyframes tooltipFadeIn {
  from { opacity: 0; transform: translateX(-50%) translateY(5px); }
  to { opacity: 1; transform: translateX(-50%) translateY(0); }
}

.history-seekbar-container :deep(.ant-slider-rail) {
  background-color: rgba(255, 255, 255, 0.4) !important;
}

.history-seekbar-container :deep(.ant-slider-track) {
  background-color: var(--primary-color, #409eff) !important;
}
</style>
