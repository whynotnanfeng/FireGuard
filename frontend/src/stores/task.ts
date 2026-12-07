import { defineStore } from 'pinia'
import { ref } from 'vue'
import { tasksApi, type Task } from '@/api/tasks'
import type { TaskStatusNotification } from '@/api/ws'

// 只接受任务状态机内的取值；通知频道还会推送 `deleted`，它不写回任务状态。
const KNOWN_TASK_STATUSES: readonly string[] = [
  'pending',
  'queued',
  'initializing',
  'running',
  'completed',
  'failed',
  'exception',
]

export const useTaskStore = defineStore('task', () => {
  const tasks = ref<Task[]>([])
  const total = ref(0)
  const loading = ref(false)

  async function fetchTasks(params?: { skip?: number; limit?: number; status?: string; search?: string; task_type?: string; model_id?: string; description?: string; date_from?: string; date_to?: string }) {
    loading.value = true
    try {
      const res = await tasksApi.list(params)
      tasks.value = res.items
      total.value = res.total
    } finally {
      loading.value = false
    }
  }

  async function createTask(data: FormData) {
    const task = await tasksApi.create(data)
    tasks.value.unshift(task)
  }

  async function deleteTask(id: string) {
    await tasksApi.delete(id)
    tasks.value = tasks.value.filter((t) => t.id !== id)
    total.value--
  }

  async function checkGpuStatus() {
    return await tasksApi.checkGpuStatus()
  }

  /** 应用 `/ws/notifications` 的任务状态推送（字段由 `@/types/contracts` 生成）。 */
  function applyStatusNotification(notification: TaskStatusNotification) {
    const task = tasks.value.find((item) => item.id === notification.task_id)
    if (!task) return
    if (KNOWN_TASK_STATUSES.includes(notification.status)) {
      task.status = notification.status
    }
    if (notification.message) {
      task.error_msg = notification.message
    }
    // 只更新时间戳；其余字段等节流后的 fetchTasks 刷新。
    task.updated_at = new Date().toISOString()
  }

  return {
    tasks,
    total,
    loading,
    fetchTasks,
    createTask,
    deleteTask,
    checkGpuStatus,
    applyStatusNotification,
  }
})
