/**
 * 前端语言包（简体中文）。
 *
 * 当前仅支持 zh-CN，不提供语言切换 UI。后续接入 en-US 的方式：
 * 1. 新建 `frontend/src/i18n/en-US.ts`，导出与 `zhCN` 结构完全一致的对象；
 * 2. 维护一个 `locales` 映射（如 `{ 'zh-CN': zhCN, 'en-US': enUS }`）与当前语言变量，
 *    让 `t()` 从当前语言包按同一 key 取词即可，调用方无需改动；
 * 3. 若后续引入 vue-i18n，可直接用该对象初始化 `createI18n({ messages })`，
 *    本文件的 `t()` 作为无依赖回退实现保留。
 *
 * key 按「模块 → 用途」分组，例如 `player.status.connecting`、`player.controls.live`。
 */

/** 模板插值参数，占位符写法为 `${name}`。 */
export type TranslationParams = Record<string, string | number>

export const zhCN = {
  player: {
    aria: {
      videoPlayer: '视频播放器',
    },
    status: {
      connecting: '正在连接视频服务...',
      preparing: '正在准备监控画面...',
      retrying: '视频源连接波动，正在重试 (${attempt}/${max})',
      buffering: '画面加载中，请稍候...',
      reconnecting: '网络不稳定，尝试重连中...',
      detectionRecovering: '检测恢复中',
      detectionInitializing: '检测初始化中',
      disconnected: '连接中断',
      hintWithError: '请根据提示检查环境配置',
      hintNoError: '请检查网络或查看历史录像',
    },
    controls: {
      live: '实时监控',
      history: '历史回放',
      play: '播放',
      pause: '暂停',
      backToLive: '返回实时监控',
      switchToIr: '切换到 IR 原始流',
      switchToRgb: '切换到 RGB 原始流',
    },
    error: {
      historyUnavailable: '历史视频数据不可用',
      taskEndedNoHistory: '任务已结束，暂无历史视频数据',
      noVideoData: '暂无可用视频数据',
      connectTimeout: '连接推理引擎超时，请尝试刷新页面或重新执行任务',
      unknownVideoError: '视频连接发生未知错误',
      backendRestarted: '后端服务已重启，请刷新页面重新连接',
      connectionUnstable: '视频流连接持续不稳定，请检查网络后刷新页面',
      connectionClosedTaskStopped: '视频流连接已断开，且任务已停止',
      connectionClosedNoState: '视频流连接已断开，且无法同步后台状态',
    },
    message: {
      taskRemoved: '当前任务已被移除',
      playbackFailed: '播放失败: 视频流可能已断开',
      reachedEnd: '已播放至历史记录最末端',
    },
  },
} as const

/** 按点分路径从语言包中取出原始文案。 */
function resolvePath(root: unknown, path: string): string | undefined {
  let cursor: unknown = root
  for (const segment of path.split('.')) {
    if (cursor === null || typeof cursor !== 'object') return undefined
    cursor = (cursor as Record<string, unknown>)[segment]
  }
  return typeof cursor === 'string' ? cursor : undefined
}

/**
 * 取文案并做 `${name}` 插值。
 *
 * @param key 点分路径，如 `player.controls.live`
 * @param params 插值参数，如 `{ attempt: 2, max: 5 }`
 * @returns 渲染后的文案；缺失 key 时回退为 key 本身，便于开发期定位
 */
export function t(key: string, params?: TranslationParams): string {
  const template = resolvePath(zhCN, key)
  if (template === undefined) return key
  if (!params) return template
  return template.replace(/\$\{(\w+)\}/g, (match, name: string) => {
    if (!Object.prototype.hasOwnProperty.call(params, name)) return match
    return String(params[name])
  })
}
