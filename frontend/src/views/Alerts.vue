<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="当前账号没有查看告警的权限（需要「查看告警」权限），请联系超级管理员分配角色。"
    />
    <template v-else>
      <!-- 概览卡片：一眼看出还有多少告警待处理 -->
      <div class="stat-row">
        <div class="stat-card" :class="{ active: filters.status === undefined }" @click="setStatus(undefined)">
          <span class="stat-label">全部告警</span>
          <span class="stat-value">{{ summary.total }}</span>
        </div>
        <div class="stat-card pending" :class="{ active: filters.status === 'new' }" @click="setStatus('new')">
          <span class="stat-label">待认领</span>
          <span class="stat-value">{{ summary.by_status.new }}</span>
        </div>
        <div class="stat-card" :class="{ active: filters.status === 'acked' }" @click="setStatus('acked')">
          <span class="stat-label">已认领</span>
          <span class="stat-value">{{ summary.by_status.acked }}</span>
        </div>
        <div class="stat-card processing" :class="{ active: filters.status === 'investigating' }" @click="setStatus('investigating')">
          <span class="stat-label">处置中</span>
          <span class="stat-value">{{ summary.by_status.investigating }}</span>
        </div>
        <div class="stat-card done" :class="{ active: filters.status === 'resolved' }" @click="setStatus('resolved')">
          <span class="stat-label">已办结</span>
          <span class="stat-value">{{ summary.by_status.resolved }}</span>
        </div>
      </div>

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
            <a-select-option value="new">待认领</a-select-option>
            <a-select-option value="acked">已认领</a-select-option>
            <a-select-option value="investigating">处置中</a-select-option>
            <a-select-option value="resolved">已办结</a-select-option>
          </a-select>

          <span class="filter-label">触发规则</span>
          <a-select
            v-model:value="filters.rule_id"
            class="filter-item rule-filter"
            placeholder="全部规则"
            allow-clear
            show-search
            option-filter-prop="label"
            :options="ruleOptions"
            @change="applyFilters"
          />

          <span class="filter-label">任务</span>
          <a-select
            v-model:value="filters.task_id"
            class="filter-item task-filter"
            placeholder="全部任务"
            allow-clear
            show-search
            option-filter-prop="label"
            :options="taskOptions"
            @change="applyFilters"
          />

          <a-button @click="resetFilters">
            <template #icon><ReloadOutlined /></template>
            重置
          </a-button>
        </div>
        <div class="toolbar-right">
          <a-button :loading="loading" @click="reloadAll">
            <template #icon><ReloadOutlined /></template>
            刷新
          </a-button>
          <a-button type="primary" @click="$router.push('/rules')">
            <template #icon><SafetyOutlined /></template>
            规则管理
          </a-button>
        </div>
      </div>

      <div class="table-card" ref="tableWrap">
        <a-table
          :loading="loading"
          :data-source="alerts"
          :columns="columns"
          row-key="id"
          :pagination="false"
          :scroll="{ x: 1324 }"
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

            <template v-else-if="column.key === 'disposition'">
              <a-tag v-if="record.disposition" :color="dispositionColor(record.disposition)">
                {{ dispositionLabel(record.disposition) }}
              </a-tag>
              <span v-else-if="record.status === 'resolved'" class="muted">未记录结论</span>
              <span v-else class="muted">—</span>
            </template>

            <template v-else-if="column.key === 'rule_id'">
              <a-tooltip :title="record.rule_id">
                <router-link :to="`/rules?focus=${encodeURIComponent(record.rule_id)}`" class="link" @click.stop>
                  {{ ruleName(record.rule_id) }}
                </router-link>
              </a-tooltip>
            </template>

            <template v-else-if="column.key === 'task_id'">
              <a-tooltip :title="record.task_id">
                <span>{{ taskName(record.task_id) }}</span>
              </a-tooltip>
            </template>

            <template v-else-if="column.key === 'hit_count'">
              {{ record.hit_count }} 次
            </template>

            <template v-else-if="column.key === 'escalation_level'">
              <a-tag v-if="record.escalation_level > 0" color="volcano">
                已升级 L{{ record.escalation_level }}
              </a-tag>
              <span v-else class="muted">—</span>
            </template>

            <template v-else-if="column.key === 'owner'">
              <span v-if="record.resolved_by">{{ record.resolved_by }}</span>
              <span v-else-if="record.acked_by">{{ record.acked_by }}</span>
              <span v-else class="muted">未认领</span>
            </template>

            <template v-else-if="column.key === 'created_at_ms'">
              {{ formatDateTime(record.created_at_ms) }}
            </template>

            <template v-else-if="column.key === 'action'">
              <a-space :size="4">
                <a-button type="link" size="small" @click="openDetail(record)">详情</a-button>
                <a-button
                  v-if="record.status === 'new'"
                  type="link"
                  size="small"
                  @click="openAction(record, 'ack')"
                >认领</a-button>
                <a-button
                  v-if="record.status === 'acked' || record.status === 'investigating'"
                  type="link"
                  size="small"
                  @click="openAction(record, 'investigate')"
                >添加进展</a-button>
                <a-button
                  v-if="record.status === 'acked' || record.status === 'investigating'"
                  type="link"
                  size="small"
                  class="resolve-link"
                  @click="openAction(record, 'resolve')"
                >办结</a-button>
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

      <!-- 详情抽屉：告警信息 + 证据 + 完整处置记录 -->
      <a-drawer v-model:open="drawerOpen" title="告警详情" :width="620" destroy-on-close>
        <template v-if="selectedAlert">
          <!-- 处置流程：认领=确认负责人（不关闭）；处理中=核实/记录进展；办结=填写结论并关闭 -->
          <div class="flow-steps">
            <div class="flow-step" :class="{ active: workflowStep === 0, done: workflowStep > 0 }">
              <span class="flow-num">1</span>
              <div>
                <div class="flow-name">待认领</div>
                <div class="flow-desc">告警产生，等待值班员确认负责</div>
              </div>
            </div>
            <span class="flow-arrow">→</span>
            <div class="flow-step" :class="{ active: workflowStep === 1, done: workflowStep > 1 }">
              <span class="flow-num">2</span>
              <div>
                <div class="flow-name">处理中</div>
                <div class="flow-desc">认领后核实处置，可多次记录进展</div>
              </div>
            </div>
            <span class="flow-arrow">→</span>
            <div class="flow-step" :class="{ active: workflowStep === 2, done: workflowStep > 2 }">
              <span class="flow-num">3</span>
              <div>
                <div class="flow-name">已办结</div>
                <div class="flow-desc">选择结论并填写说明后关闭</div>
              </div>
            </div>
          </div>

          <div class="detail-head">
            <a-tag :color="statusColor(selectedAlert.status)">{{ statusLabel(selectedAlert.status) }}</a-tag>
            <a-tag :color="severityColor(selectedAlert.severity)">{{ severityLabel(selectedAlert.severity) }}</a-tag>
            <a-tag v-if="selectedAlert.escalation_level > 0" color="volcano">已升级 L{{ selectedAlert.escalation_level }}</a-tag>
            <a-tag v-if="selectedAlert.hit_count >= 5" color="orange">累计命中 {{ selectedAlert.hit_count }} 次</a-tag>
          </div>

          <a-descriptions bordered :column="2" size="small" class="detail-desc">
            <a-descriptions-item label="触发规则" :span="2">
              <router-link :to="`/rules?focus=${encodeURIComponent(selectedAlert.rule_id)}`" class="link">
                {{ ruleName(selectedAlert.rule_id) }}
              </router-link>
              <span class="muted id-text">{{ selectedAlert.rule_id }}</span>
            </a-descriptions-item>
            <a-descriptions-item label="来源任务" :span="2">
              {{ taskName(selectedAlert.task_id) }}
              <span class="muted id-text">{{ selectedAlert.task_id }}</span>
            </a-descriptions-item>
            <a-descriptions-item label="首次触发">{{ formatDateTime(selectedAlert.created_at_ms) }}</a-descriptions-item>
            <a-descriptions-item label="最近更新">{{ formatDateTime(selectedAlert.updated_at_ms) }}</a-descriptions-item>
            <a-descriptions-item label="认领人">{{ selectedAlert.acked_by || '未认领' }}</a-descriptions-item>
            <a-descriptions-item label="认领时间">{{ selectedAlert.ack_at_ms ? formatDateTime(selectedAlert.ack_at_ms) : '—' }}</a-descriptions-item>
            <a-descriptions-item label="办结人">{{ selectedAlert.resolved_by || '—' }}</a-descriptions-item>
            <a-descriptions-item label="办结时间">{{ selectedAlert.resolved_at_ms ? formatDateTime(selectedAlert.resolved_at_ms) : '—' }}</a-descriptions-item>
            <a-descriptions-item label="处置结论" :span="2">
              <a-tag v-if="selectedAlert.disposition" :color="dispositionColor(selectedAlert.disposition)">
                {{ dispositionLabel(selectedAlert.disposition) }}
              </a-tag>
              <span v-else-if="selectedAlert.status === 'resolved'" class="muted">未记录处置结论</span>
              <span v-else class="muted">尚未办结</span>
            </a-descriptions-item>
            <a-descriptions-item v-if="selectedAlert.resolution_note" label="办结说明" :span="2">
              {{ selectedAlert.resolution_note }}
            </a-descriptions-item>
          </a-descriptions>

          <div class="block-title">
            告警证据
            <span v-if="evidenceShots.length" class="evidence-count">{{ evidenceShots.length }} 张现场截图</span>
          </div>
          <div v-if="evidenceShots.length" class="shot-grid">
            <div v-for="(shot, idx) in evidenceShots" :key="idx" class="shot-card">
              <a-image
                v-if="shot.image_url"
                :src="shot.image_url"
                :width="180"
                :height="101"
                class="shot-img"
              />
              <div v-else class="shot-missing">截图不可用</div>
              <div class="shot-meta">
                <div class="shot-time">{{ formatDateTime(shot.at_ms) }}</div>
                <div class="shot-tags">
                  <a-tag color="volcano" class="shot-class">{{ shot.class_name }}</a-tag>
                  <span class="muted">#{{ shot.track_id }} · {{ (shot.confidence * 100).toFixed(0) }}%</span>
                </div>
              </div>
            </div>
          </div>
          <div v-if="evidenceTextItems.length" class="evidence-text-wrap">
            <div class="evidence-subtitle">检测摘要</div>
            <ul class="evidence-list">
              <li v-for="(item, idx) in evidenceTextItems" :key="idx">{{ item }}</li>
            </ul>
          </div>
          <div v-if="evidenceShots.length === 0 && evidenceTextItems.length === 0" class="muted">暂无证据条目</div>

          <div class="block-title">处置记录</div>
          <a-empty v-if="!timeline.length" description="尚无人工处置记录" :image-style="{ height: '36px' }" />
          <a-timeline v-else class="timeline">
            <a-timeline-item v-for="(entry, idx) in timeline" :key="idx" :color="timelineColor(entry.action)">
              <div class="tl-head">
                <span class="tl-action">{{ timelineActionLabel(entry.action) }}</span>
                <span class="muted">{{ entry.by || '—' }} · {{ formatDateTime(entry.at_ms) }}</span>
              </div>
              <div v-if="entry.disposition" class="tl-line">
                处置结论：<a-tag :color="dispositionColor(entry.disposition)" style="margin-inline-end: 0">
                  {{ dispositionLabel(entry.disposition) }}
                </a-tag>
              </div>
              <div v-if="entry.note" class="tl-note">{{ entry.note }}</div>
            </a-timeline-item>
          </a-timeline>

          <div class="drawer-actions">
            <a-button
              v-if="selectedAlert.status === 'new'"
              type="primary"
              @click="openAction(selectedAlert, 'ack')"
            >认领（确认负责）</a-button>
            <a-button
              v-if="selectedAlert.status === 'acked' || selectedAlert.status === 'investigating'"
              @click="openAction(selectedAlert, 'investigate')"
            >添加处置进展</a-button>
            <a-button
              v-if="selectedAlert.status === 'acked' || selectedAlert.status === 'investigating'"
              type="primary"
              danger
              @click="openAction(selectedAlert, 'resolve')"
            >办结告警</a-button>
            <span v-if="selectedAlert.status === 'new'" class="action-tip">认领并核实后才能办结告警</span>
          </div>
        </template>
      </a-drawer>

      <!-- 处置动作弹窗：所有动作都要留下说明，办结还必须选择处置结论 -->
      <a-modal
        v-model:open="actionOpen"
        :title="actionTitle"
        :width="560"
        :confirm-loading="actionSaving"
        :ok-text="actionOkText"
        cancel-text="取消"
        destroy-on-close
        @ok="submitAction"
      >
        <template v-if="actionAlert">
          <a-alert
            type="info"
            show-icon
            class="action-alert"
            :message="`${severityLabel(actionAlert.severity)}告警 · ${ruleName(actionAlert.rule_id)}`"
            :description="`来源任务：${taskName(actionAlert.task_id)} · 首次触发 ${formatDateTime(actionAlert.created_at_ms)}`"
          />

          <template v-if="actionType === 'resolve'">
            <div class="field-label"><span class="required">*</span> 处置结论</div>
            <a-radio-group v-model:value="actionForm.disposition" class="disp-group">
              <label
                v-for="opt in DISPOSITION_OPTIONS"
                :key="opt.value"
                class="disp-option"
                :class="{ checked: actionForm.disposition === opt.value }"
              >
                <a-radio :value="opt.value" />
                <span class="disp-text">
                  <span class="disp-name">{{ opt.label }}</span>
                  <span class="disp-desc">{{ opt.desc }}</span>
                </span>
              </label>
            </a-radio-group>
          </template>

          <div class="field-label">
            <span v-if="actionType === 'resolve'" class="required">*</span>
            {{ actionType === 'resolve' ? '处置说明' : '备注（可选）' }}
          </div>
          <a-textarea
            v-model:value="actionForm.note"
            :rows="actionType === 'resolve' ? 4 : 3"
            :maxlength="500"
            show-count
            :placeholder="notePlaceholder"
          />
          <div v-if="actionType === 'resolve'" class="quick-notes">
            <span class="muted">常用说明：</span>
            <a-tag
              v-for="q in quickNotes"
              :key="q"
              class="quick-note"
              @click="actionForm.note = q"
            >{{ q }}</a-tag>
          </div>
          <a-alert
            v-if="actionError"
            type="error"
            show-icon
            :message="actionError"
            style="margin-top: 12px"
          />
        </template>
      </a-modal>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, reactive, ref, watch } from 'vue'
