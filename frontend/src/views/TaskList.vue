<template>
  <div class="task-list-page fade-in">
    <div class="filter-panel">
      <div class="filter-row">
        <div class="filter-fields">
          <span class="filter-label">任务名称</span>
          <a-input-search
            v-model:value="filters.search"
            placeholder="搜索..."
            class="filter-item search-input"
            allow-clear
            @search="applyFilters"
            @change="onSearchChange"
          />

          <span class="filter-label">类型</span>
          <a-select
            v-model:value="filters.task_type"
            placeholder="全部"
            allow-clear
            class="filter-item"
            @change="applyFilters"
          >
            <a-select-option value="image">图片</a-select-option>
            <a-select-option value="video">视频</a-select-option>
            <a-select-option value="stream">流媒体</a-select-option>
          </a-select>

          <span class="filter-label">状态</span>
          <a-select
            v-model:value="filters.status"
            placeholder="全部"
            allow-clear
            class="filter-item"
            @change="applyFilters"
          >
            <a-select-option value="creating">创建中</a-select-option>
            <a-select-option value="pending">待执行</a-select-option>
            <a-select-option value="queued">排队中</a-select-option>
            <a-select-option value="initializing">初始化中</a-select-option>
            <a-select-option value="running">执行中</a-select-option>
            <a-select-option value="completed">已完成</a-select-option>
            <a-select-option value="failed">失败</a-select-option>
          </a-select>

          <a-button class="filter-item reset-btn" @click="resetFilters">
            <template #icon><ReloadOutlined /></template>
            重置
          </a-button>

          <a-button
            type="link"
            class="expand-toggle"
            @click="filtersExpanded = !filtersExpanded"
          >
            <template #icon>
              <DownOutlined v-if="!filtersExpanded" />
              <UpOutlined v-else />
            </template>
            {{ filtersExpanded ? '收起' : '更多筛选' }}
          </a-button>
        </div>

        <a-button type="primary" @click="showCreate = true">
          <template #icon><PlusOutlined /></template>
          新建任务
        </a-button>
      </div>

      <div v-show="filtersExpanded" class="filter-advanced">
        <span class="filter-label">模型</span>
        <a-select
          v-model:value="filters.model_id"
          placeholder="全部"
          allow-clear
          class="filter-item"
          @change="applyFilters"
        >
          <a-select-option v-for="m in modelOptions" :key="m.id" :value="m.id">
            {{ m.name }}
          </a-select-option>
        </a-select>

        <span class="filter-label">描述</span>
        <a-input
          v-model:value="filters.description"
          placeholder="关键词..."
          class="filter-item desc-input"
          allow-clear
          @change="applyFilters"
        />

        <span class="filter-label">创建时间</span>
        <a-range-picker
          v-model:value="filters.dateRange"
          class="filter-item date-picker"
          @change="applyFilters"
        />
      </div>
    </div>

    <div class="table-wrapper" ref="tableWrap">
      <a-table 
         :loading="taskStore.loading" 
         :dataSource="taskStore.tasks" 
         :columns="columns"
         :pagination="false"
         rowKey="id"
         class="task-table"
         :scroll="{ x: 1230 }"
      >
        <template #emptyText>
          <div class="table-empty">
            <a-empty description="暂无任务" />
          </div>
        </template>
        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'name'">
             <span :title="record.name">{{ record.name }}</span>
          </template>

          <template v-if="column.key === 'model_name'">
             <span v-if="record.task_models && record.task_models.length > 0" :title="record.task_models.map((m: TaskModelInfo) => modelLabel(m)).join(' + ')">
               <a-tag v-for="(m, i) in record.task_models" :key="i" color="blue" style="margin: 1px 2px;">
                 {{ modelLabel(m) }}
               </a-tag>
             </span>
             <span v-else :title="record.model_name || '已删除模型'">
               <a-tag color="blue" style="margin: 1px 2px;">{{ record.model_name || '已删除模型' }}</a-tag>
             </span>
          </template>

          <template v-if="column.key === 'description'">
             <span :title="record.description || ''">{{ record.description || '—' }}</span>
          </template>

          <template v-if="column.key === 'task_type'">
             <span class="type-badge">{{ typeMap[record.task_type] || record.task_type }}</span>
          </template>
          
          <template v-if="column.key === 'status'">
             <TaskStatus :status="record.status" />
          </template>

          <template v-if="column.key === 'created_at'">
             {{ formatDateTime(record.created_at) }}
          </template>

          <template v-if="column.key === 'action'">
            <a-space>
              <a-button 
                 type="link"
                 :disabled="!canView(record)"
                 @click="handleViewResult(record)"
              >查看</a-button>

              <a-button 
                 type="link" 
                 :disabled="!canExecute(record)"
                 @click="handleExecute(record)"
              >执行</a-button>

              <a-button 
                 type="link"
                 :disabled="!['queued', 'initializing', 'running'].includes(record.status)"
                 @click="handleStop(record)"
              >停止</a-button>

              <a-button 
                 type="link"
                 :disabled="record.status !== 'pending'"
                 @click="handleConfig(record)"
              >配置</a-button>
              
              <a-popconfirm title="确定删除该任务吗？" @confirm="handleDelete(record.id)">
                 <a-button type="link" danger>删除</a-button>
              </a-popconfirm>
            </a-space>
          </template>
        </template>
      </a-table>

      <div class="pagination-wrap" v-if="taskStore.total > 0">
        <span class="pagination-info">
          第 {{ page }}/{{ totalPages }} 页，共 {{ taskStore.total }} 条
        </span>
        <a-select 
          v-model:value="pageSize" 
          size="small" 
          @change="onPageSizeChange" 
          class="page-size-select"
        >
          <a-select-option :value="10">10 条/页</a-select-option>
          <a-select-option :value="20">20 条/页</a-select-option>
          <a-select-option :value="50">50 条/页</a-select-option>
          <a-select-option :value="100">100 条/页</a-select-option>
        </a-select>
        <CustomPagination
          v-model:current="page"
          :pageSize="pageSize"
          :total="taskStore.total"
          @change="onPageChange"
        />
      </div>
    </div>

    <!-- Modals -->
    <TaskCreate v-if="showCreate" @close="showCreate = false" @success="handleCreateSuccess" />
    <DetectionConfig 
       v-if="showConfig" 
       :task-id="configRow?.id || ''" 
       :model-id="configRow?.model_id || ''" 
       @close="showConfig = false" 
       @success="showConfig = false" 
    />
    
    <a-modal
       v-model:open="showResult"
       title=""
       width="1280px"
       :footer="null"
       :maskClosable="true"
       :closable="false"
       :bodyStyle="{ padding: 0, maxHeight: '85vh', overflow: 'hidden' }"
       @after-close="handleModalAfterClose"
       :destroyOnClose="true"
    >
       <template v-if="currentResultRow && renderReady">
         <ResultViewer
            :task-id="currentResultRow.id"
            :task-type="currentResultRow.task_type"
            :ws-url="wsStreamUrl"
            :key="'result-' + currentResultRow.id"
            @close="showResult = false"
         />
       </template>
    </a-modal>
  </div>
