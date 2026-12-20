<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="当前账号没有查看或修改规则的权限（需要「查看规则」/「修改规则」权限），请联系超级管理员分配角色。"
    />
    <template v-else>
      <div class="toolbar">
        <div class="toolbar-left">
        </div>
        <div class="toolbar-right">
          <a-button :loading="loading" @click="loadRules">
            <template #icon><ReloadOutlined /></template>
            刷新
          </a-button>
          <a-button type="primary" @click="openCreate()">
            <template #icon><PlusOutlined /></template>
            新建规则
          </a-button>
        </div>
      </div>

      <div class="table-card" ref="tableWrap">
        <a-table
          :loading="loading"
          :data-source="sortedRules"
          :columns="columns"
          row-key="id"
          :pagination="false"
          :row-class-name="(record: RuleDefinition) => record.id === focusId ? 'focus-row' : ''"
          :scroll="{ x: 1100 }"
          size="middle"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'enabled'">
              <a-switch
                :checked="record.enabled"
                size="small"
                :loading="togglingId === record.id"
                :disabled="!!record.config_error"
                @change="(checked: boolean) => toggleEnabled(record, checked)"
              />
            </template>

            <template v-else-if="column.key === 'name'">
              <div class="rule-name-cell">
                <span class="rule-name" :title="record.name">{{ record.name }}</span>
                <a-tag v-if="record.config_error" color="red" style="margin-left: 6px">配置损坏</a-tag>
              </div>
              <div class="rule-id">{{ record.id }}</div>
            </template>

            <template v-else-if="column.key === 'severity'">
              <a-tag :color="severityColor(record.severity)">
                {{ severityLabel(record.severity) }}
              </a-tag>
            </template>

            <template v-else-if="column.key === 'summary'">
              <span v-if="record.config_error" class="muted">配置无法解析，请删除后重建</span>
              <span v-else class="rule-summary">{{ summarizeRule(record) }}</span>
            </template>

            <template v-else-if="column.key === 'action'">
              <a-space :size="4">
                <a-button type="link" size="small" @click="goRuleAlerts(record)">查看告警</a-button>
                <a-button type="link" size="small" @click="openEdit(record)">编辑</a-button>
                <a-popconfirm title="确定删除该规则吗？已产生的告警不受影响。" ok-text="删除" cancel-text="取消" @confirm="removeRule(record.id)">
                  <a-button type="link" size="small" danger>删除</a-button>
                </a-popconfirm>
              </a-space>
            </template>
          </template>
        </a-table>
      </div>

      <a-modal
        v-model:open="modalOpen"
        :title="editingId ? `编辑规则 · ${editingId}` : '新建规则'"
        :width="760"
        :confirm-loading="saving"
        ok-text="保存规则"
        cancel-text="取消"
        destroy-on-close
        @ok="saveRule"
      >
        <div v-if="!editingId" class="preset-row">
          <span class="preset-label">从常用模板开始：</span>
          <a-tag v-for="preset in PRESETS" :key="preset.key" class="preset-tag" @click="applyPreset(preset.key)">
            {{ preset.label }}
          </a-tag>
        </div>

        <a-form :model="form" layout="vertical" class="rule-form">
          <div class="form-section">
            <div class="section-title">基本信息</div>
            <div class="form-grid">
              <a-form-item label="规则名称" required :class="{ 'span-2': editingId === null }">
                <a-input v-model:value="form.name" placeholder="如：持续火焰告警" :maxlength="40" show-count />
              </a-form-item>
              <a-form-item v-if="editingId !== null" label="规则 ID">
                <a-input :value="editingId" disabled />
              </a-form-item>
              <a-form-item label="告警级别">
                <a-radio-group v-model:value="form.severity" button-style="solid">
                  <a-radio-button value="info">提示</a-radio-button>
                  <a-radio-button value="warning">警告</a-radio-button>
                  <a-radio-button value="critical">严重</a-radio-button>
                </a-radio-group>
                <div class="field-hint">提示：仅记录；警告：需值班员处置；严重：确认火情等高风险，需优先办结</div>
              </a-form-item>
              <a-form-item label="启用状态">
                <a-switch v-model:checked="form.enabled" checked-children="启用" un-checked-children="停用" />
                <div class="field-hint">停用后不再产生新告警，已产生的告警不受影响</div>
              </a-form-item>
            </div>
          </div>

          <div class="form-section">
            <div class="section-title">触发条件</div>
            <a-form-item label="目标类别">
              <a-select
                v-model:value="form.target_classes"
                mode="tags"
                placeholder="留空表示不限类别；常用：fire（火焰）/ smoke（烟雾）"
                :options="classOptions"
              />
              <div class="field-hint">只有检测类别命中这里的任一类别，规则才会参与判定</div>
            </a-form-item>

            <div class="form-grid three">
              <a-form-item label="最短持续时长（秒）">
                <a-input-number v-model:value="form.min_duration_sec" :min="0" :step="1" style="width: 100%" placeholder="不限" />
                <div class="field-hint">目标需连续存在超过该时长才告警，过滤瞬时误检</div>
              </a-form-item>
              <a-form-item label="最少目标数">
                <a-input-number v-model:value="form.min_count" :min="0" :precision="0" style="width: 100%" placeholder="不限" />
                <div class="field-hint">画面中同时存在多少个目标才触发（默认 1）</div>
              </a-form-item>
              <a-form-item label="计数窗口（秒）">
                <a-input-number v-model:value="form.count_window_sec" :min="0" :step="1" style="width: 100%" placeholder="不限" />
                <div class="field-hint">配合「最少目标数」：在该时间窗内统计目标</div>
              </a-form-item>
            </div>

            <div class="form-grid three">
              <a-form-item label="去抖时间（秒）">
                <a-input-number v-model:value="form.debounce_sec" :min="0" :step="1" style="width: 100%" />
                <div class="field-hint">同一规则在该时间内只发一条告警，避免刷屏（0 表示不去抖）</div>
              </a-form-item>
              <a-form-item label="升级阈值（秒）">
                <a-input-number v-model:value="form.escalate_sec" :min="0" :step="5" style="width: 100%" placeholder="不升级" />
                <div class="field-hint">告警持续未处理超过该时长自动升级级别</div>
              </a-form-item>
              <a-form-item label="检测区域（可选）">
                <a-textarea v-model:value="form.region" :rows="2" placeholder="留空表示全画面；格式 x,y;x,y;x,y" />
                <div class="field-hint">多边形顶点坐标（采集分辨率像素），至少 3 个点</div>
              </a-form-item>
            </div>
          </div>

          <a-collapse ghost class="advanced-collapse">
            <a-collapse-panel key="advanced" header="高级：逐类别条件（可选，按置信度/区域进一步过滤）">
              <a-form-item label="组合条件逻辑">
                <a-radio-group v-model:value="form.condition_logic">
                  <a-radio-button value="all">全部满足</a-radio-button>
                  <a-radio-button value="any">任一满足</a-radio-button>
                </a-radio-group>
              </a-form-item>
              <div class="condition-list">
                <div v-for="(cond, idx) in form.conditions" :key="idx" class="condition-row">
                  <a-select
                    v-model:value="cond.class_name"
                    mode="tags"
                    :max-tag-count="1"
                    placeholder="类别"
                    :options="classOptions"
                    style="width: 150px"
                  />
                  <a-input-number
                    v-model:value="cond.min_confidence"
                    :min="0"
                    :max="1"
                    :step="0.05"
                    style="width: 140px"
                    placeholder="最低置信度"
                  />
                  <a-checkbox v-model:checked="cond.in_region">要求位于检测区域内</a-checkbox>
                  <a-button type="link" danger size="small" @click="form.conditions.splice(idx, 1)">删除</a-button>
                </div>
                <a-button type="dashed" block @click="addCondition">
                  <template #icon><PlusOutlined /></template>
                  添加条件
                </a-button>
              </div>
            </a-collapse-panel>
          </a-collapse>
        </a-form>
      </a-modal>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { useColumnResize } from '@/composables/useColumnResize'