import { useColumnResize } from '@/composables/useColumnResize'
import { useRoute, useRouter } from 'vue-router'
import { message } from 'ant-design-vue'
import { ReloadOutlined, SafetyOutlined } from '@ant-design/icons-vue'
import { alertsApi, type Alert, type AlertDisposition, type AlertStatus, type AlertTimelineEntry, type AlertTimelineShot } from '@/api/alerts'
import { rulesApi, type RuleDefinition } from '@/api/rules'
import { tasksApi } from '@/api/tasks'
import { useTaskStore } from '@/stores/task'
import type { Severity } from '@/types/contracts'
import { formatDateTime } from '@/utils/time'

const route = useRoute()
const router = useRouter()
const taskStore = useTaskStore()

const SEVERITY_LABELS: Record<Severity, string> = { info: '提示', warning: '警告', critical: '严重' }
const SEVERITY_COLORS: Record<Severity, string> = { info: 'blue', warning: 'orange', critical: 'red' }

const STATUS_LABELS: Record<AlertStatus, string> = {
  new: '待认领',
  acked: '已认领',
  investigating: '处置中',
  resolved: '已办结',
}
const STATUS_COLORS: Record<AlertStatus, string> = {
  new: 'red',
  acked: 'blue',
  investigating: 'processing',
  resolved: 'green',
}

