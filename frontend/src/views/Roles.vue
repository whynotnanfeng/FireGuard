<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="仅超级管理员可以查看与配置角色权限（需要系统管理权限）。"
    />
    <template v-else>
      <div class="toolbar">
        <div class="toolbar-left">
          <a-tag color="blue">{{ roles.length }} 个角色</a-tag>
          <a-tag v-if="!isSuperAdmin" color="default">只读：仅超级管理员可修改</a-tag>
          <div class="legend" aria-hidden="true">
            <span class="legend-item">
              <span class="legend-mark on"><CheckOutlined /></span>已授权
            </span>
            <span class="legend-item">
              <span class="legend-mark">–</span>未授权
            </span>
          </div>
        </div>
        <div class="toolbar-right">
          <a-button :loading="loading" @click="loadAll">
            <template #icon><ReloadOutlined /></template>
            刷新
          </a-button>
          <a-button v-if="isSuperAdmin" type="primary" @click="openCreate">
            <template #icon><PlusOutlined /></template>
            新建角色
          </a-button>
        </div>
      </div>

      <div class="matrix-card">
        <div class="matrix-scroll">
          <table class="perm-matrix">
            <thead>
              <tr>
                <th class="perm-col">权限项</th>
                <th
                  v-for="role in roles"
                  :key="role.code"
                  class="role-col"
                  :class="{ editable: canEdit(role) }"
                >
                  <div class="role-head-top">
                    <div class="role-title">
                      <span class="role-name">{{ role.name }}</span>
                      <span class="role-kind" :class="{ custom: !role.builtin }">
                        {{ role.builtin ? '内置' : '自定义' }}
                      </span>
                    </div>
                    <div v-if="canEdit(role)" class="role-actions">
                      <button
                        type="button"
                        class="role-icon-btn"
                        title="编辑角色"
                        aria-label="编辑角色"
                        @click="openEdit(role)"
                      >
                        <EditOutlined />
                      </button>
                      <a-popconfirm
                        :title="`确定删除角色「${role.name}」吗？`"
                        ok-text="删除"
                        cancel-text="取消"
                        @confirm="removeRole(role)"
                      >
                        <button
                          type="button"
                          class="role-icon-btn danger"
                          title="删除角色"
                          aria-label="删除角色"
                        >
                          <DeleteOutlined />
                        </button>
                      </a-popconfirm>
                    </div>
                  </div>
                  <div class="role-code">{{ role.code }}</div>
                  <div class="role-desc" :title="role.description">{{ role.description || '—' }}</div>
                </th>
              </tr>
              <tr class="scope-row">
                <td class="perm-label scope-label">
                  <div class="perm-name">数据范围</div>
                  <div class="perm-desc">决定该角色能查看和操作哪些组织的任务、告警与用户。管理员分配角色时，数据范围不能超过其自身可见范围</div>
                </td>
                <td v-for="role in roles" :key="role.code" class="scope-cell">
                  <a-select
                    v-if="canEdit(role)"
                    :value="role.data_scope"
                    size="small"
                    :options="SCOPE_OPTIONS"
                    :loading="savingKey === role.code"
                    :disabled="savingKey === role.code"
                    @change="(value: unknown) => changeScope(role, value as DataScope)"
                  />
                  <span v-else class="scope-pill">{{ scopeLabel(role.data_scope) }}</span>
                </td>
              </tr>
            </thead>
            <tbody v-for="group in ACTION_GROUPS" :key="group.label">
              <tr class="group-row">
                <td :colspan="roles.length + 1">{{ group.label }}</td>
              </tr>
              <tr v-for="action in group.actions" :key="action.code">
                <td class="perm-label">
                  <div class="perm-name">{{ action.label }}</div>
                  <div class="perm-desc">{{ action.desc }}</div>
                </td>
                <td
                  v-for="role in roles"
                  :key="role.code"
                  class="perm-cell"
                  :class="{ editable: canEdit(role), 'is-on': role.actions.includes(action.code) }"
                >
                  <button
                    v-if="canEdit(role)"
                    type="button"
                    class="perm-toggle"
                    :class="{ on: role.actions.includes(action.code), saving: savingKey === role.code }"
                    :disabled="savingKey === role.code"
                    :aria-pressed="role.actions.includes(action.code)"
                    :title="role.actions.includes(action.code)
                      ? `点击移除「${role.name}」的「${action.label}」权限`
                      : `点击授予「${role.name}」的「${action.label}」权限`"
                    @click="toggleAction(role, action.code)"
                  >
                    <CheckOutlined v-if="role.actions.includes(action.code)" />
                    <span v-else class="toggle-off">+</span>
                  </button>
                  <span v-else class="perm-mark" :class="{ on: role.actions.includes(action.code) }">
                    <CheckOutlined v-if="role.actions.includes(action.code)" />
                    <span v-else>–</span>
                  </span>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <a-modal
        v-model:open="modalOpen"
        :title="editingCode ? '编辑自定义角色' : '新建自定义角色'"
        width="640px"
        :confirm-loading="saving"
        ok-text="保存"
        cancel-text="取消"
        destroy-on-close
        @ok="submitRole"
      >
        <a-alert v-if="formError" type="error" show-icon :message="formError" style="margin-bottom: 12px" />
        <a-form layout="vertical">
          <div class="form-grid" :class="{ single: !editingCode }">
            <a-form-item label="角色名称" required>
              <a-input v-model:value="form.name" :maxlength="64" placeholder="如 仓库安全员" />
            </a-form-item>
            <a-form-item v-if="editingCode" label="角色代码">
              <a-input :value="editingCode" disabled />
            </a-form-item>
          </div>
          <a-form-item label="角色说明">
            <a-textarea v-model:value="form.description" :rows="2" :maxlength="300" placeholder="说明该角色适用于哪类岗位" />
          </a-form-item>
          <a-form-item label="数据范围" required>
            <a-radio-group v-model:value="form.data_scope">
              <a-radio v-for="opt in SCOPE_OPTIONS" :key="opt.value" :value="opt.value">{{ opt.label }}</a-radio>
            </a-radio-group>
          </a-form-item>
          <a-form-item label="功能权限（可跨分组多选，至少勾选一项）" required>
            <div class="modal-perm-summary">已选 {{ form.actions.length }} 项权限</div>
            <a-checkbox-group v-model:value="form.actions" class="modal-perm-groups">
              <div v-for="group in ACTION_GROUPS" :key="group.label" class="modal-perm-group">
                <div class="modal-perm-title">
                  <span>{{ group.label }}</span>
                  <a-button type="link" size="small" class="group-select-btn" @click="toggleGroup(group)">
                    {{ groupAllSelected(group) ? '取消本组' : '全选本组' }}
                  </a-button>
                </div>
                <div class="modal-perm-checks">
                  <a-checkbox v-for="action in group.actions" :key="action.code" :value="action.code">
                    {{ action.label }}
                  </a-checkbox>
                </div>
              </div>
            </a-checkbox-group>
          </a-form-item>
        </a-form>
      </a-modal>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { message } from 'ant-design-vue'
