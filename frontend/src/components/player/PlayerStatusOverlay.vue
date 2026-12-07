<template>
  <div class="overlay">
    <div class="state-icon exception-icon">&#9888;</div>
    <div class="state-label">{{ errorMsg || t('player.status.disconnected') }}</div>
    <div class="state-sub">{{ errorMsg ? t('player.status.hintWithError') : t('player.status.hintNoError') }}</div>
  </div>
</template>

<script setup lang="ts">
import { t } from '@/i18n/zh-CN'

defineProps<{
  errorMsg: string
}>()
</script>

<style scoped>
.overlay {
  position: absolute;
  inset: 0;
  z-index: 100; /* Exception overlay should be on top of everything */
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 12px;
  background: rgba(10, 10, 20, 0.95);
  backdrop-filter: blur(10px);
}

.state-label {
  font-size: 16px;
  font-weight: 600;
  color: #e0e0e0;
}

.state-sub {
  font-size: 13px;
  color: #666;
}
</style>
