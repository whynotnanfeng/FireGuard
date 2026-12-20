<template>
  <div class="layout">
    <aside class="sidebar">
      <div class="logo">
        <div class="logo-icon">
          <FireOutlined />
        </div>
        <div class="logo-text">
          <h2>火灾智能监测系统</h2>
          <span class="logo-sub">FIRE GUARD</span>
        </div>
      </div>
      <nav class="nav-menu">
        <template v-for="item in visibleNav" :key="item.path">
          <router-link :to="item.path" class="nav-item" active-class="active">
            <span class="nav-icon"><component :is="item.icon" /></span>
            <span class="nav-label">{{ item.label }}</span>
          </router-link>
        </template>
      </nav>
      <div class="sidebar-footer">
        <div class="version-info">v3.0.0</div>
      </div>
    </aside>

    <div class="main-content">
      <header class="header">
        <div class="page-title">{{ pageTitle }}</div>
        <div class="user-info">
          <a-dropdown :trigger="['click']">
            <span class="dropdown-link" @click.prevent>
              <UserOutlined /> {{ authStore.user?.username || '用户' }}
              <span v-if="roleLabel" class="user-role-tag">{{ roleLabel }}</span>
            </span>
            <template #overlay>
              <a-menu>
                <a-menu-item v-if="authStore.systemInfo?.portable" key="shutdown" danger @click="handleCommand('shutdown')">
                  退出后台服务
                </a-menu-item>
                <a-menu-item key="logout" @click="handleCommand('logout')">退出登录</a-menu-item>
              </a-menu>
            </template>
          </a-dropdown>
        </div>
      </header>
      <main class="content-body">
        <router-view v-slot="{ Component }">
          <transition name="fade" mode="out-in">
            <component :is="Component" />
          </transition>
        </router-view>
      </main>

      <nav class="mobile-nav">
        <template v-for="item in visibleNav" :key="item.path">
          <router-link :to="item.path" class="mobile-nav-item" active-class="active">
            <component :is="item.icon" />
            <span>{{ item.short }}</span>
          </router-link>
        </template>
      </nav>
    </div>

    <!-- 显式退出后的兜底界面：服务已停止，提示用户关闭页面 -->
    <div v-if="shutdownDone" class="shutdown-overlay">
      <div class="shutdown-card">
        <div class="shutdown-icon" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round">
            <path d="M12 3v9" />
            <path d="M18.36 6.64a9 9 0 1 1-12.73 0" />
          </svg>
        </div>
        <h2>FireGuard 已退出</h2>
        <p>后台服务已停止，所有检测任务已结束，端口已释放。现在可以安全关闭此页面。</p>
        <a-button type="primary" size="large" @click="closePage">关闭页面</a-button>
        <div class="shutdown-hint">若浏览器不允许脚本关闭标签页，页面会自动切换为空白页，按 Ctrl+W 关闭即可。</div>
      </div>
    </div>
  </div>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue'
import { Modal, message } from 'ant-design-vue'
import { useAuthStore } from '@/stores/auth'
import { systemApi } from '@/api/system'
import { useRoute } from 'vue-router'
import {
  DashboardOutlined,
  UnorderedListOutlined,
  AppstoreOutlined,
  UserOutlined,
  FireOutlined,
  AlertOutlined,
  SafetyOutlined,
  TeamOutlined,
  ApartmentOutlined,
  AuditOutlined,
  ClusterOutlined,
  SafetyCertificateOutlined,
} from '@ant-design/icons-vue'

const authStore = useAuthStore()
const route = useRoute()

const ALL_NAV = [
  { path: '/monitor', label: '监控看板', short: '监控', icon: DashboardOutlined },
  { path: '/tasks', label: '任务管理', short: '任务', icon: UnorderedListOutlined },
  { path: '/models', label: '模型库', short: '模型', icon: AppstoreOutlined },
  { path: '/alerts', label: '告警中心', short: '告警', icon: AlertOutlined },
  { path: '/rules', label: '规则管理', short: '规则', icon: SafetyOutlined },
  { path: '/users', label: '用户管理', short: '用户', icon: TeamOutlined },
  { path: '/roles', label: '角色权限', short: '角色', icon: SafetyCertificateOutlined },
  { path: '/organizations', label: '组织架构', short: '组织', icon: ApartmentOutlined },
  { path: '/audit-logs', label: '审计日志', short: '审计', icon: AuditOutlined },
  { path: '/workers', label: 'Worker 调度', short: '调度', icon: ClusterOutlined },
]

