/**
 * 播放器内周期性任务的统一调度器。
 *
 * 组件里原本分散着运行时长计时、缓存清理、时钟校准、事件轮询等多个
 * setInterval，各自启停且页面切到后台仍在空转。这里收敛为单个基础 tick：
 * 注册的任务按各自周期执行，页面不可见时整体暂停，恢复可见后立即补执行一次。
 */
export interface PollTask {
  name: string
  intervalMs: number
  run: () => void
  /** 任务级开关，例如面板隐藏时不轮询。 */
  enabled?: () => boolean
}

export type PollerLike = Pick<ReturnType<typeof usePlayerPoller>, 'register'>

export function usePlayerPoller(tickMs = 200) {
  const tasks = new Map<string, PollTask>()
  const lastRun = new Map<string, number>()
  let timer: number | null = null
  let listening = false

  function isHidden(): boolean {
    return typeof document !== 'undefined' && document.visibilityState === 'hidden'
  }

  function runDue(force = false) {
    if (isHidden()) return
    const now = Date.now()
    for (const task of tasks.values()) {
      if (task.enabled && !task.enabled()) continue
      const last = lastRun.get(task.name) ?? 0
      if (force || now - last >= task.intervalMs) {
        lastRun.set(task.name, now)
        task.run()
      }
    }
  }

  function onVisibilityChange() {
    if (!isHidden()) runDue(true)
  }

  function start() {
    if (timer !== null) return
    if (!listening && typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', onVisibilityChange)
      listening = true
    }
    timer = window.setInterval(runDue, tickMs)
  }

  function stop() {
    if (timer !== null) {
      clearInterval(timer)
      timer = null
    }
    if (listening) {
      document.removeEventListener('visibilitychange', onVisibilityChange)
      listening = false
    }
  }

  function register(task: PollTask) {
    tasks.set(task.name, task)
    lastRun.delete(task.name)
  }

  function unregister(name: string) {
    tasks.delete(name)
    lastRun.delete(name)
  }

  return { register, unregister, start, stop, runDue }
}
