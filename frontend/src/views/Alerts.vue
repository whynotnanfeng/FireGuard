<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="当前账号没有查看告警的权限（需要 AlertRead），请联系管理员分配角色。"
    />
    <template v-else>
      <div class="toolbar">
        <div class="toolbar-left">
          <span class="filter-label">状态</span>
          <a-select
            v-model:value="filters.status"
            class="filter-item"
            placeholder="全部"
            allow-clear
            @change="applyFilters"
          >
            <a-select-option value="new">待处置</a-select-option>
            <a-select-option value="acked">已认领</a-select-option>
            <a-select-option value="investigating">处置中</a-select-option>
            <a-select-option value="resolved">已解决</a-select-option>
          </a-select>

          <span class="filter-label">任务 ID</span>
          <a-input-search
            v-model:value="filters.task_id"
            class="search-input"
            placeholder="按任务过滤"
            allow-clear
            @search="applyFilters"
          />

          <a-button @click="resetFilters">
            <template #icon><ReloadOutlined /></template>
            重置
          </a-button>
        </div>
        <a-button :loading="loading" @click="loadAlerts">
          <template #icon><ReloadOutlined /></template>
          刷新
        </a-button>
      </div>

      <div class="table-card">
        <a-table
          :loading="loading"
          :data-source="alerts"
          :columns="columns"
          row-key="id"
          :pagination="false"
          :scroll="{ x: 1080 }"
          size="middle"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'severity'">
              <a-tag :color="severityColor(record.severity)">
                {{ severityLabel(record.severity) }}
              </a-tag>
            </template>

            <template v-else-if="column.key === 'status'">
              <a-tag :color="statusColor(record.status)">
                {{ statusLabel(record.status) }}
              </a-tag>
            </template>

            <template v-else-if="column.key === 'rule_id'">
              <span :title="record.rule_id">{{ record.rule_id }}</span>
            </template>

            <template v-else-if="column.key === 'task_id'">
              <span :title="record.task_id">{{ record.task_id }}</span>
            </template>

            <template v-else-if="column.key === 'hit_count'">
              {{ record.hit_count }}
            </template>

            <template v-else-if="column.key === 'escalation_level'">
              <a-tag v-if="record.escalation_level > 0" color="volcano">
                L{{ record.escalation_level }}
              </a-tag>
              <span v-else>—</span>
            </template>

            <template v-else-if="column.key === 'created_at_ms'">
              {{ formatDateTime(record.created_at_ms) }}
            </template>

            <template v-else-if="column.key === 'acked_by'">
              {{ record.acked_by || '—' }}
            </template>

            <template v-else-if="column.key === 'action'">
              <a-space>
                <a-button type="link" size="small" @click="openDetail(record)">详情</a-button>
                <a-button
                  type="link"
                  size="small"
                  :disabled="record.status !== 'new'"
                  :loading="actionLoading === `${record.id}:ack`"
                  @click="runAction(record, 'ack')"
                >认领</a-button>
                <a-button
                  type="link"
                  size="small"
                  :disabled="record.status !== 'acked'"
                  :loading="actionLoading === `${record.id}:investigate`"
                  @click="runAction(record, 'investigate')"
                >处置</a-button>
                <a-button
                  type="link"
                  size="small"
                  :disabled="record.status === 'resolved'"
                  :loading="actionLoading === `${record.id}:resolve`"
                  @click="runAction(record, 'resolve')"
                >解决</a-button>
              </a-space>
            </template>
          </template>
        </a-table>

        <div class="pager">
          <a-pagination
            :current="page"
            :page-size="pageSize"
            :total="total"
            :show-size-changer="true"
            :page-size-options="pageSizeOptions"
            :show-total="showTotal"
            @change="handlePageChange"
            @showSizeChange="handleSizeChange"
          />
        </div>
      </div>

      <a-drawer v-model:open="drawerOpen" title="告警详情" :width="560" destroy-on-close>
        <template v-if="selectedAlert">
          <a-descriptions bordered :column="1" size="small">
            <a-descriptions-item label="告警 ID">{{ selectedAlert.id }}</a-descriptions-item>
            <a-descriptions-item label="状态">
              <a-tag :color="statusColor(selectedAlert.status)">
                {{ statusLabel(selectedAlert.status) }}
              </a-tag>
            </a-descriptions-item>
            <a-descriptions-item label="严重度">
              <a-tag :color="severityColor(selectedAlert.severity)">
                {{ severityLabel(selectedAlert.severity) }}
              </a-tag>
            </a-descriptions-item>
            <a-descriptions-item label="规则">{{ selectedAlert.rule_id }}</a-descriptions-item>
            <a-descriptions-item label="任务">{{ selectedAlert.task_id }}</a-descriptions-item>
            <a-descriptions-item label="去重键">{{ selectedAlert.dedupe_key }}</a-descriptions-item>
            <a-descriptions-item label="命中次数">{{ selectedAlert.hit_count }}</a-descriptions-item>
            <a-descriptions-item label="升级级别">{{ selectedAlert.escalation_level }}</a-descriptions-item>
            <a-descriptions-item label="认领人">{{ selectedAlert.acked_by || '—' }}</a-descriptions-item>
            <a-descriptions-item label="创建时间">
              {{ formatDateTime(selectedAlert.created_at_ms) }}
            </a-descriptions-item>
            <a-descriptions-item label="更新时间">
              {{ formatDateTime(selectedAlert.updated_at_ms) }}
            </a-descriptions-item>
            <a-descriptions-item label="解决时间">
              {{ selectedAlert.resolved_at_ms ? formatDateTime(selectedAlert.resolved_at_ms) : '—' }}
            </a-descriptions-item>
          </a-descriptions>

          <div class="evidence-title">证据（evidence）</div>
          <pre class="evidence">{{ evidenceText }}</pre>

          <div class="drawer-actions">
            <a-button
              :disabled="selectedAlert.status !== 'new'"
              @click="runAction(selectedAlert, 'ack')"
            >认领</a-button>
            <a-button
              :disabled="selectedAlert.status !== 'acked'"
              @click="runAction(selectedAlert, 'investigate')"
            >进入处置</a-button>
            <a-button
              type="primary"
              :disabled="selectedAlert.status === 'resolved'"
              @click="runAction(selectedAlert, 'resolve')"
            >标记解决</a-button>
          </div>
        </template>
      </a-drawer>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { message } from 'ant-design-vue'