import { CheckOutlined, DeleteOutlined, EditOutlined, PlusOutlined, ReloadOutlined } from '@ant-design/icons-vue'
import {
  ACTION_GROUPS,
  DATA_SCOPE_LABELS,
  rolesApi,
  type DataScope,
  type RoleDef,
} from '@/api/roles'
import { useAuthStore } from '@/stores/auth'

const authStore = useAuthStore()
const isSuperAdmin = computed(() => authStore.isSuperAdmin)

const SCOPE_OPTIONS = (Object.keys(DATA_SCOPE_LABELS) as DataScope[]).map((value) => ({
  value,
  label: DATA_SCOPE_LABELS[value],
}))

const roles = ref<RoleDef[]>([])
const loading = ref(false)
const forbidden = ref(false)
const savingKey = ref('')

function scopeLabel(value: DataScope): string {
  return DATA_SCOPE_LABELS[value] ?? value
}
function canEdit(role: RoleDef): boolean {
  return isSuperAdmin.value && !role.builtin
}
function detailOf(err: unknown, fallback: string): string {
  const detail = (err as { response?: { data?: { detail?: unknown } } }).response?.data?.detail
  return typeof detail === 'string' && detail ? detail : fallback
}
function isForbidden(err: unknown): boolean {
  return (err as { response?: { status?: number } }).response?.status === 403
}