const DISPOSITION_LABELS: Record<AlertDisposition, string> = {
  true_fire: '确认火情',
  false_alarm: '误报',
  test: '演练测试',
  other: '其他',
}
const DISPOSITION_COLORS: Record<AlertDisposition, string> = {
  true_fire: 'red',
  false_alarm: 'green',
  test: 'purple',
  other: 'default',
}
const DISPOSITION_OPTIONS: Array<{ value: AlertDisposition; label: string; desc: string }> = [
  { value: 'true_fire', label: '确认火情', desc: '现场或复核确认是真实火情，记录已采取的处置措施' },
  { value: 'false_alarm', label: '误报', desc: '非火情干扰（如焊接火花、灯光反光、水汽、烟囱等）' },
  { value: 'test', label: '演练测试', desc: '计划内消防演练、设备测试或演示' },
  { value: 'other', label: '其他', desc: '其他原因，请在说明中写清楚' },
]

const QUICK_NOTES: Record<AlertDisposition, string[]> = {
  true_fire: ['已通知消防并现场处置', '现场确认明火，已使用灭火器扑灭', '已疏散人员并启动应急预案'],
  false_alarm: ['现场核查为焊接作业，非火情', '强光/反光干扰导致误检', '水汽/油烟导致误检'],
  test: ['计划内消防演练', '设备调试与模型测试', '传感器测试产生烟雾'],
  other: ['现场无法到达，已联系负责人核实', '摄像头角度调整中，临时告警'],
}