import { useRoute, useRouter } from 'vue-router'
import { message } from 'ant-design-vue'
import { PlusOutlined, ReloadOutlined } from '@ant-design/icons-vue'
import {
  rulesApi,
  type ConditionLogic,
  type RuleDefinition,
  type RuleRegion,
} from '@/api/rules'
import type { Severity } from '@/types/contracts'

const route = useRoute()
const router = useRouter()

const SEVERITY_LABELS: Record<Severity, string> = { info: '提示', warning: '警告', critical: '严重' }
const SEVERITY_COLORS: Record<Severity, string> = { info: 'blue', warning: 'orange', critical: 'red' }

const columns = reactive([
  { title: '状态', key: 'enabled', width: 80 },
  { title: '规则', key: 'name', width: 220, ellipsis: true },
  { title: '级别', key: 'severity', width: 80 },
  { title: '触发条件', key: 'summary', width: 420 },
  { title: '操作', key: 'action', width: 220, fixed: 'right' as const },
])

// 表头列可拖动调整宽度；重新打开页面恢复默认列宽。
const tableWrap = ref<HTMLElement | null>(null)
useColumnResize(tableWrap, columns)

const classOptions = [
  { value: 'fire', label: 'fire（火焰）' },
  { value: 'smoke', label: 'smoke（烟雾）' },
]

