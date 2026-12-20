<template>
  <div
    v-if="(isDetectionStale && streamState === 'running') || streamState === 'model_loading'"
    class="stale-detection-badge"
  >
    <span class="stale-dot"></span>
    <span class="stale-text">
      {{ streamState === 'model_loading' ? t('player.status.detectionInitializing') : t('player.status.detectionRecovering') }}
    </span>
  </div>

  <div v-if="showVideoOverlay" class="video-overlay-inner">
    <template v-if="streamState === 'connecting'">
      <div class="state-icon connecting-pulse"></div>
      <div class="state-label">{{ t('player.status.connecting') }}</div>
    </template>
    <template v-else-if="streamState === 'loading' || streamState === 'model_loading'">
      <div class="state-icon loading-bar-wrap">
        <div class="loading-bar"></div>
      </div>
      <div class="state-label">{{ t('player.status.preparing') }}</div>
    </template>
    <template v-else-if="streamState === 'retry'">
      <div class="state-icon retry-spin"></div>
      <div class="state-label">{{ t('player.status.retrying', { attempt: retryAttempt, max: retryMax }) }}</div>
    </template>
    <template v-else-if="streamState === 'buffering'">
      <div class="state-icon loading-bar-wrap">
        <div class="loading-bar"></div>
      </div>
      <div class="state-label">{{ t('player.status.buffering') }}</div>
    </template>
    <template v-else-if="streamState === 'running' && !isVideoActuallyPlaying">
      <div class="state-icon loading-bar-wrap">
        <div class="loading-bar"></div>
      </div>
      <div class="state-label">{{ t('player.status.buffering') }}</div>
    </template>
    <template v-else-if="streamState === 'recovering'">
      <div class="state-icon connecting-pulse"></div>
      <div class="state-label">{{ t('player.status.reconnecting') }}</div>
    </template>
  </div>
</template>

<script setup lang="ts">
import { t } from '@/i18n/zh-CN'

defineProps<{
  streamState: string
  isDetectionStale: boolean
  showVideoOverlay: boolean
  isVideoActuallyPlaying: boolean
  retryAttempt: number
  retryMax: number
}>()
</script>

<style scoped>
.video-overlay-inner {
  position: absolute;
  inset: 0;
  z-index: 10;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 16px;
  background: rgba(0, 0, 0, 0.1);
  backdrop-filter: none;
  transition: all 0.3s ease;
}

.stale-detection-badge {
  position: absolute;
  top: 12px;
  right: 12px;
  z-index: 20;
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 12px;
  background: rgba(255, 77, 79, 0.85);
  border-radius: 6px;
  backdrop-filter: blur(4px);
  animation: stale-pulse 2s ease-in-out infinite;
}

.stale-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: #fff;
  animation: stale-dot-blink 1s ease-in-out infinite;
}

.stale-text {
  font-size: 12px;
  font-weight: 600;
  color: #fff;
  white-space: nowrap;
}

@keyframes stale-pulse {
  0%, 100% { opacity: 1; }
  50% { opacity: 0.7; }
}

@keyframes stale-dot-blink {
  0%, 100% { opacity: 1; }
  50% { opacity: 0.3; }
}

.state-label {
  font-size: 16px;
  font-weight: 600;
  color: #e0e0e0;
}

.connecting-pulse {
  width: 48px;
  height: 48px;
  border-radius: 50%;
  background: rgba(64, 158, 255, 0.3);
  border: 2px solid #409eff;
  animation: pulse 1.5s ease-in-out infinite;
}

@keyframes pulse {
  0%, 100% { transform: scale(1); opacity: 1; }
  50% { transform: scale(1.2); opacity: 0.6; }
}

.retry-spin {
  width: 40px;
  height: 40px;
  border-radius: 50%;
  border: 3px solid transparent;
  border-top-color: #fa8c16;
  border-right-color: #fa8c16;
  animation: spin 1s linear infinite;
}

@keyframes spin {
  to { transform: rotate(360deg); }
}

.loading-bar-wrap {
  width: 120px;
  height: 4px;
  background: #222;
  border-radius: 2px;
  overflow: hidden;
}

.loading-bar {
  height: 100%;
  background: linear-gradient(90deg, #409eff, #67c23a);
  border-radius: 2px;
  animation: loading-slide 1.4s ease-in-out infinite;
}

@keyframes loading-slide {
  0% { transform: translateX(-100%); }
  100% { transform: translateX(200%); }
}
</style>
