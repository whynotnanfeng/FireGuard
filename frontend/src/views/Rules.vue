<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="当前账号没有查看或修改规则的权限（需要 RuleRead / RuleWrite），请联系管理员分配角色。"
    />
    <template v-else>
      <div class="toolbar">
        <div class="toolbar-left">
          <span class="hint">规则热更最迟一个加载周期生效，无需重启任务。</span>
        </div>
        <div class="toolbar-right">
          <a-button :loading="loading" @click="loadRules">
            <template #icon><ReloadOutlined /></template>
            刷新
          </a-button>
          <a-button type="primary" @click="openCreate">
            <template #icon><PlusOutlined /></template>
            新建规则
          </a-button>
        </div>
      </div>

      <div class="table-card">
        <a-table
          :loading="loading"
          :data-source="rules"
          :columns="columns"
          row-key="id"
          :pagination="false"
          :scroll="{ x: 1000 }"
          size="middle"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'name'">
              <span :title="record.name">{{ record.name }}</span>
              <a-tag v-if="record.config_error" color="red" style="margin-left: 8px">配置损坏</a-tag>
            </template>

            <template v-else-if="column.key === 'enabled'">
              <a-tag :color="record.enabled ? 'green' : 'default'">
                {{ record.enabled ? '启用' : '停用' }}
              </a-tag>
            </template>

            <template v-else-if="column.key === 'severity'">
              <a-tag :color="severityColor(record.severity)">
                {{ severityLabel(record.severity) }}
              </a-tag>
            </template>

            <template v-else-if="column.key === 'target_classes'">
              <a-tag v-for="cls in record.target_classes || []" :key="cls">{{ cls }}</a-tag>
              <span v-if="!record.target_classes || record.target_classes.length === 0">不限</span>
            </template>

            <template v-else-if="column.key === 'conditions'">
              {{ (record.conditions || []).length }}
              <span v-if="(record.conditions || []).length > 0" class="muted">
                （{{ record.condition_logic === 'any' ? '任一' : '全部' }}）
              </span>
            </template>

            <template v-else-if="column.key === 'debounce_ms'">
              {{ record.debounce_ms ?? 0 }} ms
            </template>

            <template v-else-if="column.key === 'action'">
              <a-space>
                <a-button type="link" size="small" @click="openEdit(record)">编辑</a-button>
                <a-popconfirm title="确定删除该规则吗？" ok-text="删除" cancel-text="取消" @confirm="removeRule(record.id)">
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
        :width="720"
        :confirm-loading="saving"
        ok-text="保存"
        cancel-text="取消"
        destroy-on-close
        @ok="saveRule"
      >
        <a-form :model="form" layout="vertical" class="rule-form">
          <div class="form-grid">
            <a-form-item label="规则 ID" required>
              <a-input
                v-model:value="form.id"
                :disabled="editingId !== null"
                placeholder="如 fire_sustained"
              />
            </a-form-item>
            <a-form-item label="规则名称" required>
              <a-input v-model:value="form.name" placeholder="如 持续火焰告警" />
            </a-form-item>
          </div>

          <a-form-item label="启用">
            <a-switch v-model:checked="form.enabled" />
          </a-form-item>

          <a-form-item label="目标类别（留空表示不限）">
            <a-select
              v-model:value="form.target_classes"
              mode="tags"
              placeholder="fire / smoke，可输入自定义类别"
              :options="classOptions"
            />
          </a-form-item>

          <a-form-item label="区域多边形（x,y;x,y;x,y，留空表示全画面）">
            <a-textarea
              v-model:value="form.region"
              :rows="2"
              placeholder="0,0;640,0;640,480;0,480"
            />
          </a-form-item>

          <div class="form-grid">
            <a-form-item label="最短持续时长（ms）">
              <a-input-number v-model:value="form.min_duration_ms" :min="0" style="width: 100%" placeholder="不限" />
            </a-form-item>
            <a-form-item label="最少目标数">
              <a-input-number v-model:value="form.min_count" :min="0" :precision="0" style="width: 100%" placeholder="不限" />
            </a-form-item>
            <a-form-item label="计数窗口（ms）">
              <a-input-number v-model:value="form.count_window_ms" :min="0" style="width: 100%" placeholder="不限" />
            </a-form-item>
            <a-form-item label="去抖（ms）">
              <a-input-number v-model:value="form.debounce_ms" :min="0" style="width: 100%" />
            </a-form-item>
            <a-form-item label="升级阈值（ms）">
              <a-input-number v-model:value="form.escalate_after_ms" :min="0" style="width: 100%" placeholder="不升级" />
            </a-form-item>
            <a-form-item label="严重度">
              <a-select v-model:value="form.severity" style="width: 100%">
                <a-select-option value="info">提示</a-select-option>
                <a-select-option value="warning">警告</a-select-option>
                <a-select-option value="critical">严重</a-select-option>
              </a-select>
            </a-form-item>
          </div>

          <a-form-item label="组合条件逻辑">
            <a-radio-group v-model:value="form.condition_logic">
              <a-radio-button value="all">全部满足</a-radio-button>
              <a-radio-button value="any">任一满足</a-radio-button>
            </a-radio-group>
          </a-form-item>

          <a-form-item label="组合条件">
            <div class="condition-list">
              <div v-for="(cond, idx) in form.conditions" :key="idx" class="condition-row">
                <a-input v-model:value="cond.class_name" placeholder="类别" style="width: 130px" />
                <a-input-number
                  v-model:value="cond.min_confidence"
                  :min="0"
                  :max="1"
                  :step="0.05"
                  style="width: 130px"
                  placeholder="最低置信度"
                />
                <a-checkbox v-model:checked="cond.in_region">要求位于区域</a-checkbox>
                <a-button type="link" danger @click="form.conditions.splice(idx, 1)">删除</a-button>
              </div>
              <a-button type="dashed" block @click="addCondition">
                <template #icon><PlusOutlined /></template>
                添加条件
              </a-button>
            </div>
          </a-form-item>
        </a-form>
      </a-modal>
    </template>
  </div>