function severityLabel(value: Severity): string { return SEVERITY_LABELS[value] ?? '—' }
function severityColor(value: Severity): string { return SEVERITY_COLORS[value] ?? 'default' }

interface ConditionForm {
  class_name: string[]
  min_confidence: number | null
  in_region: boolean
}

interface RuleForm {
  id: string
  name: string
  enabled: boolean
  target_classes: string[]
  region: string
  min_duration_sec: number | null
  min_count: number | null
  count_window_sec: number | null
  conditions: ConditionForm[]
  condition_logic: ConditionLogic
  debounce_sec: number | null
  escalate_sec: number | null
  severity: Severity
}

function blankForm(): RuleForm {
  return {
    id: '',
    name: '',
    enabled: true,
    target_classes: [],
    region: '',
    min_duration_sec: null,
    min_count: null,
    count_window_sec: null,
    conditions: [],
    condition_logic: 'all',
    debounce_sec: 3,
    escalate_sec: null,
    severity: 'warning',
  }
}

const PRESETS: Array<{
  key: string
  label: string
  apply: (form: RuleForm) => void
}> = [
  {
    key: 'fire_sustained',
    label: '持续火焰（推荐）',
    apply: (f) => {
      f.name = '持续火焰告警'
      f.severity = 'critical'
      f.target_classes = ['fire']
      f.min_duration_sec = 3
      f.min_count = 1
      f.debounce_sec = 10
      f.escalate_sec = 60
    },
  },
  {
    key: 'smoke_fast',
    label: '烟雾快速告警',
    apply: (f) => {
      f.name = '烟雾告警'
      f.severity = 'warning'
      f.target_classes = ['smoke']
      f.min_duration_sec = 2
      f.min_count = 1
      f.debounce_sec = 10
      f.escalate_sec = 120
    },
  },
  {
    key: 'blank',
    label: '空白规则',
    apply: () => {
      const fresh = blankForm()
      Object.assign(form, fresh)
    },
  },
]

const rules = ref<RuleDefinition[]>([])
const loading = ref(false)
const forbidden = ref(false)
const togglingId = ref<string | null>(null)
const modalOpen = ref(false)
const saving = ref(false)
const editingId = ref<string | null>(null)
const form = reactive<RuleForm>(blankForm())
const focusId = computed(() => (typeof route.query.focus === 'string' ? route.query.focus : ''))

const sortedRules = computed(() =>
  [...rules.value].sort((a, b) => Number(b.enabled) - Number(a.enabled) || a.name.localeCompare(b.name, 'zh-CN')),
)

/** 把规则转成一句人能读懂的话，避免用户对着字段猜含义。 */
function summarizeRule(rule: RuleDefinition): string {
  const parts: string[] = []
  const classes = (rule.target_classes ?? []).map((c) => (c === 'fire' ? '火焰' : c === 'smoke' ? '烟雾' : c)).join('/')
  parts.push(classes ? `${classes}目标` : '任意目标')
  if (rule.min_count && rule.min_count > 1) {
    parts.push(rule.count_window_ms ? `${Math.round(rule.count_window_ms / 1000)} 秒内至少 ${rule.min_count} 个` : `至少 ${rule.min_count} 个`)
  }
  if (rule.min_duration_ms) parts.push(`持续 ≥ ${formatSeconds(rule.min_duration_ms)}`)
  if (rule.region && rule.region.points?.length) parts.push(`位于指定区域（${rule.region.points.length} 点）`)
  if (rule.conditions?.length) {
    const logic = rule.condition_logic === 'any' ? '任一' : '全部'
    const cond = rule.conditions
      .map((c) => `${c.class_name}${c.min_confidence ? ` 置信度≥${c.min_confidence}` : ''}${c.in_region ? ' 且在区域内' : ''}`)
      .join('、')
    parts.push(`${logic}满足 ${cond}`)
  }
  let text = parts.join('，')
  if (rule.debounce_ms) text += `；去抖 ${formatSeconds(rule.debounce_ms)}`
  if (rule.escalate_after_ms) text += `；${formatSeconds(rule.escalate_after_ms)}未处理升级`
  return text
}