/** 菜单按当前角色权限过滤：没有权限的页面不再展示，避免点进去只见 403。 */
const visibleNav = computed(() => ALL_NAV.filter((item) => authStore.canVisit(item.path)))

const PAGE_TITLES: Record<string, string> = {
  '/monitor': '监控看板',
  '/tasks': '任务管理',
  '/models': '模型库',
  '/alerts': '告警中心',
  '/rules': '规则管理',
  '/users': '用户管理',
  '/roles': '角色权限',
  '/organizations': '组织架构',
  '/audit-logs': '审计日志',
  '/workers': 'Worker 调度',
}

const ROLE_LABELS: Record<string, string> = {
  system_admin: '超级管理员',
  security_admin: '安全管理员',
  audit_admin: '审计管理员',
  org_admin: '组织管理员',
  operator: '操作员',
  viewer: '只读用户',
}

const roleLabel = computed(() =>
  authStore.roles
    .map((role) => authStore.roleNames[role] ?? ROLE_LABELS[role] ?? role)
    .join(' / '),
)

const pageTitle = computed(() => PAGE_TITLES[route.path] ?? '任务管理')

const shutdownDone = ref(false)

function closePage() {
  // 部分浏览器允许关闭当前标签页；不允许时（非脚本打开的页面）会在短暂延迟后
  // 切到空白页，避免停留在已停止服务的旧界面上。
  window.close()
  window.setTimeout(() => {
    if (!document.hidden) {
      window.open('', '_self')
      window.close()
      window.setTimeout(() => {
        if (!document.hidden) window.location.replace('about:blank')
      }, 120)
    }
  }, 120)
}

function handleCommand(cmd: string) {
  if (cmd === 'logout') {
    authStore.logout()
    return
  }
  if (cmd === 'shutdown') {
    Modal.confirm({
      title: '退出后台服务',
      content: '退出后会停止所有正在运行的检测任务并关闭后台服务，需要重新双击 FireGuard 才能再次使用。确定退出吗？',
      okText: '退出服务',
      okType: 'danger',
      cancelText: '取消',
      onOk: async () => {
        try {
          await systemApi.shutdown()
          shutdownDone.value = true
        } catch (err: any) {
          message.error(err?.response?.data?.detail || '退出服务失败，请尝试运行 StopFireGuard.bat 或执行 FireGuard.exe stop')
        }
      },
    })
  }
}
</script>

<style scoped>
.sidebar {
  width: 260px;
  background: #ffffff;
  border-right: 1px solid #e8ecf0;
  display: flex;
  flex-direction: column;
  position: relative;
  overflow: hidden;
}

.logo {
  height: 72px;
  display: flex;
  align-items: center;
  padding: 0 24px;
  gap: 14px;
  border-bottom: 1px solid #e8ecf0;
  position: relative;
  z-index: 1;
}

