import { createRouter, createWebHistory } from 'vue-router'
import { useAuthStore } from '@/stores/auth'
import { authApi } from '@/api/auth'

// Lazy-loaded views
const Login = () => import('@/views/Login.vue')
const Layout = () => import('@/views/Layout.vue')
const TaskList = () => import('@/views/TaskList.vue')
const ModelList = () => import('@/views/ModelList.vue')
const MonitorDashboard = () => import('@/views/MonitorDashboard.vue')
const Alerts = () => import('@/views/Alerts.vue')
const Rules = () => import('@/views/Rules.vue')
const Users = () => import('@/views/Users.vue')
const Roles = () => import('@/views/Roles.vue')
const Organizations = () => import('@/views/Organizations.vue')
const AuditLogs = () => import('@/views/AuditLogs.vue')
const Workers = () => import('@/views/Workers.vue')

const router = createRouter({
  history: createWebHistory(),
  routes: [
    {
      path: '/login',
      component: Login,
      meta: { public: true },
    },
    {
      path: '/',
      component: Layout,
      children: [
        { path: '', redirect: '/tasks' },
        { path: 'monitor', component: MonitorDashboard },
        { path: 'tasks', component: TaskList },
        { path: 'models', component: ModelList },
        { path: 'alerts', component: Alerts },
        { path: 'rules', component: Rules },
        { path: 'users', component: Users },
        { path: 'roles', component: Roles },
        { path: 'organizations', component: Organizations },
        { path: 'audit-logs', component: AuditLogs },
        { path: 'workers', component: Workers },
      ],
    },
  ],
})

// Navigation guard
router.beforeEach(async (to) => {
  const auth = useAuthStore()
  if (!to.meta.public && !auth.isLoggedIn) {
    return '/login'
  }
  if (to.path === '/login' && auth.isLoggedIn) {
    return '/tasks'
  }
  if (to.meta.public) return true
  // 直接刷新页面时 /auth/me 可能还在路上：先等拿到身份再做页面级权限判断，
  // 避免刷新后先闪一下 403，或者把有权限的用户错误地挡在门外。
  if (!auth.user) {
    try {
      await authApi.me().then(async (me) => {
        auth.user = me
        await auth.fetchSystemInfo()
      })
    } catch {
      return '/login'
    }
  }
  if (!auth.canVisit(to.path)) {
    const fallback = auth.allowedPaths[0] || '/tasks'
    if (to.path !== fallback) return fallback
  }
  return true
})

export default router
