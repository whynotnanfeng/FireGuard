import axios from 'axios'
import { message } from 'ant-design-vue'

// FastAPI 校验错误条目（422 时 detail 是数组）
interface ValidationErrorItem {
  msg?: string
}

const request = axios.create({
  baseURL: '/api',
  timeout: 60000,
})

// 相同错误在短时间内只弹一次：轮询请求同时失败时避免堆叠多个相同的错误提示。
let lastErrorToast = { message: '', at: 0 }

// ── V1.2.66: Global Circuit Breaker for Robust Cleanup ────────────────────────
export const terminatingTasks = new Set<string>()

// ── Request interceptor: attach JWT & implement Circuit Breaker ────────────────
request.interceptors.request.use((config) => {
  // 1. Circuit Breaker: Block requests to tasks that are being deleted
  if (config.url) {
    for (const taskId of terminatingTasks) {
      if (config.url.includes(`/tasks/${taskId}`)) {
        console.warn(`[CircuitBreaker] Blocking request to terminating task: ${taskId}`)
        // Cancel the request immediately
        const controller = new AbortController()
        config.signal = controller.signal
        controller.abort('Task is terminating')
        break
      }
    }
  }

  const token = localStorage.getItem('token')
  if (token) {
    config.headers.Authorization = `Bearer ${token}`
  }
  return config
})

request.interceptors.response.use(
  (res) => res.data,
  (err) => {
    const status = err.response?.status
    const detail = err.response?.data?.detail

    // Avoid redirect loops when already on the login page
    if (status === 401) {
      localStorage.removeItem('token')
      const isLoginRequest = err.config?.url?.includes('/auth/login')
      if (!isLoginRequest) {
        window.location.href = '/login'
      }
      return Promise.reject(err)
    }

    const errorMsg =
      typeof detail === 'string'
        ? detail
        : Array.isArray(detail)
        ? detail.map((e: ValidationErrorItem) => e.msg).join('; ')
        : err.message || '请求失败'

    // 409 and canceled errors are handled by the caller；上传等需要自定义重试的请求可带
    // skipErrorToast 由调用方统一提示。
    const skipToast = Boolean((err.config as { skipErrorToast?: boolean } | undefined)?.skipErrorToast)
    const now = Date.now()
    if (status !== 409 && !axios.isCancel(err) && err.message !== 'canceled' && !skipToast) {
      if (errorMsg !== lastErrorToast.message || now - lastErrorToast.at > 1500) {
        message.error(errorMsg)
        lastErrorToast = { message: errorMsg, at: now }
      }
    }
    return Promise.reject(err)
  }
)

export default request