.logo-icon {
  width: 40px;
  height: 40px;
  background: linear-gradient(135deg, #ff6b35 0%, #f7c948 50%, #ff4444 100%);
  border-radius: 10px;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 20px;
  color: #fff;
  flex-shrink: 0;
  box-shadow: 0 4px 12px rgba(255, 107, 53, 0.3);
}

.logo-text {
  display: flex;
  flex-direction: column;
}

.logo-text h2 {
  font-size: 17px;
  font-weight: 700;
  color: #1a1a2e;
  margin: 0;
  letter-spacing: 0.5px;
  line-height: 1.2;
}

.logo-sub {
  font-size: 10px;
  color: #a0aec0;
  letter-spacing: 1.5px;
  font-weight: 600;
  text-transform: uppercase;
}

.nav-menu {
  padding: 20px 12px;
  display: flex;
  flex-direction: column;
  gap: 4px;
  flex: 1;
  position: relative;
  z-index: 1;
  overflow-y: auto;
}

.nav-item {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 12px 16px;
  color: #64748b;
  text-decoration: none;
  border-radius: 8px;
  transition: all 0.2s ease;
  font-weight: 500;
  font-size: 14px;
  position: relative;
}

.nav-icon {
  font-size: 18px;
  width: 20px;
  display: flex;
  align-items: center;
  justify-content: center;
  transition: color 0.2s;
}

.nav-label {
  transition: color 0.2s;
}

.nav-item:hover {
  background: #f1f5f9;
  color: #334155;
}

.nav-item.active {
  background: rgba(74, 144, 217, 0.08);
  color: var(--primary-blue);
  font-weight: 600;
}

.nav-item.active::before {
  content: '';
  position: absolute;
  left: 0;
  top: 50%;
  transform: translateY(-50%);
  width: 3px;
  height: 20px;
  background: var(--primary-blue);
  border-radius: 0 2px 2px 0;
}

.sidebar-footer {
  padding: 16px 24px;
  border-top: 1px solid #e8ecf0;
  position: relative;
  z-index: 1;
}

.version-info {
  font-size: 11px;
  color: #cbd5e1;
  text-align: center;
  letter-spacing: 0.5px;
}

.main-content {
  flex: 1;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  background: var(--bg-card);
}

.header {
  height: 64px;
  background: var(--bg-card);
  border-bottom: 1px solid var(--border-color);
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 0 28px;
}

.page-title {
  font-size: 18px;
  font-weight: 600;
  color: var(--text-primary);
}

.user-info {
  cursor: pointer;
}

.dropdown-link {
  color: var(--text-secondary);
  transition: color 0.2s;
  display: flex;
  align-items: center;
  gap: 6px;
  font-size: 14px;
}

.dropdown-link:hover {
  color: var(--primary-blue);
}

.content-body {
  flex: 1;
  padding: 24px 28px;
  overflow-y: auto;
  background: var(--bg-primary);
}

.layout {
  display: flex;
  height: 100vh;
  background: var(--bg-card);
}

.mobile-nav {
  display: none;
  height: 64px;
  background: #ffffff;
  border-top: 1px solid #e8ecf0;
  justify-content: space-around;
  align-items: center;
  padding-bottom: env(safe-area-inset-bottom);
  overflow-x: auto;
}

.mobile-nav-item {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 4px;
  color: #64748b;
  text-decoration: none;
  font-size: 12px;
  transition: all 0.2s;
  flex: 0 0 auto;
  min-width: 52px;
}

.mobile-nav-item span {
  font-size: 10px;
}

.mobile-nav-item.active {
  color: var(--primary-blue);
}

@media (max-width: 992px) {
  .sidebar {
    display: none;
  }
  .mobile-nav {
    display: flex;
  }
  .header {
    padding: 0 16px;
  }
  .content-body {
    padding: 16px;
  }
}

.fade-enter-active,
.fade-leave-active {
  transition: opacity 0.2s ease;
}

.fade-enter-from,
.fade-leave-to {
  opacity: 0;
}

.shutdown-overlay {
  position: fixed;
  inset: 0;
  z-index: 10000;
  display: flex;
  align-items: center;
  justify-content: center;
  background: rgba(15, 23, 42, 0.72);
  backdrop-filter: blur(4px);
}

.shutdown-card {
  width: min(420px, 90vw);
  padding: 28px 28px 24px;
  background: #fff;
  border-radius: 14px;
  text-align: center;
  box-shadow: 0 20px 50px rgba(0, 0, 0, 0.3);
}

.shutdown-icon {
  width: 52px;
  height: 52px;
  margin: 0 auto 12px;
  border-radius: 50%;
  background: rgba(82, 196, 26, 0.12);
  color: #389e0d;
  display: flex;
  align-items: center;
  justify-content: center;
}

.shutdown-icon svg {
  width: 26px;
  height: 26px;
}

.shutdown-hint {
  margin-top: 10px;
  font-size: 12px;
  line-height: 1.55;
  color: #94a3b8;
}

.shutdown-card h2 {
  margin: 0 0 8px;
  font-size: 18px;
  color: #1e293b;
}

.shutdown-card p {
  margin: 0 0 18px;
  font-size: 13px;
  line-height: 1.7;
  color: #64748b;
}

.user-role-tag {
  margin-left: 8px;
  padding: 1px 8px;
  font-size: 11px;
  font-weight: 500;
  color: var(--primary-blue, #4a90d9);
  background: rgba(74, 144, 217, 0.1);
  border-radius: 10px;
}
</style>