</template>

<script setup lang="ts">
import { ref, reactive, computed, onMounted, onUnmounted, watch, nextTick } from 'vue'
import { useTaskStore } from '@/stores/task'
import { useAuthStore } from '@/stores/auth'
import { tasksApi, type Task, type TaskModelInfo } from '@/api/tasks'
import { authApi } from '@/api/auth'
import { modelsApi, type DetectionModel } from '@/api/models'
import { parseTaskStatusNotification } from '@/api/ws'
import { formatDateTime } from '@/utils/time'
import { useColumnResize } from '@/composables/useColumnResize'
import TaskStatus from '@/components/TaskStatus.vue'
import TaskCreate from './TaskCreate.vue'
import DetectionConfig from '@/components/DetectionConfig.vue'
import ResultViewer from '@/components/ResultViewer.vue'
import CustomPagination from '@/components/CustomPagination.vue'
import { message } from 'ant-design-vue'
import { PlusOutlined, ReloadOutlined, DownOutlined, UpOutlined } from '@ant-design/icons-vue'
import dayjs, { type Dayjs } from 'dayjs'

const taskStore = useTaskStore()
const authStore = useAuthStore()

const page = ref(1)
const pageSize = ref(10)

const totalPages = computed(() => Math.ceil(taskStore.total / pageSize.value) || 1)
const filters = reactive({ 
  status: undefined as string | undefined,
  task_type: undefined as string | undefined,
  model_id: undefined as string | undefined,
  description: '',
  search: '',
  dateRange: undefined as [Dayjs, Dayjs] | undefined
})

const filtersExpanded = ref(false)

const showCreate = ref(false)
const showConfig = ref(false)
const configRow = ref<Task | null>(null)
const showResult = ref(false)
const currentResultRow = ref<Task | null>(null)
const renderReady = ref(false)

watch(showResult, (val) => {
  if (!val) renderReady.value = false
})

const typeMap: Record<string, string> = { image: '图片', video: '视频', stream: '流媒体' }

