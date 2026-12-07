<template>
  <div v-if="canControl" class="controls">
    <div class="mode-tag" :class="{ 'is-live': playMode !== 'history' }">
      {{ playMode === 'history' ? t('player.controls.history') : t('player.controls.live') }}
    </div>

    <a-divider type="vertical" border-color="rgba(255,255,255,0.2)" />

    <div class="controls-action-group">
      <a-tooltip :title="isActuallyPlaying ? t('player.controls.pause') : t('player.controls.play')">
        <a-button
          type="primary"
          shape="circle"
          class="play-pause-btn"
          @click="emit('toggle-play')"
        >
          <template #icon>
            <PauseOutlined v-if="isActuallyPlaying" />
            <CaretRightOutlined v-else />
          </template>
        </a-button>
      </a-tooltip>

      <a-tooltip :title="t('player.controls.backToLive')">
        <a-button
          v-show="playMode === 'history'"
          shape="circle"
          class="rollback-btn"
          style="margin-left: 12px;"
          @click="emit('jump-to-live')"
        >
          <template #icon><RollbackOutlined /></template>
        </a-button>
      </a-tooltip>

      <a-tooltip :title="currentChannel === 'annotated' ? t('player.controls.switchToIr') : t('player.controls.switchToRgb')">
        <a-button
          v-show="isDualStream"
          shape="circle"
          class="rollback-btn"
          style="margin-left: 12px;"
          @click="emit('toggle-channel')"
        >
          <template #icon><SwapOutlined /></template>
        </a-button>
      </a-tooltip>
    </div>
  </div>
</template>

<script setup lang="ts">
import { PauseOutlined, CaretRightOutlined, RollbackOutlined, SwapOutlined } from '@ant-design/icons-vue'
import type { ChannelId } from '@/composables/useChannelState'
import { t } from '@/i18n/zh-CN'

defineProps<{
  canControl: boolean
  playMode: 'live' | 'history'
  isActuallyPlaying: boolean
  isDualStream: boolean
  currentChannel: ChannelId
}>()

const emit = defineEmits<{
  (e: 'toggle-play'): void
  (e: 'jump-to-live'): void
  (e: 'toggle-channel'): void
}>()
</script>

<style scoped>
.controls {
  position: absolute;
  bottom: 80px;
  left: 50%;
  transform: translateX(-50%);
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 16px;
  background: rgba(0, 0, 0, 0.7);
  padding: 8px 24px;
  border-radius: 40px;
  backdrop-filter: blur(8px);
  opacity: 0;
  transition: opacity 0.3s, transform 0.3s;
  z-index: 40;
  border: 1px solid rgba(255, 255, 255, 0.15);
  box-shadow: 0 4px 20px rgba(0, 0, 0, 0.3);
}

/* 悬停显示由父级 .frame-container 控制（见 VideoPlayer 的 :deep 规则），
   子组件不反向依赖父级选择器。 */

.mode-tag {
  font-size: 11px;
  padding: 2px 8px;
  border-radius: 4px;
  background: #333;
  color: #aaa;
}

.mode-tag.is-live {
  background: rgba(255, 77, 79, 0.15);
  color: #ff4d4f;
  animation: blink 2s infinite;
}

@keyframes blink {
  0%, 100% { opacity: 1; }
  50% { opacity: 0.6; }
}

.rollback-btn {
  background: rgba(255, 255, 255, 0.15);
  color: #fff;
  border: none;
  box-shadow: 0 4px 12px rgba(0, 0, 0, 0.2);
}

.rollback-btn:hover {
  background: rgba(255, 255, 255, 0.25);
  color: #409eff;
  transform: scale(1.05);
}
</style>