async function loadAll() {
  loading.value = true
  try {
    const res = await rolesApi.list()
    roles.value = res.roles
  } catch (err) {
    if (isForbidden(err)) forbidden.value = true
    else message.error(detailOf(err, '加载角色失败'))
  } finally {
    loading.value = false
  }
}

async function updateRole(
  role: RoleDef,
  patch: Partial<Pick<RoleDef, 'name' | 'actions' | 'data_scope' | 'description'>>,
) {
  savingKey.value = role.code
  try {
    await rolesApi.update(role.code, {
      name: patch.name ?? role.name,
      description: patch.description ?? role.description,
      actions: patch.actions ?? role.actions,
      data_scope: patch.data_scope ?? role.data_scope,
    })
    message.success('角色权限已更新')
    await loadAll()
  } catch (err) {
    message.error(detailOf(err, '更新角色失败'))
  } finally {
    savingKey.value = ''
  }
}

function toggleAction(role: RoleDef, actionCode: string) {
  const next = role.actions.includes(actionCode)
    ? role.actions.filter((item) => item !== actionCode)
    : [...role.actions, actionCode]
  if (next.length === 0) {
    message.warning('角色至少需要保留一项权限')
    return
  }
  void updateRole(role, { actions: next })
}

function changeScope(role: RoleDef, dataScope: DataScope) {
  void updateRole(role, { data_scope: dataScope })
}

async function removeRole(role: RoleDef) {
  try {
    await rolesApi.remove(role.code)
    message.success('角色已删除')
    await loadAll()
  } catch (err) {
    message.error(detailOf(err, '删除角色失败'))
  }
}

// ── 新建 / 编辑弹窗 ──
const modalOpen = ref(false)
const editingCode = ref('')
const saving = ref(false)
const formError = ref('')
const form = reactive<{
  code: string
  name: string
  description: string
  data_scope: DataScope
  actions: string[]
}>({
  code: '',
  name: '',
  description: '',
  data_scope: 'org_self',
  actions: [],
})

function groupAllSelected(group: (typeof ACTION_GROUPS)[number]): boolean {
  return group.actions.every((action) => form.actions.includes(action.code))
}

function toggleGroup(group: (typeof ACTION_GROUPS)[number]) {
  const codes = group.actions.map((action) => action.code)
  if (codes.every((code) => form.actions.includes(code))) {
    const remaining = form.actions.filter((code) => !codes.includes(code))
    if (remaining.length === 0) {
      message.warning('角色至少需要保留一项权限')
      return
    }
    form.actions = remaining
  } else {
    form.actions = Array.from(new Set([...form.actions, ...codes]))
  }
}

function openCreate() {
  editingCode.value = ''
  form.code = ''
  form.name = ''
  form.description = ''
  form.data_scope = 'org_self'
  form.actions = ['task_read', 'model_read', 'rule_read', 'alert_read']
  formError.value = ''
  modalOpen.value = true
}

function openEdit(role: RoleDef) {
  editingCode.value = role.code
  form.code = role.code
  form.name = role.name
  form.description = role.description
  form.data_scope = role.data_scope
  form.actions = [...role.actions]
  formError.value = ''
  modalOpen.value = true
}

async function submitRole() {
  formError.value = ''
  const name = form.name.trim()
  if (!name) {
    formError.value = '请填写角色名称'
    return
  }
  if (form.actions.length === 0) {
    formError.value = '请至少勾选一项功能权限'
    return
  }
  saving.value = true
  try {
    if (editingCode.value) {
      await rolesApi.update(editingCode.value, {
        name,
        description: form.description,
        actions: [...form.actions],
        data_scope: form.data_scope,
      })
      message.success('角色已更新')
    } else {
      // 角色代码由服务端自动生成，前端不传 code。
      await rolesApi.create({
        name,
        description: form.description,
        actions: [...form.actions],
        data_scope: form.data_scope,
      })
      message.success('角色已创建')
    }
    modalOpen.value = false
    await loadAll()
  } catch (err) {
    formError.value = detailOf(err, '保存角色失败')
  } finally {
    saving.value = false
  }
}