/** 模型显示名：模型被删除后不再暴露内部 ID，用可读占位名。 */
function modelLabel(model: TaskModelInfo): string {
  return model.model_name || '已删除模型'
}


const columns = reactive([
  { title: '任务名称', dataIndex: 'name', key: 'name', width: 180, ellipsis: true },
  { title: '类型', key: 'task_type', width: 90 },
  { title: '模型', dataIndex: 'model_name', key: 'model_name', width: 240, ellipsis: true },
  { title: '描述', dataIndex: 'description', key: 'description', width: 150, ellipsis: true },
  { title: '状态', key: 'status', width: 100 },
  { title: '创建时间', key: 'created_at', width: 170 },
  { title: '操作', key: 'action', width: 300, fixed: 'right' },
])

// 表头列可拖动调整宽度；重新打开页面恢复这里的默认列宽。
const tableWrap = ref<HTMLElement | null>(null)
useColumnResize(tableWrap, columns)

function canView(record: Task): boolean {
  if (record.task_type === 'stream') {
    if (record.status === 'running') return true
    if (record.has_history === true && !['initializing'].includes(record.status)) return true
    return false
  }
  return record.status === 'completed'
}

function canExecute(record: Task): boolean {
  return ['pending', 'exception', 'failed'].includes(record.status)
}

function onPageChange() {
  loadData()
}

function onPageSizeChange() {
  page.value = 1
  loadData()
}

function applyFilters() {
  page.value = 1
  loadData()
}

function onSearchChange() {
  page.value = 1
}

function resetFilters() {
  filters.search = ''
  filters.status = undefined
  filters.task_type = undefined
  filters.model_id = undefined
  filters.description = ''
  filters.dateRange = undefined
  page.value = 1
  loadData()
}

const modelOptions = ref<DetectionModel[]>([])

async function loadModelOptions() {
  try {
    const res = await modelsApi.list({ limit: 100 })
    modelOptions.value = res.items
  } catch (e) {
    console.error('Failed to load model options', e)
  }
}

let debounceTimer: ReturnType<typeof setTimeout> | null = null
async function loadData() {
  if (debounceTimer) clearTimeout(debounceTimer)
  
  debounceTimer = setTimeout(async () => {
    try {
      await taskStore.fetchTasks({
        skip: (page.value - 1) * pageSize.value,
        limit: pageSize.value,
        status: filters.status || undefined,
        search: filters.search || undefined,
        task_type: filters.task_type || undefined,
        model_id: filters.model_id || undefined,
        description: filters.description || undefined,
        date_from: filters.dateRange ? filters.dateRange[0].toISOString() : undefined,
        date_to: filters.dateRange ? filters.dateRange[1].toISOString() : undefined
      })
    } catch (e) {
      console.error('Failed to reload task list', e)
    } finally {
      debounceTimer = null
    }
  }, 300)
}

let notificationWs: WebSocket | null = null
let pollTimer: ReturnType<typeof setInterval> | null = null

onMounted(() => {
  loadData()
  loadModelOptions()
  startNotifications()
  
  pollTimer = setInterval(() => {
    console.log('[Poll Heartbeat] Syncing task status...')
    loadData()
  }, 30000)
})

onUnmounted(() => {
  stopNotifications()
  if (pollTimer) clearInterval(pollTimer)
})

async function startNotifications() {
    const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
    const host = window.location.host // 自动包含端口
    const token = authStore.token
    if (!token) return
    // 长期 JWT 不进 URL：先换 60 秒票据，再建立握手。
    let ticket = ''
    try {
        ticket = (await authApi.wsTicket()).ticket
    } catch {
        setTimeout(() => { if (!notificationWs) startNotifications() }, 5000)
        return
    }
    const url = `${protocol}//${host}/ws/notifications?ticket=${encodeURIComponent(ticket)}`
    notificationWs = new WebSocket(url)
    
    let lastNotificationTime = 0
    const NOTIFICATION_THROTTLE_MS = 5000

    notificationWs.onmessage = (event) => {
        const notification = parseTaskStatusNotification(event.data)
        if (!notification) return
        taskStore.applyStatusNotification(notification)
        const now = Date.now()
        if (now - lastNotificationTime >= NOTIFICATION_THROTTLE_MS) {
            lastNotificationTime = now
            loadData()
        }
    }
    
    notificationWs.onclose = () => {
        setTimeout(() => {
            if (!notificationWs || notificationWs.readyState === WebSocket.CLOSED) {
                startNotifications()
            }
        }, 5000)
    }
}

function stopNotifications() {
    if (notificationWs) {
        notificationWs.close()
        notificationWs = null
    }
}

