<template>
  <div class="login-container">
    <div class="login-card fade-in">
      <div class="header">
        <div class="logo-icon">
          <FireOutlined />
        </div>
        <h1 class="brand-title">火灾智能监测系统</h1>
        <p class="brand-subtitle">FIRE GUARD</p>
      </div>

      <a-form :model="form" @keyup.enter="handleSubmit" class="login-form">
        <a-form-item>
          <a-input 
            v-model:value="form.username" 
            placeholder="用户名" 
            class="login-input"
            size="large"
          >
            <template #prefix><UserOutlined class="icon-prefix" /></template>
          </a-input>
        </a-form-item>
        <a-form-item>
          <a-input-password 
            v-model:value="form.password" 
            placeholder="密码" 
            class="login-input"
            size="large"
          >
            <template #prefix><LockOutlined class="icon-prefix" /></template>
          </a-input-password>
        </a-form-item>
        
        <div class="form-actions">
           <span class="toggle-mode" @click="isRegister = !isRegister">
            {{ isRegister ? '已有账号？去登录' : '没有账号？注册' }}
           </span>
        </div>

        <a-button 
          type="primary" 
          class="submit-btn" 
          :loading="loading" 
          @click="handleSubmit"
        >
          {{ isRegister ? '注册并登录' : '登 录' }}
        </a-button>
        
      </a-form>

      <div class="system-footer">
         <span class="status-dot"></span>
         系统运行中
         <span v-if="isRegister" class="footer-sep">·</span>
         <span v-if="isRegister">注册后自动登录</span>
         <template v-if="portable">
           <span class="footer-sep">·</span>
           <a class="shutdown-link" @click="shutdownService">退出后台服务</a>
         </template>
      </div>
    </div>

    <div v-if="shutdownDone" class="shutdown-overlay">
      <div class="shutdown-card">
        <div class="shutdown-icon" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round">
            <path d="M12 3v9" />
            <path d="M18.36 6.64a9 9 0 1 1-12.73 0" />
          </svg>
        </div>
        <h2>FireGuard 已退出</h2>
        <p>后台服务已停止，端口已释放，可安全关闭此页面。</p>
        <a-button type="primary" @click="closePage">关闭页面</a-button>
        <div class="shutdown-hint">若浏览器不允许脚本关闭标签页，页面会自动切换为空白页，按 Ctrl+W 关闭即可。</div>
      </div>
    </div>
  </div>
</template>

<script setup lang="ts">
import { ref, reactive, onMounted } from 'vue'
import { useAuthStore } from '@/stores/auth'
import { Modal, message } from 'ant-design-vue'
import { UserOutlined, LockOutlined, FireOutlined } from '@ant-design/icons-vue'

const authStore = useAuthStore()
const isRegister = ref(false)
const loading = ref(false)
// 便携版登录页也提供「退出后台服务」：无需登录即可停止本机服务。
const portable = ref(false)
const shutdownDone = ref(false)

onMounted(async () => {
  try {
    const resp = await fetch('/api/health')
    if (resp.ok) {
      const info = await resp.json()
      portable.value = !!info.portable
    }
  } catch {
    // 服务未启动或网络异常时不显示退出入口
  }
})

function closePage() {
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

function shutdownService() {
  Modal.confirm({
    title: '退出后台服务',
    content: '确定要关闭 FireGuard 后台服务吗？正在运行的检测任务会被停止，需要重新双击 FireGuard 才能再次使用。',
    okText: '退出服务',
    okType: 'danger',
    cancelText: '取消',
    onOk: async () => {
      try {
        const resp = await fetch('/api/system/shutdown', { method: 'POST' })
        if (!resp.ok) throw new Error(String(resp.status))
        shutdownDone.value = true
      } catch {
        message.error('退出失败，请运行 StopFireGuard.bat 或执行 FireGuard.exe stop')
      }
    },
  })
}

const form = reactive({
  username: '',
  password: ''
})

async function handleSubmit() {
  console.log('[Login] handleSubmit triggered', form.username)
  if (!form.username || !form.password) {
    message.warning('请输入用户名和密码')
    return
  }
  loading.value = true
  try {
    if (isRegister.value) {
      await authStore.register(form.username, form.password)
      message.success('注册成功')
    } else {
      await authStore.login(form.username, form.password)
      message.success('欢迎回来')
    }
  } catch (e: any) {
    console.error('Login error details:', e)
    
    let errorMsg = '登录失败，请检查网络连接'
    
    if (e.response) {
      const status = e.response.status
      const detail = e.response.data?.detail
      
      if (status === 401) {
        errorMsg = isRegister.value ? '注册失败：用户名或密码不符合要求' : '用户名或密码错误'
      } else if (status === 400 || status === 403 || status === 409 || status === 429) {
        errorMsg = typeof detail === 'string' && detail ? detail : '请求未能完成，请检查输入'
      } else if (status === 500) {
        errorMsg = '服务器内部错误，请联系管理员'
      } else if (detail) {
        errorMsg = typeof detail === 'string' ? detail : JSON.stringify(detail)
      }
    } else if (e.message) {
      errorMsg = e.message
    }
    
    message.error(errorMsg)
  } finally {
    loading.value = false
  }
}
</script>

<style scoped>
.login-container {
  min-height: 100vh;
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--bg-primary);
}

