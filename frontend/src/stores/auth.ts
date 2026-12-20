import { defineStore } from 'pinia'
import { ref, computed } from 'vue'
import { authApi, type UserRes } from '@/api/auth'
import { systemApi, type SystemInfo } from '@/api/system'
import type { Role } from '@/api/users'
import router from '@/router'

/**
 * 角色 → 可见页面。
 *
 * 与后端 RBAC 权限矩阵保持一致（多角色取并集）：
 * - 所有角色都能看：监控看板 / 任务 / 模型 / 告警 / 规则（操作员需要看规则来理解告警来源）
 * - 用户与组织：系统管理员
 * - 审计日志：系统管理员、审计管理员
 * - Worker 调度：系统管理员且仅平台版开启远程分发时
 */
const ROLE_PAGES: Record<Role, string[]> = {
  system_admin: ['/monitor', '/tasks', '/models', '/alerts', '/rules', '/users', '/organizations', '/roles', '/audit-logs', '/workers'],
  security_admin: ['/monitor', '/tasks', '/models', '/alerts', '/rules'],
  audit_admin: ['/audit-logs'],
  org_admin: ['/monitor', '/tasks', '/models', '/alerts', '/rules', '/users'],
  operator: ['/monitor', '/tasks', '/models', '/alerts', '/rules'],
  viewer: ['/monitor', '/tasks', '/models', '/alerts', '/rules'],
}

/** 页面 → 所需动作权限（自定义角色也按 /auth/me 下发的 permissions 生效）。 */
const PAGE_PERMISSION: Record<string, string> = {
  '/monitor': 'task_read',
  '/tasks': 'task_read',
  '/models': 'model_read',
  '/alerts': 'alert_read',
  '/rules': 'rule_read',
  '/users': 'user_manage',
  '/organizations': 'system_manage',
  '/roles': 'system_manage',
  '/audit-logs': 'audit_read',
  '/workers': 'system_manage',
}

export const useAuthStore = defineStore('auth', () => {
  const token = ref(localStorage.getItem('token') || '')
  const user = ref<UserRes | null>(null)
  const systemInfo = ref<SystemInfo | null>(null)

  const isLoggedIn = computed(() => !!token.value)
  const roles = computed<string[]>(() => user.value?.roles ?? [])
  const roleNames = computed<Record<string, string>>(() => user.value?.role_names ?? {})
  const permissions = computed<string[]>(() => user.value?.permissions ?? [])
  const isSuperAdmin = computed(() => roles.value.includes('system_admin'))

  /** 当前用户可访问的前端路由（不含 Worker 调度这类依赖运行形态的入口）。 */
  const allowedPaths = computed<string[]>(() => {
    const set = new Set<string>()
    // 优先按后端下发的动作权限决定（兼容自定义角色）；老响应缺 permissions 时退回内置角色表。
    if (user.value?.permissions) {
      const granted = new Set(permissions.value)
      for (const [path, permission] of Object.entries(PAGE_PERMISSION)) {
        if (granted.has(permission)) set.add(path)
      }
      // 自定义角色可能包含 user_manage 但不含 system_manage：组织树仍归系统管理页。
    } else {
      for (const role of roles.value) {
        for (const path of ROLE_PAGES[role as Role] ?? []) set.add(path)
      }
    }
    // 便携版单机执行没有 Worker 调度，即使系统管理员也不展示该入口。
    if (!systemInfo.value?.worker_scheduling) set.delete('/workers')
    return [...set]
  })

  function canVisit(path: string): boolean {
    return allowedPaths.value.includes(path)
  }

  async function login(username: string, password: string) {
    const res = await authApi.login({ username, password })
    token.value = res.access_token
    localStorage.setItem('token', res.access_token)
    await fetchMe()
    router.push(canVisit('/tasks') ? '/tasks' : (allowedPaths.value[0] || '/tasks'))
  }

  async function register(username: string, password: string) {
    await authApi.register({ username, password })
    await login(username, password)
  }

  async function fetchSystemInfo() {
    try {
      systemInfo.value = await systemApi.info()
    } catch {
      systemInfo.value = null
    }
  }

  async function fetchMe() {
    try {
      user.value = await authApi.me()
      await fetchSystemInfo()
    } catch (e) {
      console.warn('[AuthStore] fetchMe failed, logging out')
      logout()
    }
  }

  function logout() {
    token.value = ''
    user.value = null
    systemInfo.value = null
    localStorage.removeItem('token')
    router.push('/login')
  }

  if (token.value) {
    void fetchMe()
  }

  return {
    token,
    user,
    systemInfo,
    roles,
    roleNames,
    permissions,
    isSuperAdmin,
    allowedPaths,
    canVisit,
    isLoggedIn,
    login,
    register,
    logout,
    fetchMe,
    fetchSystemInfo,
  }
})
