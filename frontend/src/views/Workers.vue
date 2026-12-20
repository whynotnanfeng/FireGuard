<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="Worker 调度属于系统运维动作（需要 SystemManage），请联系管理员分配角色。"
    />
    <a-result
      v-else-if="!schedulingEnabled"
      status="info"
      title="便携版无需 Worker 调度"
      sub-title="便携版 / 边缘版由本机进程直接执行全部任务（单机调度），不需要注册远程 Worker。只有平台版在启用远程分发（FIREGUARD_DISPATCH_MODE=worker）时，本页才用于查看 Worker 注册表、容量分配、排水与故障转移。"
    >
      <template #extra>
        <a-button type="primary" @click="$router.push('/tasks')">返回任务管理</a-button>
      </template>
    </a-result>
    <template v-else>
      <div class="toolbar">
        <div class="toolbar-left">
        </div>
        <div class="toolbar-right">
          <a-button :loading="loading" @click="loadAll">
            <template #icon><ReloadOutlined /></template>
            刷新
          </a-button>
          <a-button type="primary" :loading="failoverLoading" @click="handleFailover">
            手动 Failover
          </a-button>
        </div>
      </div>

      <div class="table-card">
        <div class="card-title">Worker 列表</div>
        <a-table
          :loading="loading"
          :data-source="workers"
          :columns="workerColumns"
          row-key="worker_id"
          :pagination="false"
          :scroll="{ x: 1290 }"
          size="middle"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'state'">
              <a-tag :color="stateColor(record.state)">
                {{ stateLabel(record.state) }}
              </a-tag>
              <a-tag v-if="!record.online" color="red">离线</a-tag>
            </template>

            <template v-else-if="column.key === 'gpu'">
              {{ record.capabilities?.gpu_model || 'CPU Only' }}
            </template>

            <template v-else-if="column.key === 'vram'">
              {{ record.capabilities?.vram_mb ?? 0 }} MiB
            </template>

            <template v-else-if="column.key === 'providers'">
              <a-tag v-for="ep in record.capabilities?.execution_providers || []" :key="ep">{{ ep }}</a-tag>
              <span v-if="!record.capabilities?.execution_providers?.length">—</span>
            </template>

            <template v-else-if="column.key === 'loaded_models'">
              <a-tag v-for="model in record.capabilities?.loaded_models || []" :key="model">{{ model }}</a-tag>
              <span v-if="!record.capabilities?.loaded_models?.length">—</span>
            </template>

            <template v-else-if="column.key === 'capacity'">
              流 {{ record.capabilities?.max_stream_tasks ?? 0 }} / 文件 {{ record.capabilities?.max_file_tasks ?? 0 }}
            </template>

            <template v-else-if="column.key === 'heartbeat'">
              {{ formatAge(record.heartbeat_age_ms) }}
            </template>

            <template v-else-if="column.key === 'action'">
              <a-space>
                <a-button
                  type="link"
                  size="small"
                  :disabled="record.state !== 'ready'"
                  :loading="drainLoading === `${record.worker_id}:false`"
                  @click="handleDrain(record, false)"
                >排水</a-button>
                <a-button
                  type="link"
                  size="small"
                  danger
                  :disabled="record.state !== 'ready'"
                  :loading="drainLoading === `${record.worker_id}:true`"
                  @click="handleDrain(record, true)"
                >强制排水</a-button>
              </a-space>
            </template>
          </template>
        </a-table>
      </div>

      <div class="table-card">
        <div class="card-title">当前分配</div>
        <a-table
          :loading="loading"
          :data-source="assignments"
          :columns="assignmentColumns"
          row-key="task_id"
          :pagination="false"
          :scroll="{ x: 900 }"
          size="small"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'reason'">
              <span class="reason" :title="record.reason">{{ record.reason }}</span>
            </template>
          </template>
        </a-table>
      </div>

      <div class="table-card">
        <div class="card-title">等待容量（Pending）</div>
        <a-table
          :loading="loading"
          :data-source="pending"
          :columns="pendingColumns"
          row-key="task_id"
          :pagination="false"
          :scroll="{ x: 1000 }"
          size="small"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'kind'">
              {{ record.kind === 'stream' ? '视频流' : '文件' }}
            </template>
            <template v-else-if="column.key === 'gpu_required'">
              <a-tag :color="record.gpu_required ? 'red' : 'default'">
                {{ record.gpu_required ? '需要 GPU' : '不限' }}
              </a-tag>
            </template>
            <template v-else-if="column.key === 'models'">
              <a-tag v-for="model in record.models || []" :key="model">{{ model }}</a-tag>
              <span v-if="!record.models?.length">—</span>
            </template>
          </template>
        </a-table>
      </div>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { message } from 'ant-design-vue'
import { useAuthStore } from '@/stores/auth'
import { ReloadOutlined } from '@ant-design/icons-vue'
import {
  workersApi,
  type Assignment,
  type TaskRequirement,
  type WorkerState,
  type WorkerView,
} from '@/api/workers'

const STATE_LABELS: Record<WorkerState, string> = {
  ready: '就绪',
  draining: '排水中',
  unhealthy: '失联',
}