const columns = reactive([
  { title: '严重度', key: 'severity', width: 86 },
  { title: '状态', key: 'status', width: 96 },
  { title: '处置结论', key: 'disposition', width: 112 },
  { title: '触发规则', dataIndex: 'rule_id', key: 'rule_id', width: 180, ellipsis: true },
  { title: '来源任务', dataIndex: 'task_id', key: 'task_id', width: 180, ellipsis: true },
  { title: '命中', key: 'hit_count', width: 80 },
  { title: '升级', key: 'escalation_level', width: 110 },
  { title: '处置人', key: 'owner', width: 110 },
  { title: '首次触发', key: 'created_at_ms', width: 170 },
  { title: '操作', key: 'action', width: 200, fixed: 'right' as const },
])

// 表头列可拖动调整宽度；重新打开页面恢复默认列宽。
const tableWrap = ref<HTMLElement | null>(null)
useColumnResize(tableWrap, columns)

const alerts = ref<Alert[]>([])
const loading = ref(false)
const forbidden = ref(false)
const total = ref(0)
const page = ref(1)
const pageSize = ref(20)
const pageSizeOptions = ['10', '20', '50', '100']
const filters = reactive<{ status: AlertStatus | undefined; task_id: string | undefined; rule_id: string | undefined }>({
  status: undefined,
  task_id: undefined,
  rule_id: undefined,
})
const summary = reactive<{ total: number; open: number; by_status: Record<AlertStatus, number> }>({
  total: 0,
  open: 0,
  by_status: { new: 0, acked: 0, investigating: 0, resolved: 0 },
})