import { ReloadOutlined } from '@ant-design/icons-vue'
import { alertsApi, type Alert, type AlertStatus } from '@/api/alerts'
import type { Severity } from '@/types/contracts'
import { formatDateTime } from '@/utils/time'

const SEVERITY_LABELS: Record<Severity, string> = {
  info: '提示',
  warning: '警告',
  critical: '严重',
}

const SEVERITY_COLORS: Record<Severity, string> = {
  info: 'blue',
  warning: 'orange',
  critical: 'red',
}

const STATUS_LABELS: Record<AlertStatus, string> = {
  new: '待处置',
  acked: '已认领',
  investigating: '处置中',
  resolved: '已解决',
}

const STATUS_COLORS: Record<AlertStatus, string> = {
  new: 'gold',
  acked: 'blue',
  investigating: 'processing',
  resolved: 'green',
}

const ACTION_LABELS: Record<'ack' | 'investigate' | 'resolve', string> = {
  ack: '认领',
  investigate: '进入处置',
  resolve: '解决',
}

const columns = [
  { title: '严重度', key: 'severity', width: 90 },
  { title: '状态', key: 'status', width: 100 },
  { title: '规则', dataIndex: 'rule_id', key: 'rule_id', width: 170, ellipsis: true },
  { title: '任务', dataIndex: 'task_id', key: 'task_id', width: 190, ellipsis: true },
  { title: '命中', key: 'hit_count', width: 70 },
  { title: '升级', key: 'escalation_level', width: 70 },
  { title: '认领人', key: 'acked_by', width: 110 },
  { title: '创建时间', key: 'created_at_ms', width: 170 },
  { title: '操作', key: 'action', width: 250, fixed: 'right' as const },
]

const alerts = ref<Alert[]>([])
const loading = ref(false)
const forbidden = ref(false)
const total = ref(0)
const page = ref(1)
const pageSize = ref(20)
const pageSizeOptions = ['10', '20', '50', '100']
const filters = reactive<{ status: AlertStatus | undefined; task_id: string }>({
  status: undefined,
  task_id: '',
})