.login-card {
  background: var(--bg-card);
  width: 100%;
  max-width: 380px;
  padding: 40px 32px;
  border-radius: 12px;
  box-shadow: var(--shadow-card);
  border: 1px solid var(--border-color);
  margin: 0 16px;
}

.header {
  text-align: center;
  margin-bottom: 36px;
}

.logo-icon {
  width: 52px;
  height: 52px;
  background: linear-gradient(135deg, #ff6b35 0%, #f7c948 50%, #ff4444 100%);
  border-radius: 14px;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 26px;
  color: #fff;
  margin: 0 auto 16px;
  box-shadow: 0 4px 14px rgba(255, 107, 53, 0.25);
}

.brand-title {
  color: var(--text-primary);
  font-size: 24px;
  font-weight: 700;
  letter-spacing: 1px;
  margin: 0 0 6px 0;
}

.brand-subtitle {
  color: var(--text-muted);
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 2px;
  text-transform: uppercase;
  margin: 0;
}

.login-form {
  margin-bottom: 0;
}

:deep(.login-input) {
  border-radius: 8px;
  border: 1px solid var(--border-color);
  background: var(--bg-input);
  transition: all 0.2s;
}

:deep(.login-input:hover) {
  border-color: var(--primary-blue);
}

:deep(.login-input:focus-within) {
  border-color: var(--primary-blue);
  box-shadow: 0 0 0 3px rgba(74, 144, 217, 0.1);
}

:deep(.login-input .ant-input) {
  background: transparent;
  color: var(--text-primary);
  font-size: 14px;
}

.icon-prefix {
  color: var(--text-muted);
  font-size: 16px;
  margin-right: 8px;
}

.form-actions {
  display: flex;
  justify-content: flex-end;
  align-items: center;
  margin: 16px 0 24px 0;
}

.toggle-mode {
  color: var(--primary-blue);
  font-size: 13px;
  cursor: pointer;
  font-weight: 500;
  transition: opacity 0.2s;
}

.toggle-mode:hover {
  opacity: 0.8;
}

.footer-sep {
  opacity: 0.5;
}

.shutdown-link {
  color: var(--text-muted);
  cursor: pointer;
  text-decoration: underline;
  text-underline-offset: 2px;
}

.shutdown-link:hover {
  color: #e85d26;
}

.shutdown-overlay {
  position: fixed;
  inset: 0;
  z-index: 10000;
  display: flex;
  align-items: center;
  justify-content: center;
  background: rgba(15, 23, 42, 0.7);
}

.shutdown-card {
  padding: 26px 30px 22px;
  background: #fff;
  border-radius: 14px;
  text-align: center;
  width: min(380px, 90vw);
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

.shutdown-card h2 {
  margin: 0 0 8px;
  font-size: 17px;
  color: #1e293b;
}

.shutdown-card p {
  margin: 0 0 16px;
  font-size: 13px;
  color: #64748b;
  line-height: 1.6;
}

.shutdown-hint {
  margin-top: 10px;
  font-size: 12px;
  color: #94a3b8;
  line-height: 1.5;
}

.submit-btn {
  width: 100%;
  height: 42px;
  font-size: 15px;
  border-radius: 8px;
  font-weight: 600;
  letter-spacing: 1px;
}

.system-footer {
  margin-top: 32px;
  text-align: center;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 8px;
  color: var(--text-muted);
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 1.5px;
}

.status-dot {
  width: 6px;
  height: 6px;
  background-color: var(--success-green);
  border-radius: 50%;
}
</style>