const STATE_COLORS: Record<WorkerState, string> = {
  ready: 'green',
  draining: 'orange',
  unhealthy: 'red',
}

const workerColumns = [
  { title: 'Worker ID', dataIndex: 'worker_id', key: 'worker_id', width: 180, ellipsis: true },
  { title: '状态', key: 'state', width: 120 },
  { title: 'GPU', key: 'gpu', width: 190, ellipsis: true },
  { title: '显存', key: 'vram', width: 100 },
  { title: '执行后端', key: 'providers', width: 180 },
  { title: '已加载模型', key: 'loaded_models', width: 200 },
  { title: '容量', key: 'capacity', width: 130 },
  { title: '心跳', key: 'heartbeat', width: 110 },
  { title: '操作', key: 'action', width: 170, fixed: 'right' as const },
]

const assignmentColumns = [
  { title: '任务 ID', dataIndex: 'task_id', key: 'task_id', width: 220, ellipsis: true },
  { title: 'Worker', dataIndex: 'worker_id', key: 'worker_id', width: 180, ellipsis: true },
  { title: '评分', dataIndex: 'score', key: 'score', width: 90 },
  { title: '原因', key: 'reason', width: 360 },
]

const pendingColumns = [
  { title: '任务 ID', dataIndex: 'task_id', key: 'task_id', width: 220, ellipsis: true },
  { title: '类型', key: 'kind', width: 90 },
  { title: '模型', key: 'models', width: 200 },
  { title: 'GPU', key: 'gpu_required', width: 110 },
  { title: '显存需求', dataIndex: 'vram_need_mb', key: 'vram_need_mb', width: 110 },
  { title: '租户', dataIndex: 'tenant', key: 'tenant', width: 120 },
  { title: '优先级', dataIndex: 'priority', key: 'priority', width: 90 },
]

function stateLabel(value: WorkerState): string {
  return STATE_LABELS[value] ?? '—'
}

function stateColor(value: WorkerState): string {
  return STATE_COLORS[value] ?? 'default'
}

const authStore = useAuthStore()
/** 只有平台版且显式启用远程分发时，Worker 调度才有意义；便携版展示说明页。 */
const schedulingEnabled = computed(() => authStore.systemInfo?.worker_scheduling ?? false)

const workers = ref<WorkerView[]>([])
const assignments = ref<Assignment[]>([])
const pending = ref<TaskRequirement[]>([])
const loading = ref(false)
const forbidden = ref(false)
const failoverLoading = ref(false)
const drainLoading = ref('')

function isForbidden(err: unknown): boolean {
  return (err as { response?: { status?: number } }).response?.status === 403
}

function detailOf(err: unknown, fallback: string): string {
  const detail = (err as { response?: { data?: { detail?: unknown } } }).response?.data?.detail
  return typeof detail === 'string' && detail ? detail : fallback
}

function formatAge(ms: number): string {
  if (!ms || ms < 0) return '—'
  const seconds = Math.floor(ms / 1000)
  if (seconds < 60) return `${seconds} 秒前`
  const minutes = Math.floor(seconds / 60)
  if (minutes < 60) return `${minutes} 分钟前`
  const hours = Math.floor(minutes / 60)
  if (hours < 24) return `${hours} 小时前`
  return `${Math.floor(hours / 24)} 天前`
}

async function loadAll() {
  loading.value = true
  try {
    const [workerRes, assignmentRes, pendingRes] = await Promise.all([
      workersApi.list(),
      workersApi.assignments(),
      workersApi.pending(),
    ])
    workers.value = workerRes.workers
    assignments.value = assignmentRes.assignments
    pending.value = pendingRes.pending
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '加载调度信息失败'))
    }
  } finally {
    loading.value = false
  }
}

async function handleDrain(worker: WorkerView, force: boolean) {
  drainLoading.value = `${worker.worker_id}:${force}`
  try {
    await workersApi.drain(worker.worker_id, force)
    message.success(force ? '已发起强制排水' : '已发起自然排水')
    await loadAll()
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '排水失败'))
    }
  } finally {
    drainLoading.value = ''
  }
}

async function handleFailover() {
  failoverLoading.value = true
  try {
    const res = await workersApi.failover()
    message.success(
      `巡检完成：处理 ${res.total} 个任务，重分配 ${res.reassigned}，等待容量 ${res.pending}`,
    )
    await loadAll()
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, 'Failover 失败'))
    }
  } finally {
    failoverLoading.value = false
  }
}

onMounted(() => {
  if (schedulingEnabled.value) void loadAll()
})
</script>

<style scoped>
.page {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.toolbar {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 16px;
  flex-wrap: wrap;
  background: var(--bg-card);
  padding: 12px 16px;
  border-radius: 8px;
  border: 1px solid var(--border-color);
}

.toolbar-right {
  display: flex;
  gap: 12px;
}

.hint {
  font-size: 13px;
  color: var(--text-secondary);
}

.table-card {
  background: var(--bg-card);
  border-radius: 8px;
  border: 1px solid var(--border-color);
  padding: 16px;
}

.card-title {
  font-size: 15px;
  font-weight: 600;
  color: var(--text-primary);
  margin-bottom: 12px;
}

.reason {
  color: var(--text-secondary);
  font-size: 12px;
}
</style>