onMounted(loadAll)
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
  gap: 12px;
  flex-wrap: wrap;
  background: var(--bg-card, #fff);
  padding: 12px 16px;
  border-radius: 10px;
  border: 1px solid var(--border-color, #e2e8f0);
}

.toolbar-left,
.toolbar-right {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.legend {
  display: inline-flex;
  align-items: center;
  gap: 14px;
  margin-left: 6px;
  font-size: 12px;
  color: var(--text-secondary, #64748b);
}

.legend-item {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.legend-mark {
  width: 20px;
  height: 20px;
  border-radius: 50%;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  font-size: 11px;
  color: var(--text-muted, #94a3b8);
  border: 1px dashed var(--border-color, #cbd5e1);
}

.legend-mark.on {
  color: #1677ff;
  background: rgba(22, 119, 255, 0.1);
  border: 1px solid rgba(22, 119, 255, 0.25);
}

.matrix-card {
  background: var(--bg-card, #fff);
  border: 1px solid var(--border-color, #e2e8f0);
  border-radius: 12px;
  overflow: hidden;
  box-shadow: 0 1px 2px rgba(15, 23, 42, 0.03);
}

.matrix-scroll {
  overflow: auto;
  max-height: calc(100vh - 230px);
}

.perm-matrix {
  width: 100%;
  min-width: 960px;
  border-collapse: separate;
  border-spacing: 0;
  table-layout: auto;
}

.perm-matrix th,
.perm-matrix td {
  border-bottom: 1px solid var(--border-color, #e8edf5);
  border-right: 1px solid var(--border-color, #eef2f7);
  padding: 10px 12px;
  text-align: center;
  vertical-align: middle;
  background: var(--bg-card, #fff);
}

.perm-matrix th:last-child,
.perm-matrix td:last-child {
  border-right: none;
}

.perm-matrix thead th {
  position: sticky;
  top: 0;
  z-index: 4;
  background: var(--bg-secondary, #f8fafc);
  text-align: left;
  vertical-align: top;
  padding: 14px 14px 12px;
  border-bottom: 2px solid var(--border-color, #e2e8f0);
}

.perm-col,
.perm-label {
  text-align: left !important;
  min-width: 220px;
  max-width: 280px;
  position: sticky;
  left: 0;
  z-index: 3;
  background: var(--bg-card, #fff);
  box-shadow: 2px 0 5px -4px rgba(15, 23, 42, 0.18);
}

.perm-col {
  z-index: 6 !important;
  background: var(--bg-secondary, #f8fafc) !important;
  color: var(--text-secondary, #475569);
  font-size: 12px;
  font-weight: 600;
  letter-spacing: 0.3px;
}

.role-col {
  min-width: 152px;
  vertical-align: top !important;
}

.role-head-top {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 4px;
}

.role-title {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
  min-width: 0;
}

.role-name {
  font-size: 14px;
  font-weight: 600;
  color: var(--text-primary, #0f172a);
  line-height: 1.35;
}

.role-kind {
  display: inline-flex;
  align-items: center;
  padding: 0 6px;
  height: 18px;
  border-radius: 4px;
  font-size: 11px;
  font-weight: 500;
  color: var(--text-secondary, #64748b);
  background: #eef2f7;
}

.role-kind.custom {
  color: #3a7bc8;
  background: rgba(74, 144, 217, 0.12);
}

.role-code {
  margin-top: 3px;
  font-family: var(--font-mono, 'SF Mono', Consolas, monospace);
  font-size: 11px;
  color: var(--text-muted, #94a3b8);
  word-break: break-all;
}

.role-desc {
  margin-top: 5px;
  font-size: 12px;
  line-height: 1.55;
  font-weight: 400;
  color: var(--text-secondary, #64748b);
  min-height: 57px;
  display: -webkit-box;
  -webkit-line-clamp: 4;
  -webkit-box-orient: vertical;
  overflow: hidden;
}

.role-actions {
  display: flex;
  align-items: center;
  gap: 2px;
  flex-shrink: 0;
}

.role-icon-btn {
  width: 24px;
  height: 24px;
  padding: 0;
  border: none;
  border-radius: 6px;
  background: transparent;
  color: var(--text-muted, #94a3b8);
  font-size: 13px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  cursor: pointer;
  transition: background 0.15s, color 0.15s;
}

.role-icon-btn:hover {
  background: rgba(74, 144, 217, 0.12);
  color: #3a7bc8;
}

.role-icon-btn.danger:hover {
  background: rgba(232, 93, 38, 0.12);
  color: #e85d26;
}

.group-row td {
  text-align: left !important;
  padding: 8px 14px;
  background: var(--bg-secondary, #f5f8fc);
  border-left: 3px solid rgba(22, 119, 255, 0.45);
  font-size: 12px;
  font-weight: 700;
  letter-spacing: 0.5px;
  color: var(--text-secondary, #475569);
}

.scope-row td {
  background: var(--bg-secondary, #f8fafc);
  border-bottom: 1px solid var(--border-color, #e2e8f0);
}

.scope-label {
  background: var(--bg-secondary, #f8fafc) !important;
}

.scope-cell {
  min-width: 152px;
}

.scope-cell :deep(.ant-select) {
  width: 100%;
  max-width: 190px;
}

.scope-cell :deep(.ant-select-selector) {
  border-radius: 999px !important;
}

.scope-pill {
  display: inline-flex;
  align-items: center;
  padding: 2px 10px;
  border: 1px solid var(--border-color, #dbe3ee);
  border-radius: 999px;
  background: var(--bg-card, #fff);
  color: var(--text-secondary, #475569);
  font-size: 12px;
  font-weight: 500;
  white-space: nowrap;
}

.perm-name {
  font-size: 13px;
  font-weight: 500;
  color: var(--text-primary, #1e293b);
  line-height: 1.45;
}

.perm-desc {
  margin-top: 2px;
  font-size: 12px;
  line-height: 1.45;
  color: var(--text-secondary, #64748b);
}

.perm-cell {
  background: var(--bg-card, #fff);
}

.perm-cell.is-on {
  background: rgba(22, 119, 255, 0.035);
}

.perm-cell.editable {
  cursor: pointer;
}

.perm-cell.editable:hover {
  background: #f5f9ff;
}

.perm-toggle {
  width: 28px;
  height: 28px;
  padding: 0;
  border-radius: 50%;
  border: 1px solid transparent;
  background: transparent;
  color: #1677ff;
  font-size: 14px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  cursor: pointer;
  transition: background 0.15s, border-color 0.15s, color 0.15s;
}

.perm-toggle:hover {
  border-color: #b8d4ff;
  background: #eef6ff;
}

.perm-toggle.on {
  color: #1677ff;
  background: rgba(22, 119, 255, 0.1);
  border-color: rgba(22, 119, 255, 0.25);
}

.perm-toggle:disabled {
  cursor: wait;
  opacity: 0.55;
}

.toggle-off {
  font-size: 15px;
  line-height: 1;
  color: #cbd5e1;
}

.perm-toggle:hover .toggle-off {
  color: #1677ff;
}

.perm-mark {
  display: inline-flex;
  width: 26px;
  height: 26px;
  align-items: center;
  justify-content: center;
  border-radius: 50%;
  color: #cbd5e1;
  font-size: 13px;
}

.perm-mark.on {
  color: #1677ff;
  background: rgba(22, 119, 255, 0.1);
}

.form-grid {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 0 14px;
}

.form-grid.single {
  grid-template-columns: 1fr;
}

.modal-perm-summary {
  font-size: 12px;
  color: var(--text-muted, #64748b);
  margin-bottom: 8px;
}

.modal-perm-groups {
  display: flex;
  flex-direction: column;
  gap: 10px;
  width: 100%;
  max-height: 46vh;
  overflow-y: auto;
  padding-right: 4px;
}

.modal-perm-group {
  padding: 10px 12px;
  border: 1px solid var(--border-color, #e2e8f0);
  border-radius: 8px;
  background: var(--bg-secondary, #f8fafc);
}

.modal-perm-title {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 4px;
  font-size: 12px;
  font-weight: 600;
  color: var(--text-secondary, #475569);
}

.group-select-btn {
  padding: 0 2px;
  height: 22px;
  font-size: 12px;
}

.modal-perm-checks {
  display: flex;
  flex-wrap: wrap;
  gap: 4px 16px;
}
</style>