function formatSeconds(ms: number): string {
  const sec = ms / 1000
  return Number.isInteger(sec) ? `${sec} 秒` : `${sec.toFixed(1)} 秒`
}

function msToSec(ms: number | null | undefined): number | null {
  if (ms === null || ms === undefined) return null
  return Math.round(ms) / 1000
}

function secToMs(sec: number | null | undefined): number | null {
  if (sec === null || sec === undefined) return null
  return Math.max(0, Math.round(sec * 1000))
}

function isForbidden(err: unknown): boolean {
  return (err as { response?: { status?: number } }).response?.status === 403
}

function detailOf(err: unknown, fallback: string): string {
  const detail = (err as { response?: { data?: { detail?: unknown } } }).response?.data?.detail
  return typeof detail === 'string' && detail ? detail : fallback
}

async function loadRules() {
  loading.value = true
  try {
    const res = await rulesApi.list()
    rules.value = res.rules
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '加载规则失败'))
    }
  } finally {
    loading.value = false
  }
}

function formatRegion(region: RuleRegion | null | undefined): string {
  if (!region || region.points.length === 0) return ''
  return region.points.map(([x, y]) => `${x},${y}`).join(';')
}

/** 解析 "x,y;x,y" 为点数组；空串返回 []，格式错误返回 null。 */
function parseRegion(text: string): Array<[number, number]> | null {
  const trimmed = text.trim()
  if (!trimmed) return []
  const points: Array<[number, number]> = []
  for (const pair of trimmed.split(';')) {
    const part = pair.trim()
    if (!part) continue
    const [xRaw, yRaw] = part.split(',')
    const x = Number(xRaw)
    const y = Number(yRaw)
    if (!Number.isFinite(x) || !Number.isFinite(y)) return null
    points.push([x, y])
  }
  return points
}

function openCreate() {
  editingId.value = null
  Object.assign(form, blankForm())
  form.debounce_sec = 3
  modalOpen.value = true
}

function applyPreset(key: string) {
  const preset = PRESETS.find((item) => item.key === key)
  if (preset) preset.apply(form)
}

function openEdit(rule: RuleDefinition) {
  if (rule.config_error) {
    message.warning('该规则配置已损坏，请删除后重建')
    return
  }
  editingId.value = rule.id
  Object.assign(form, {
    id: rule.id,
    name: rule.name,
    enabled: rule.enabled,
    target_classes: [...(rule.target_classes ?? [])],
    region: formatRegion(rule.region),
    min_duration_sec: msToSec(rule.min_duration_ms),
    min_count: rule.min_count,
    count_window_sec: msToSec(rule.count_window_ms),
    conditions: (rule.conditions ?? []).map((cond) => ({
      class_name: cond.class_name ? [cond.class_name] : [],
      min_confidence: cond.min_confidence,
      in_region: cond.in_region,
    })),
    condition_logic: rule.condition_logic ?? 'all',
    debounce_sec: msToSec(rule.debounce_ms ?? 0) ?? 0,
    escalate_sec: msToSec(rule.escalate_after_ms),
    severity: rule.severity ?? 'warning',
  } satisfies RuleForm)
  modalOpen.value = true
}

function addCondition() {
  form.conditions.push({ class_name: [], min_confidence: null, in_region: false })
}

function buildRule(): RuleDefinition | null {
  // 新建时 id 留空交由服务端生成；编辑保留原 id 且不可修改。
  const id = editingId.value ? form.id.trim() : ''
  const name = form.name.trim()
  if (!name) {
    message.error('规则名称不能为空')
    return null
  }
  if (editingId.value && !id) {
    message.error('规则 ID 不能为空')
    return null
  }
  if (id && !/^[a-zA-Z0-9_-]+$/.test(id)) {
    message.error('规则 ID 只能包含英文、数字、下划线和短横线')
    return null
  }
  const points = parseRegion(form.region)
  if (points === null) {
    message.error('区域格式应为 "x,y;x,y;x,y"')
    return null
  }
  if (points.length > 0 && points.length < 3) {
    message.error('区域至少需要 3 个点，否则规则永远不会命中')
    return null
  }
  const conditions = form.conditions
    .map((cond) => ({
      class_name: (cond.class_name?.[0] || '').trim(),
      min_confidence: cond.min_confidence ?? 0,
      in_region: cond.in_region,
    }))
    .filter((cond) => cond.class_name.length > 0)

  return {
    id,
    name,
    enabled: form.enabled,
    target_classes: form.target_classes.map((cls) => cls.trim()).filter((cls) => cls.length > 0),
    region: points.length > 0 ? { points } : null,
    min_duration_ms: secToMs(form.min_duration_sec),
    min_count: form.min_count,
    count_window_ms: secToMs(form.count_window_sec),
    conditions,
    condition_logic: form.condition_logic,
    debounce_ms: secToMs(form.debounce_sec) ?? 0,
    escalate_after_ms: secToMs(form.escalate_sec),
    severity: form.severity,
  }
}