const rules = ref<RuleDefinition[]>([])
const ruleOptions = computed(() => rules.value.map((rule) => ({ value: rule.id, label: rule.name || rule.id })))
const taskOptions = computed(() =>
  taskStore.tasks.map((task) => ({ value: task.id, label: task.name || task.id })),
)

const selectedAlert = ref<Alert | null>(null)
const drawerOpen = ref(false)

const actionOpen = ref(false)
const actionSaving = ref(false)
const actionType = ref<'ack' | 'investigate' | 'resolve'>('ack')
const actionAlert = ref<Alert | null>(null)
const actionForm = reactive<{ note: string; disposition: AlertDisposition | undefined }>({
  note: '',
  disposition: undefined,
})
const actionError = ref('')

const quickNotes = computed(() => {
  const key = actionForm.disposition
  return key ? (QUICK_NOTES[key] ?? []) : []
})

const actionTitle = computed(() => {
  if (actionType.value === 'ack') return '认领告警（确认由我负责）'
  if (actionType.value === 'investigate') return '添加处置进展'
  return '办结告警（填写结论并关闭）'
})
const actionOkText = computed(() => {
  if (actionType.value === 'ack') return '确认认领'
  if (actionType.value === 'investigate') return '保存进展'
  return '确认办结'
})
const notePlaceholder = computed(() => {
  if (actionType.value === 'ack') return '可选：接警说明（认领只表示由你负责处理，不会关闭告警）'
  if (actionType.value === 'investigate') return '可选：核实情况与已采取的措施（可多次添加进展）'
  return '必填：现场核查情况、处置措施或误报原因（不少于 2 个字）'
})

/** 证据截图时间线：优先后端解析好的 `evidence_timeline`，老响应回退解析 `shot|{...}` 条目。 */
const evidenceShots = computed<AlertTimelineShot[]>(() => {
  const alert = selectedAlert.value
  if (!alert) return []
  if (Array.isArray(alert.evidence_timeline)) return alert.evidence_timeline
  const raw = alert.evidence
  if (!Array.isArray(raw)) return []
  const shots: AlertTimelineShot[] = []
  for (const item of raw) {
    const text = String(item)
    if (!text.startsWith('shot|')) continue
    try {
      const parsed = JSON.parse(text.slice(5)) as AlertTimelineShot
      if (parsed && typeof parsed.at_ms === 'number') {
        if (!parsed.image_url && parsed.file) {
          parsed.image_url = `/api/tasks/${alert.task_id}/alert-snapshots/${parsed.file}`
        }
        shots.push(parsed)
      }
    } catch {
      // 忽略损坏证据条目
    }
  }
  shots.sort((a, b) => a.at_ms - b.at_ms)
  return shots
})

/** 把 `track=.. class=.. conf=.. center=(x,y) seen=a..bms` 证据行转成可读中文。 */
function formatEvidenceText(raw: string): string {
  const match = raw.match(
    /^track=(\d+) class=(\S+) conf=([\d.]+) center=\(([^)]+)\) seen=(\d+)\.\.(\d+)ms$/,
  )
  if (match) {
    const [, track, className, conf, center, firstSeen] = match
    const percent = Math.round(Number(conf) * 100)
    const first = Number(firstSeen)
    const seenText = Number.isFinite(first) && first > 1_000_000_000_000 ? ` · 首次 ${formatDateTime(first)}` : ''
    return `目标 #${track} · 类别 ${className} · 置信度 ${percent}%${seenText}`
  }
  if (raw.startsWith('auto_resolve:')) {
    return `历史自动解除记录（旧版本）：${raw.slice('auto_resolve:'.length).trim()}`
  }
  return raw
}

const evidenceTextItems = computed<string[]>(() => {
  const raw = selectedAlert.value?.evidence
  const items = Array.isArray(raw) ? raw.map((item) => String(item)) : typeof raw === 'string' && raw ? [raw] : []
  return items
    .filter((item) => !item.startsWith('shot|'))
    .map(formatEvidenceText)
})

