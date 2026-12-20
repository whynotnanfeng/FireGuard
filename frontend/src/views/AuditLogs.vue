<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="当前账号没有审计读取权限（需要 AuditRead），请联系管理员分配审计管理员或系统管理员角色。"
    />
    <template v-else>
      <div class="toolbar">
        <div class="toolbar-left">
          <a-input-search
            v-model:value="actionKeyword"
            class="search-input"
            placeholder="按动作/资源/详情筛选（当前页）"
            allow-clear
          />
          <a-button :loading="loading" @click="loadLogs">
            <template #icon><ReloadOutlined /></template>
            刷新
          </a-button>
        </div>
        <a-button type="primary" :loading="verifying" @click="verifyChain">
          <template #icon><SafetyCertificateOutlined /></template>
          校验审计链
        </a-button>
      </div>

      <a-alert
        v-if="verifyResult"
        class="verify-alert"
        show-icon
        :type="verifyResult.ok ? 'success' : 'error'"
        :message="verifyResult.ok ? '审计链完整' : '检测到审计链被篡改'"
        :description="verifyDescription"
      />

      <div class="table-card" ref="tableWrap">
        <a-table
          :loading="loading"
          :data-source="filteredLogs"
          :columns="columns"
          row-key="id"
          :pagination="false"
          :scroll="{ x: 1080 }"
          size="middle"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'occurred_at_ms'">
              {{ formatDateTime(record.occurred_at_ms) }}
            </template>

            <template v-else-if="column.key === 'user'">
              {{ record.username || record.user_id || '系统' }}
            </template>

            <template v-else-if="column.key === 'action'">
              <span :title="`${formatAuditAction(record.action)}（${record.action}）`">
                {{ formatAuditAction(record.action) }}
              </span>
            </template>

            <template v-else-if="column.key === 'resource'">
              <span :title="record.resource">{{ formatAuditResource(record.resource) }}</span>
            </template>

            <template v-else-if="column.key === 'result'">
              <a-tag :color="formatAuditResult(record.result).color">
                {{ formatAuditResult(record.result).label }}
              </a-tag>
            </template>

            <template v-else-if="column.key === 'detail'">
              <span :title="record.detail">{{ formatAuditDetail(record.detail) }}</span>
            </template>
          </template>
        </a-table>

        <div class="pager">
          <a-pagination
            :current="page"
            :page-size="pageSize"
            :total="paginationTotal"
            :show-size-changer="true"
            :page-size-options="pageSizeOptions"
            :show-total="showTotal"
            @change="handlePageChange"
            @showSizeChange="handleSizeChange"
          />
        </div>
      </div>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { useColumnResize } from '@/composables/useColumnResize'
import { message } from 'ant-design-vue'
import { ReloadOutlined, SafetyCertificateOutlined } from '@ant-design/icons-vue'
import {
  listAuditLogs,
  verifyAuditChain,
  type AuditLogEntry,
  type AuditVerifyResult,
} from '@/api/logs'
import { formatDateTime } from '@/utils/time'
import {
  formatAuditAction,
  formatAuditDetail,
  formatAuditResource,
  formatAuditResult,
} from '@/utils/auditActions'

const columns = reactive([
  { title: '时间', key: 'occurred_at_ms', width: 170 },
  { title: '操作人', key: 'user', width: 140, ellipsis: true },
  { title: '操作', key: 'action', width: 150, ellipsis: true },
  { title: '对象', key: 'resource', width: 170, ellipsis: true },
  { title: '结果', key: 'result', width: 110 },
  { title: '来源 IP', dataIndex: 'ip', key: 'ip', width: 130 },
  { title: '序号', dataIndex: 'seq', key: 'seq', width: 80 },
  { title: '详情说明', key: 'detail', ellipsis: true },
])

// 表头列可拖动调整宽度；重新打开页面恢复默认列宽。
const tableWrap = ref<HTMLElement | null>(null)
useColumnResize(tableWrap, columns)

const logs = ref<AuditLogEntry[]>([])
const loading = ref(false)
const verifying = ref(false)
const forbidden = ref(false)
const hasMore = ref(false)
const page = ref(1)
const pageSize = ref(20)
const pageSizeOptions = ['10', '20', '50', '100']
const actionKeyword = ref('')
const verifyResult = ref<AuditVerifyResult | null>(null)

const filteredLogs = computed(() => {
  const keyword = actionKeyword.value.trim().toLowerCase()
  if (!keyword) return logs.value
  return logs.value.filter((entry) =>
    entry.action.toLowerCase().includes(keyword)
    || formatAuditAction(entry.action).toLowerCase().includes(keyword)
    || formatAuditResource(entry.resource).toLowerCase().includes(keyword)
    || formatAuditDetail(entry.detail).toLowerCase().includes(keyword))
})

// 后端不返回 total：用“已翻页偏移 + 本页条数 + 是否还有下一页”推导分页器。
const paginationTotal = computed(
  () => (page.value - 1) * pageSize.value + logs.value.length + (hasMore.value ? 1 : 0),
)

const verifyDescription = computed(() => {
  if (!verifyResult.value) return ''
  if (verifyResult.value.ok) return '所有审计记录哈希链连续且摘要一致。'
  const positions = verifyResult.value.tampered_positions.join(', ')
  return `被篡改位置（从 0 开始）：${positions || '—'}`
})

const showTotal = (count: number) => `共 ${count} 条`

function isForbidden(err: unknown): boolean {
  return (err as { response?: { status?: number } }).response?.status === 403
}

function errorMessage(err: unknown, fallback: string): string {
  const response = (err as { response?: { status?: number; data?: { detail?: unknown } } })
    .response
  if (response?.status === 404) return '审计日志接口不存在，请确认后端版本'
  if (response?.status === 500) return '服务端处理审计日志失败，请稍后重试'
  const detail = response?.data?.detail
  return typeof detail === 'string' && detail ? detail : fallback
}

async function loadLogs() {
  loading.value = true
  try {
    const rows = await listAuditLogs(pageSize.value, (page.value - 1) * pageSize.value)
    logs.value = rows
    hasMore.value = rows.length === pageSize.value
    forbidden.value = false
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
      return
    }
    message.error(errorMessage(err, '加载审计日志失败'))
  } finally {
    loading.value = false
  }
}

async function verifyChain() {
  verifying.value = true
  try {
    const result = await verifyAuditChain()
    verifyResult.value = result
    if (result.ok) {
      message.success('审计链校验通过')
    } else {
      message.warning('检测到审计链被篡改')
    }
  } catch (err) {
    verifyResult.value = null
    if (isForbidden(err)) {
      forbidden.value = true
      return
    }
    message.error(errorMessage(err, '审计链校验失败'))
  } finally {
    verifying.value = false
  }
}

function handlePageChange(current: number, size: number) {
  page.value = current
  pageSize.value = size
  loadLogs()
}

function handleSizeChange(_current: number, size: number) {
  pageSize.value = size
  page.value = 1
  loadLogs()
}

onMounted(loadLogs)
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

.search-input {
  width: 260px;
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
</style>