async function saveRule() {
  const rule = buildRule()
  if (!rule) return
  saving.value = true
  try {
    const res = editingId.value
      ? await rulesApi.upsert([rule])
      : await rulesApi.create([rule])
    rules.value = res.rules
    message.success(editingId.value ? '规则已保存，最迟 30 秒内生效' : '规则已创建，最迟 30 秒内生效')
    modalOpen.value = false
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '保存规则失败'))
    }
  } finally {
    saving.value = false
  }
}

async function toggleEnabled(rule: RuleDefinition, checked: boolean) {
  togglingId.value = rule.id
  try {
    const res = await rulesApi.upsert([{ ...rule, enabled: checked }])
    rules.value = res.rules
    message.success(checked ? `已启用「${rule.name}」` : `已停用「${rule.name}」`)
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '切换规则状态失败'))
    }
  } finally {
    togglingId.value = null
  }
}

async function removeRule(id: string) {
  try {
    await rulesApi.delete(id)
    message.success('规则已删除')
    await loadRules()
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '删除规则失败'))
    }
  }
}

function goRuleAlerts(rule: RuleDefinition) {
  router.push({ path: '/alerts', query: { rule_id: rule.id } })
}

onMounted(loadRules)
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

.toolbar-left {
  flex: 1;
  min-width: 260px;
}

.toolbar-right {
  display: flex;
  gap: 12px;
}

.hint {
  font-size: 13px;
  line-height: 1.6;
  color: var(--text-secondary);
}

.link {
  color: var(--primary-blue);
}

.table-card {
  background: var(--bg-card);
  border-radius: 8px;
  border: 1px solid var(--border-color);
  padding: 16px;
}

.muted {
  color: var(--text-muted);
}

.rule-name-cell {
  display: flex;
  align-items: center;
}

.rule-name {
  font-weight: 600;
  color: var(--text-primary);
}

.rule-id {
  margin-top: 2px;
  font-size: 12px;
  color: var(--text-muted);
  font-family: var(--font-mono, monospace);
}

.rule-summary {
  font-size: 13px;
  line-height: 1.6;
  color: var(--text-secondary);
}

:deep(.focus-row) {
  background: rgba(74, 144, 217, 0.08);
}

.preset-row {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
  margin-bottom: 14px;
  padding: 10px 12px;
  background: var(--bg-secondary);
  border: 1px solid var(--border-color);
  border-radius: 8px;
}

.preset-label {
  font-size: 12px;
  color: var(--text-secondary);
}

.preset-tag {
  cursor: pointer;
  margin-inline-end: 0;
  padding: 2px 10px;
}

.preset-tag:hover {
  color: var(--primary-blue);
  border-color: var(--primary-blue);
}

.rule-form {
  max-height: 62vh;
  overflow-y: auto;
  padding-right: 4px;
}

.form-section {
  margin-bottom: 14px;
  padding: 14px 16px 2px;
  border: 1px solid var(--border-color);
  border-radius: 10px;
  background: var(--bg-card);
}

.section-title {
  font-size: 13px;
  font-weight: 600;
  color: var(--text-primary);
  margin-bottom: 12px;
}

.form-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 0 16px;
}

.form-grid.three {
  grid-template-columns: repeat(3, minmax(0, 1fr));
}

.form-grid .span-2 {
  grid-column: 1 / -1;
}

@media (max-width: 720px) {
  .form-grid,
  .form-grid.three { grid-template-columns: 1fr; }
}

.field-hint {
  margin-top: 2px;
  font-size: 12px;
  line-height: 1.5;
  color: var(--text-muted);
}

.advanced-collapse {
  margin-bottom: 4px;
}

.condition-list {
  display: flex;
  flex-direction: column;
  gap: 8px;
  width: 100%;
}

.condition-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
</style>