function handleCreateSuccess() {
  showCreate.value = false
  page.value = 1
  loadData()
}

async function handleExecute(row: Task) {
  const oldStatus = row.status
  try {
    await tasksApi.execute(row.id)
    message.success('任务已启动，正在连接视频源...')
    loadData()
  } catch(e) {
    row.status = oldStatus
  }
}

async function handleStop(record: Task) {
    try {
        await tasksApi.stop(record.id)
        message.success(record.task_type === 'stream' ? '任务已停止，历史和记录保留' : '任务已停止，本次运行产物已清理')
        loadData()
    } catch (e) {
        message.error('停止任务失败')
    }
}

async function handleDelete(id: string) {
  try {
    await taskStore.deleteTask(id)
    message.success('删除成功')
    if (taskStore.tasks.length === 0 && page.value > 1) {
       page.value--
       loadData()
    }
  } catch(e) {}
}

async function handleViewResult(row: Task) {
  currentResultRow.value = row
  showResult.value = true
  await nextTick()
  renderReady.value = true
}

const wsStreamUrl = computed(() => {
  const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
  const host = window.location.host
  return `${protocol}//${host}/ws/stream`
})

function handleModalAfterClose() {
  currentResultRow.value = null
  renderReady.value = false
}

function handleConfig(row: Task) {
  configRow.value = row
  showConfig.value = true
}
</script>

<style scoped>
.task-list-page {
  display: flex;
  flex-direction: column;
  gap: 16px;
  height: calc(100vh - 120px);
}

.filter-panel {
  background: var(--bg-card);
  border: 1px solid var(--border-color);
  border-radius: 10px;
  flex-shrink: 0;
  overflow: hidden;
}

.filter-row {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 12px;
  padding: 12px 16px;
  flex-wrap: wrap;
  row-gap: 10px;
}

.filter-fields {
  display: flex;
  gap: 10px 14px;
  align-items: center;
  flex: 1;
  min-width: 0;
  flex-wrap: wrap;
  row-gap: 10px;
}

.filter-label {
  font-size: 13px;
  color: var(--text-secondary);
  white-space: nowrap;
  font-weight: 500;
}

.filter-item {
  min-width: 116px;
}

.search-input {
  width: 190px;
}

.expand-toggle {
  padding: 0 4px;
  font-size: 13px;
  color: var(--text-secondary);
}

.expand-toggle:hover {
  color: var(--primary-blue);
}

.filter-advanced {
  display: flex;
  flex-wrap: wrap;
  gap: 10px 14px;
  align-items: center;
  padding: 12px 16px;
  background: var(--bg-card);
  border-top: 1px solid var(--border-color);
}

.date-picker {
  width: 250px;
}

.desc-input {
  width: 190px;
}

.table-wrapper {
  display: flex;
  flex-direction: column;
  flex: 1;
  min-height: 0;
}

.task-table {
  background: var(--bg-card);
  border-radius: 8px;
  box-shadow: var(--shadow-card);
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
}

/* 表格区域始终撑满可用高度（无数据时也保持与有数据时一致的占位）。 */
.task-table :deep(.ant-spin-nested-loading),
.task-table :deep(.ant-spin-container),
.task-table :deep(.ant-table),
.task-table :deep(.ant-table-container) {
  flex: 1;
  display: flex;
  flex-direction: column;
  min-height: 0;
}

.task-table :deep(.ant-table-content) {
  flex: 1;
  display: flex;
  flex-direction: column;
  min-height: 0;
}

/* 行高由内容决定：不再把 table 拉伸到容器高度，否则数据少时每行会被均分撑高
   （3 行数据占满整屏）。数据不足一页时下方留白，与满页列表行高一致。 */
.task-table :deep(.ant-table-content > table) {
  flex: 0 0 auto;
}

/* 空数据占位：撑满表格区域并垂直居中，与有数据时的容器大小一致。 */
.table-empty {
  min-height: calc(100vh - 360px);
  display: flex;
  align-items: center;
  justify-content: center;
}

.pagination-wrap {
  display: flex;
  justify-content: flex-end;
  align-items: center;
  gap: 12px;
  padding: 12px 0;
  flex-shrink: 0;
}

.page-size-select {
  width: 95px;
  margin-right: 4px;
}

.pagination-info {
  font-size: 13px;
  color: var(--text-secondary);
}

.type-badge {
  background: rgba(9, 30, 66, 0.04);
  padding: 2px 8px;
  border-radius: 4px;
  font-size: 12px;
  color: var(--text-secondary);
}
</style>