</template>

<script setup lang="ts">
import { onMounted, reactive, ref } from 'vue'
import { message } from 'ant-design-vue'
import { PlusOutlined, ReloadOutlined } from '@ant-design/icons-vue'
import {
  rulesApi,
  type ConditionLogic,
  type RuleDefinition,
  type RuleRegion,
} from '@/api/rules'
import type { Severity } from '@/types/contracts'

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

const columns = [
  { title: '规则 ID', dataIndex: 'id', key: 'id', width: 160, ellipsis: true },
  { title: '名称', key: 'name', width: 200, ellipsis: true },
  { title: '状态', key: 'enabled', width: 80 },
  { title: '严重度', key: 'severity', width: 90 },
  { title: '目标类别', key: 'target_classes', width: 180 },
  { title: '条件', key: 'conditions', width: 110 },
  { title: '去抖', key: 'debounce_ms', width: 100 },
  { title: '操作', key: 'action', width: 140, fixed: 'right' as const },
]

const classOptions = [
  { value: 'fire', label: 'fire' },
  { value: 'smoke', label: 'smoke' },
]

function severityLabel(value: Severity): string {
  return SEVERITY_LABELS[value] ?? '—'
}

function severityColor(value: Severity): string {
  return SEVERITY_COLORS[value] ?? 'default'
}

interface ConditionForm {
  class_name: string
  min_confidence: number | null
  in_region: boolean
}

interface RuleForm {
  id: string
  name: string
  enabled: boolean
  target_classes: string[]
  region: string
  min_duration_ms: number | null
  min_count: number | null
  count_window_ms: number | null
  conditions: ConditionForm[]
  condition_logic: ConditionLogic
  debounce_ms: number | null
  escalate_after_ms: number | null
  severity: Severity
}

function blankForm(): RuleForm {
  return {
    id: '',
    name: '',
    enabled: true,
    target_classes: [],
    region: '',
    min_duration_ms: null,
    min_count: null,
    count_window_ms: null,
    conditions: [],
    condition_logic: 'all',
    debounce_ms: 0,
    escalate_after_ms: null,
    severity: 'warning',
  }
}

const rules = ref<RuleDefinition[]>([])
const loading = ref(false)
const forbidden = ref(false)
const modalOpen = ref(false)
const saving = ref(false)
const editingId = ref<string | null>(null)
const form = reactive<RuleForm>(blankForm())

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
  modalOpen.value = true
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
    min_duration_ms: rule.min_duration_ms,
    min_count: rule.min_count,
    count_window_ms: rule.count_window_ms,
    conditions: (rule.conditions ?? []).map((cond) => ({
      class_name: cond.class_name,
      min_confidence: cond.min_confidence,
      in_region: cond.in_region,
    })),
    condition_logic: rule.condition_logic ?? 'all',
    debounce_ms: rule.debounce_ms ?? 0,
    escalate_after_ms: rule.escalate_after_ms,
    severity: rule.severity ?? 'warning',
  } satisfies RuleForm)
  modalOpen.value = true
}

function addCondition() {
  form.conditions.push({ class_name: '', min_confidence: null, in_region: false })
}

function buildRule(): RuleDefinition | null {
  const id = form.id.trim()
  const name = form.name.trim()
  if (!id) {
    message.error('规则 ID 不能为空')
    return null
  }
  if (!name) {
    message.error('规则名称不能为空')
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
      class_name: cond.class_name.trim(),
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
    min_duration_ms: form.min_duration_ms,
    min_count: form.min_count,
    count_window_ms: form.count_window_ms,
    conditions,
    condition_logic: form.condition_logic,
    debounce_ms: form.debounce_ms ?? 0,
    escalate_after_ms: form.escalate_after_ms,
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
    message.success(`已保存，当前共 ${res.rules.length} 条规则`)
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

.muted {
  color: var(--text-secondary);
}

.rule-form {
  max-height: 62vh;
  overflow-y: auto;
  padding-right: 4px;
}

.form-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 0 16px;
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