/** 当前处置步骤：0 待认领，1 处理中（acked/investigating），2 已办结。 */
const workflowStep = computed(() => {
  const status = selectedAlert.value?.status
  if (status === 'resolved') return 2
  if (status === 'acked' || status === 'investigating') return 1
  return 0
})

const timeline = computed<AlertTimelineEntry[]>(() => selectedAlert.value?.timeline ?? [])

const showTotal = (count: number) => `共 ${count} 条`

function severityLabel(value: Severity): string { return SEVERITY_LABELS[value] ?? '—' }
function severityColor(value: Severity): string { return SEVERITY_COLORS[value] ?? 'default' }
function statusLabel(value: AlertStatus): string { return STATUS_LABELS[value] ?? value }
function statusColor(value: AlertStatus): string { return STATUS_COLORS[value] ?? 'default' }
function dispositionLabel(value?: AlertDisposition | null): string {
  return value ? (DISPOSITION_LABELS[value] ?? value) : '—'
}
function dispositionColor(value?: AlertDisposition | null): string {
  return value ? (DISPOSITION_COLORS[value] ?? 'default') : 'default'
}

function ruleName(ruleId: string): string {
  return rules.value.find((rule) => rule.id === ruleId)?.name || ruleId
}

function taskName(taskId: string): string {
  return taskStore.tasks.find((task) => task.id === taskId)?.name || taskId
}

const TIMELINE_LABELS: Record<string, string> = {
  ack: '认领告警',
  investigate: '添加处置进展',
  resolve: '办结告警',
}
function timelineActionLabel(action: string): string {
  return TIMELINE_LABELS[action] ?? action
}
function timelineColor(action: string): string {
  if (action === 'resolve') return 'green'
  if (action === 'ack') return 'blue'
  return 'orange'
}

function isForbidden(err: unknown): boolean {
  return (err as { response?: { status?: number } }).response?.status === 403
}

function detailOf(err: unknown, fallback: string): string {
  const detail = (err as { response?: { data?: { detail?: unknown } } }).response?.data?.detail
  return typeof detail === 'string' && detail ? detail : fallback
}

async function loadSummary() {
  try {
    const res = await alertsApi.summary()
    summary.total = res.total
    summary.open = res.open
    summary.by_status = { ...summary.by_status, ...res.by_status }
  } catch {
    // 概览失败不影响列表展示
  }
}