const selectedAlert = ref<Alert | null>(null)
const drawerOpen = ref(false)
const actionLoading = ref('')

const evidenceText = computed(() => {
  if (!selectedAlert.value) return ''
  try {
    return JSON.stringify(selectedAlert.value.evidence, null, 2) ?? ''
  } catch {
    return String(selectedAlert.value.evidence)
  }
})

const showTotal = (count: number) => `共 ${count} 条`

function severityLabel(value: Severity): string {
  return SEVERITY_LABELS[value] ?? '—'
}

function severityColor(value: Severity): string {
  return SEVERITY_COLORS[value] ?? 'default'
}

function statusLabel(value: AlertStatus): string {
  return STATUS_LABELS[value] ?? '—'
}

function statusColor(value: AlertStatus): string {
  return STATUS_COLORS[value] ?? 'default'
}

function isForbidden(err: unknown): boolean {
  return (err as { response?: { status?: number } }).response?.status === 403
}

function detailOf(err: unknown, fallback: string): string {
  const detail = (err as { response?: { data?: { detail?: unknown } } }).response?.data?.detail
  return typeof detail === 'string' && detail ? detail : fallback
}

async function loadAlerts() {
  loading.value = true
  try {
    const res = await alertsApi.list({
      status: filters.status,
      task_id: filters.task_id.trim() || undefined,
      limit: pageSize.value,
      offset: (page.value - 1) * pageSize.value,
    })
    alerts.value = res.alerts
    total.value = res.total
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '加载告警失败'))
    }
  } finally {
    loading.value = false
  }
}

function applyFilters() {
  page.value = 1
  loadAlerts()
}

function resetFilters() {
  filters.status = undefined
  filters.task_id = ''
  page.value = 1
  loadAlerts()
}

function handlePageChange(current: number, size: number) {
  page.value = current
  pageSize.value = size
  loadAlerts()
}

function handleSizeChange(_current: number, size: number) {
  pageSize.value = size
  page.value = 1
  loadAlerts()
}

function openDetail(alert: Alert) {
  selectedAlert.value = alert
  drawerOpen.value = true
}

async function runAction(alert: Alert, action: 'ack' | 'investigate' | 'resolve') {
  actionLoading.value = `${alert.id}:${action}`
  try {
    const updated = action === 'ack'
      ? await alertsApi.ack(alert.id)
      : action === 'investigate'
        ? await alertsApi.investigate(alert.id)
        : await alertsApi.resolve(alert.id)
    message.success(`${ACTION_LABELS[action]}成功`)
    if (selectedAlert.value?.id === updated.id) {
      selectedAlert.value = updated
    }
    await loadAlerts()
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, `${ACTION_LABELS[action]}失败`))
    }
  } finally {
    actionLoading.value = ''
  }
}

onMounted(loadAlerts)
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
  row-gap: 12px;
  background: var(--bg-card);
  padding: 12px 16px;
  border-radius: 8px;
  border: 1px solid var(--border-color);
}

.toolbar-left {
  display: flex;
  gap: 12px;
  align-items: center;
  flex-wrap: wrap;
  row-gap: 12px;
}

.filter-label {
  font-size: 14px;
  color: var(--text-primary);
  white-space: nowrap;
  font-weight: 500;
}

.filter-item {
  min-width: 130px;
}

.search-input {
  width: 220px;
}

.table-card {
  background: var(--bg-card);
  border-radius: 8px;
  border: 1px solid var(--border-color);
  padding: 16px;
}

.pager {
  display: flex;
  justify-content: flex-end;
  margin-top: 16px;
}

.evidence-title {
  margin: 20px 0 8px;
  font-weight: 600;
  color: var(--text-primary);
}

.evidence {
  background: var(--bg-primary);
  border: 1px solid var(--border-color);
  border-radius: 6px;
  padding: 12px;
  max-height: 320px;
  overflow: auto;
  font-size: 12px;
  line-height: 1.5;
  white-space: pre-wrap;
  word-break: break-all;
}

.drawer-actions {
  display: flex;
  gap: 12px;
  margin-top: 20px;
}
</style>