async function loadAlerts() {
  loading.value = true
  try {
    const res = await alertsApi.list({
      status: filters.status,
      task_id: filters.task_id,
      rule_id: filters.rule_id,
      limit: pageSize.value,
      offset: (page.value - 1) * pageSize.value,
    })
    alerts.value = res.alerts
    total.value = res.total
    if (selectedAlert.value) {
      const fresh = res.alerts.find((item) => item.id === selectedAlert.value?.id)
      if (fresh) selectedAlert.value = fresh
    }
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

async function reloadAll() {
  await Promise.all([loadAlerts(), loadSummary()])
}

async function loadLookups() {
  try {
    const [rulesRes] = await Promise.all([
      rulesApi.list(),
      taskStore.fetchTasks({ limit: 100 }).catch(() => {}),
    ])
    rules.value = rulesRes.rules
  } catch {
    // 规则列表只用于把 rule_id 显示成名称；失败时回退显示 ID。
  }
}

function applyFilters() {
  page.value = 1
  void loadAlerts()
}

function setStatus(status: AlertStatus | undefined) {
  filters.status = status
  applyFilters()
}

function resetFilters() {
  filters.status = undefined
  filters.task_id = undefined
  filters.rule_id = undefined
  page.value = 1
  void loadAlerts()
}

function handlePageChange(current: number, size: number) {
  page.value = current
  pageSize.value = size
  void loadAlerts()
}

function handleSizeChange(_current: number, size: number) {
  pageSize.value = size
  page.value = 1
  void loadAlerts()
}

function openDetail(alert: Alert) {
  selectedAlert.value = alert
  drawerOpen.value = true
}

function openAction(alert: Alert, type: 'ack' | 'investigate' | 'resolve') {
  if (type === 'resolve' && alert.status === 'new') {
    message.warning('请先认领告警，再填写处置结论办结')
    return
  }
  actionAlert.value = alert
  actionType.value = type
  actionForm.note = ''
  actionForm.disposition = type === 'resolve' ? undefined : alert.disposition ?? undefined
  actionError.value = ''
  actionOpen.value = true
}

async function submitAction() {
  const alert = actionAlert.value
  if (!alert) return
  const note = actionForm.note.trim()

  if (actionType.value === 'resolve') {
    if (!actionForm.disposition) {
      actionError.value = '请选择处置结论'
      return
    }
    if (note.length < 2) {
      actionError.value = '请填写不少于 2 个字的处置说明'
      return
    }
  }

  actionSaving.value = true
  actionError.value = ''
  try {
    const expected = alert.updated_at_ms
    const updated = actionType.value === 'ack'
      ? await alertsApi.ack(alert.id, note, expected)
      : actionType.value === 'investigate'
        ? await alertsApi.investigate(alert.id, note, expected)
        : await alertsApi.resolve(alert.id, actionForm.disposition as AlertDisposition, note, expected)
    message.success(`${actionTitle.value}成功`)
    actionOpen.value = false
    if (selectedAlert.value?.id === updated.id) {
      selectedAlert.value = updated
    }
    await Promise.all([loadAlerts(), loadSummary()])
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
      actionOpen.value = false
    } else if ((err as { response?: { status?: number } }).response?.status === 409) {
      // 并发编辑冲突：别的人已先处理，刷新到最新状态后提示，避免覆盖他人操作。
      actionOpen.value = false
      actionError.value = ''
      await Promise.all([loadAlerts(), loadSummary()])
      message.warning(detailOf(err, '告警已被其他人更新，已刷新为最新状态'))
    } else {
      actionError.value = detailOf(err, `${actionTitle.value}失败`)
    }
  } finally {
    actionSaving.value = false
  }
}

watch(
  () => route.query.rule_id,
  (ruleId) => {
    if (typeof ruleId === 'string' && ruleId && ruleId !== filters.rule_id) {
      filters.rule_id = ruleId
      page.value = 1
      void loadAlerts()
    }
  },
)

onMounted(async () => {
  const presetRule = typeof route.query.rule_id === 'string' ? route.query.rule_id : undefined
  const presetStatus = typeof route.query.status === 'string' ? (route.query.status as AlertStatus) : undefined
  if (presetRule) filters.rule_id = presetRule
  if (presetStatus && ['new', 'acked', 'investigating', 'resolved'].includes(presetStatus)) {
    filters.status = presetStatus
  }
  await loadLookups()
  await reloadAll()
})
</script>

<style scoped>
.page {
  display: flex;
  flex-direction: column;
  gap: 14px;
}

.stat-row {
  display: grid;
  grid-template-columns: repeat(5, minmax(0, 1fr));
  gap: 12px;
}

@media (max-width: 1000px) {
  .stat-row { grid-template-columns: repeat(2, minmax(0, 1fr)); }
}

.stat-card {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 12px 16px;
  background: var(--bg-card);
  border: 1px solid var(--border-color);
  border-radius: 8px;
  cursor: pointer;
  transition: border-color 0.15s, box-shadow 0.15s;
}

.stat-card:hover {
  border-color: var(--primary-blue);
}

.stat-card.active {
  border-color: var(--primary-blue);
  box-shadow: 0 0 0 1px var(--primary-blue) inset;
}

.stat-label {
  font-size: 12px;
  color: var(--text-secondary);
}

.stat-value {
  font-size: 22px;
  font-weight: 700;
  color: var(--text-primary);
  font-variant-numeric: tabular-nums;
}

.stat-card.pending .stat-value { color: #e85d26; }
.stat-card.processing .stat-value { color: #1677ff; }
.stat-card.done .stat-value { color: #52c41a; }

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
  gap: 10px;
  align-items: center;
  flex-wrap: wrap;
  row-gap: 10px;
}

.toolbar-right {
  display: flex;
  gap: 10px;
}

.filter-label {
  font-size: 13px;
  color: var(--text-secondary);
  white-space: nowrap;
}

.filter-item {
  min-width: 132px;
}

.rule-filter,
.task-filter {
  min-width: 170px;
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

.link {
  color: var(--primary-blue);
}

.muted {
  color: var(--text-muted);
}

.resolve-link {
  color: #e85d26;
}

.detail-head {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  margin-bottom: 14px;
}

.detail-desc {
  margin-bottom: 8px;
}

.id-text {
  margin-left: 8px;
  font-size: 12px;
}

.block-title {
  margin: 18px 0 8px;
  font-weight: 600;
  color: var(--text-primary);
}

.evidence-list {
  margin: 0;
  padding: 10px 12px 10px 28px;
  background: var(--bg-secondary);
  border: 1px solid var(--border-color);
  border-radius: 6px;
  font-size: 12px;
  line-height: 1.7;
  color: var(--text-secondary);
  max-height: 180px;
  overflow: auto;
}

.timeline {
  margin-top: 8px;
}

.tl-head {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  align-items: baseline;
}

.tl-action {
  font-weight: 600;
  color: var(--text-primary);
}

.tl-line {
  margin-top: 6px;
  font-size: 13px;
  color: var(--text-secondary);
}

.tl-note {
  margin-top: 6px;
  padding: 8px 10px;
  background: var(--bg-secondary);
  border-radius: 6px;
  font-size: 13px;
  line-height: 1.6;
  color: var(--text-primary);
  white-space: pre-wrap;
  word-break: break-word;
}

.action-tip {
  font-size: 12px;
  color: var(--text-muted, #94a3b8);
}

.drawer-actions {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 10px;
  margin-top: 20px;
  padding-top: 16px;
  border-top: 1px solid var(--border-color);
}

.action-alert {
  margin-bottom: 16px;
}

.field-label {
  font-size: 13px;
  font-weight: 600;
  color: var(--text-primary);
  margin: 14px 0 8px;
}

.required {
  color: #ff4d4f;
  margin-right: 2px;
}

.disp-group {
  display: flex;
  flex-direction: column;
  gap: 8px;
  width: 100%;
}

.disp-option {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  padding: 10px 12px;
  border: 1px solid var(--border-color);
  border-radius: 8px;
  cursor: pointer;
  transition: border-color 0.15s, background 0.15s;
  margin: 0;
}

.disp-option.checked {
  border-color: var(--primary-blue);
  background: rgba(74, 144, 217, 0.08);
}

.disp-text {
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.disp-name {
  font-size: 13px;
  font-weight: 600;
  color: var(--text-primary);
}

.disp-desc {
  font-size: 12px;
  color: var(--text-secondary);
  line-height: 1.5;
}

.quick-notes {
  margin-top: 10px;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}

.quick-note {
  cursor: pointer;
  margin-inline-end: 0;
}

.quick-note:hover {
  color: var(--primary-blue);
  border-color: var(--primary-blue);
}

.flow-steps {
  display: flex;
  align-items: center;
  gap: 6px;
  margin-bottom: 14px;
  padding: 10px 12px;
  background: var(--bg-secondary);
  border: 1px solid var(--border-color);
  border-radius: 8px;
}
.flow-step {
  flex: 1;
  display: flex;
  align-items: flex-start;
  gap: 8px;
  opacity: 0.55;
}
.flow-step.active,
.flow-step.done {
  opacity: 1;
}
.flow-num {
  flex-shrink: 0;
  width: 20px;
  height: 20px;
  border-radius: 50%;
  font-size: 11px;
  font-weight: 700;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  background: var(--bg-card);
  border: 1px solid var(--border-color);
  color: var(--text-secondary);
}
.flow-step.active .flow-num {
  background: var(--primary-blue, #4a90d9);
  border-color: var(--primary-blue, #4a90d9);
  color: #fff;
}
.flow-step.done .flow-num {
  background: rgba(82, 196, 26, 0.12);
  border-color: rgba(82, 196, 26, 0.4);
  color: #389e0d;
}
.flow-name {
  font-size: 12px;
  font-weight: 600;
  color: var(--text-primary);
  white-space: nowrap;
}
.flow-desc {
  font-size: 11px;
  line-height: 1.4;
  color: var(--text-muted);
}
.flow-arrow {
  color: var(--text-muted);
  font-size: 12px;
  flex-shrink: 0;
}
.evidence-count {
  margin-left: 8px;
  font-size: 12px;
  font-weight: 400;
  color: var(--text-muted);
}
.shot-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(190px, 1fr));
  gap: 10px;
  margin-bottom: 12px;
}
.shot-card {
  border: 1px solid var(--border-color);
  border-radius: 8px;
  overflow: hidden;
  background: var(--bg-secondary);
}
.shot-img {
  display: block;
}
.shot-missing {
  height: 101px;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 12px;
  color: var(--text-muted);
  background: #111;
}
.shot-meta {
  padding: 6px 8px 8px;
}
.shot-time {
  font-size: 12px;
  font-weight: 500;
  color: var(--text-primary);
}
.shot-tags {
  display: flex;
  align-items: center;
  gap: 4px;
  margin-top: 2px;
  font-size: 12px;
}
.shot-class {
  margin-inline-end: 0;
  font-size: 11px;
  line-height: 16px;
}
.evidence-text-wrap {
  margin-bottom: 8px;
}
.evidence-subtitle {
  font-size: 12px;
  font-weight: 600;
  color: var(--text-secondary);
  margin: 6px 0;
}
</style>
