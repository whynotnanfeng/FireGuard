<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="当前账号没有管理用户的权限（需要「管理用户」权限），请联系超级管理员分配角色。"
    />
    <template v-else>
      <div class="toolbar">
        <div class="toolbar-left">
          <a-tag color="blue">{{ total }} 个账号</a-tag>
          <a-tag v-if="!isSuperAdmin" color="default">可管理本组织非管理员账号</a-tag>
        </div>
        <a-button :loading="loading" @click="loadUsers">
          <template #icon><ReloadOutlined /></template>
          刷新
        </a-button>
      </div>

      <div class="table-card" ref="tableWrap">
        <a-table
          :loading="loading"
          :data-source="users"
          :columns="columns"
          row-key="id"
          :pagination="false"
          :scroll="{ x: 1200 }"
          size="middle"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'username'">
              <span>{{ record.username }}</span>
              <a-tag v-if="record.username === 'fireadmin'" color="gold" style="margin-left: 6px">内置超管</a-tag>
            </template>

            <template v-else-if="column.key === 'org_id'">
              <span>{{ orgLabel(record.org_id) }}</span>
            </template>

            <template v-else-if="column.key === 'roles'">
              <a-tag v-for="role in record.roles || []" :key="role" :color="roleColor(role)">
                {{ roleLabel(role) }}
              </a-tag>
              <span v-if="!record.roles || record.roles.length === 0">—</span>
            </template>

            <template v-else-if="column.key === 'created_at'">
              {{ formatDateTime(record.created_at) || '—' }}
            </template>

            <template v-else-if="column.key === 'action'">
              <a-button
                type="link"
                size="small"
                :disabled="!canEditUser(record)"
                @click="openEdit(record)"
              >
                {{ record.username === 'fireadmin' ? '编辑组织' : '编辑权限' }}
              </a-button>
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

      <a-modal
        v-model:open="modalOpen"
        :title="editing ? `${isBuiltinTarget ? '编辑组织' : '编辑权限'} · ${editing.username}` : '编辑权限'"
        :width="640"
        :confirm-loading="saving"
        ok-text="保存"
        cancel-text="取消"
        destroy-on-close
        @ok="saveAccess"
      >
        <a-alert
          v-if="accessError"
          type="error"
          show-icon
          :message="accessError"
          style="margin-bottom: 14px"
        />
        <a-alert
          v-if="isBuiltinTarget"
          type="info"
          show-icon
          message="内置超级管理员的角色固定为超级管理员，不可修改；可设置所属组织，使其创建的任务归属该组织并共享给同组织成员。"
          style="margin-bottom: 14px"
        />
        <a-form layout="vertical">
          <a-form-item label="所属组织">
            <a-select
              v-model:value="form.org_id"
              placeholder="未分配（仅本人可见自己创建的任务）"
              allow-clear
              show-search
              option-filter-prop="label"
              :options="orgOptions"
            />
          </a-form-item>
          <a-form-item v-if="isBuiltinTarget" label="角色">
            <div class="fixed-role">
              <a-tag color="red">超级管理员</a-tag>
              <span class="fixed-role-note">系统内置角色，不可修改</span>
            </div>
          </a-form-item>
          <a-form-item v-else label="角色（至少一个；可多选，权限取并集）" required>
            <a-checkbox-group v-model:value="form.roles" class="role-checks">
              <a-checkbox v-for="role in assignableRoles" :key="role.code" :value="role.code">
                {{ role.name }}
                <span class="role-code-inline">{{ role.code }}</span>
              </a-checkbox>
            </a-checkbox-group>
          </a-form-item>

          <div class="perm-preview">
            <div class="perm-preview-head">
              <span>所选角色权限并集</span>
              <span class="perm-scope">
                数据范围：{{ selectedScopeLabel }}
              </span>
            </div>
            <div v-for="group in ACTION_GROUPS" :key="group.label" class="perm-preview-row">
              <span class="perm-group-name">{{ group.label }}</span>
              <span class="perm-items">
                <span
                  v-for="action in group.actions"
                  :key="action.code"
                  class="perm-item"
                  :class="{ on: selectedPermissionSet.has(action.code) }"
                >
                  <span class="perm-mark">{{ selectedPermissionSet.has(action.code) ? '✓' : '·' }}</span>
                  {{ action.label }}
                </span>
              </span>
            </div>
          </div>

          <a-alert
            v-if="!isSuperAdmin"
            type="info"
            show-icon
            message="管理员只能分配非管理员角色，且只能调整自己可见组织内的非管理员账号；可授予的功能权限与数据范围不能超过自身权限与可见范围（越权需由更高层级的管理员授予）。"
            style="margin-top: 12px"
          />
        </a-form>
      </a-modal>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { useColumnResize } from '@/composables/useColumnResize'
import { message } from 'ant-design-vue'
import { ReloadOutlined } from '@ant-design/icons-vue'
import { usersApi, type User } from '@/api/users'
import {
  ACTION_GROUPS,
  DATA_SCOPE_LABELS,
  rolesApi,
  type DataScope,
  type RoleDef,
} from '@/api/roles'
import { organizationsApi, type Organization } from '@/api/organizations'
import { useAuthStore } from '@/stores/auth'
import { formatDateTime } from '@/utils/time'

const authStore = useAuthStore()
const isSuperAdmin = computed(() => authStore.isSuperAdmin)

const BUILTIN_NAMES: Record<string, string> = {
  system_admin: '超级管理员',
  security_admin: '安全管理员',
  audit_admin: '审计管理员',
  org_admin: '组织管理员',
  operator: '操作员',
  viewer: '只读用户',
}
const BUILTIN_COLORS: Record<string, string> = {
  system_admin: 'red',
  security_admin: 'volcano',
  audit_admin: 'purple',
  org_admin: 'blue',
  operator: 'cyan',
  viewer: 'default',
  custom: 'geekblue',
}

const columns = reactive([
  { title: '用户名', dataIndex: 'username', key: 'username', width: 190 },
  { title: '用户 ID', dataIndex: 'id', key: 'id', width: 220, ellipsis: true },
  { title: '所属组织', key: 'org_id', width: 200, ellipsis: true },
  { title: '角色', key: 'roles', width: 300 },
  { title: '创建时间', key: 'created_at', width: 170 },
  { title: '操作', key: 'action', width: 120, fixed: 'right' as const },
])

// 表头列可拖动调整宽度；重新打开页面恢复默认列宽。
const tableWrap = ref<HTMLElement | null>(null)
useColumnResize(tableWrap, columns)

const users = ref<User[]>([])
const orgs = ref<Organization[]>([])
const roleCatalog = ref<RoleDef[]>([])
const loading = ref(false)
const forbidden = ref(false)
const total = ref(0)
const page = ref(1)
const pageSize = ref(20)
const pageSizeOptions = ['10', '20', '50', '100']

const modalOpen = ref(false)
const saving = ref(false)
const editing = ref<User | null>(null)
const accessError = ref('')
const form = reactive<{ org_id: string | null | undefined; roles: string[] }>({
  org_id: undefined,
  roles: [],
})

const showTotal = (count: number) => `共 ${count} 条`

const isBuiltinTarget = computed(() => editing.value?.username === 'fireadmin')

const roleMap = computed<Record<string, RoleDef>>(() =>
  Object.fromEntries(roleCatalog.value.map((role) => [role.code, role])),
)

function roleLabel(code: string): string {
  return roleMap.value[code]?.name ?? BUILTIN_NAMES[code] ?? code
}
function roleColor(code: string): string {
  return BUILTIN_COLORS[code] ?? BUILTIN_COLORS.custom
}
function isAdminRole(role: RoleDef): boolean {
  return (
    ['system_admin', 'security_admin', 'audit_admin', 'org_admin'].includes(role.code) ||
    role.actions.some((action) => action === 'user_manage' || action === 'system_manage')
  )
}

const assignableRoles = computed(() =>
  roleCatalog.value.filter((role) => {
    if (role.code === 'system_admin') return false
    if (isSuperAdmin.value) return true
    return !isAdminRole(role)
  }),
)

function canEditUser(record: User): boolean {
  if (isSuperAdmin.value) return true
  if (record.username === 'fireadmin') return false
  if (record.id === authStore.user?.id) return false
  return (record.roles || []).every((code) => {
    const role = roleMap.value[code]
    return !!role && !isAdminRole(role)
  })
}

const orgOptions = computed(() =>
  orgs.value.map((org) => ({
    value: org.id,
    label: `${org.name}（${org.id}）`,
  })),
)

const selectedPermissionSet = computed(() => {
  const set = new Set<string>()
  for (const code of form.roles) {
    for (const action of roleMap.value[code]?.actions ?? []) set.add(action)
  }
  return set
})

const selectedScopeLabel = computed(() => {
  const widths: Record<DataScope, number> = { all: 3, org_subtree: 2, org_self: 1, own: 0 }
  let widest: DataScope = 'own'
  for (const code of form.roles) {
    const scope = roleMap.value[code]?.data_scope
    if (scope && widths[scope] > widths[widest]) widest = scope
  }
  return DATA_SCOPE_LABELS[widest]
})

function isForbidden(err: unknown): boolean {
  return (err as { response?: { status?: number } }).response?.status === 403
}
function detailOf(err: unknown, fallback: string): string {
  const detail = (err as { response?: { data?: { detail?: unknown } } }).response?.data?.detail
  return typeof detail === 'string' && detail ? detail : fallback
}

function orgLabel(orgId: string | null): string {
  if (!orgId) return '未分配'
  const org = orgs.value.find((item) => item.id === orgId)
  return org ? `${org.name}（${org.id}）` : orgId
}

async function loadUsers() {
  loading.value = true
  try {
    const res = await usersApi.list({
      limit: pageSize.value,
      offset: (page.value - 1) * pageSize.value,
    })
    users.value = res.items
    total.value = res.total
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '加载用户失败'))
    }
  } finally {
    loading.value = false
  }
}

async function loadOrgs() {
  try {
    const res = await organizationsApi.list()
    orgs.value = res.items
  } catch {
    orgs.value = []
  }
}

async function loadRoles() {
  try {
    const res = await rolesApi.list()
    roleCatalog.value = res.roles
  } catch {
    roleCatalog.value = Object.entries(BUILTIN_NAMES).map(([code, name]) => ({
      code,
      name,
      description: '',
      actions: [],
      data_scope: 'org_self',
      builtin: true,
    }))
  }
}

function handlePageChange(current: number, size: number) {
  page.value = current
  pageSize.value = size
  loadUsers()
}

function handleSizeChange(_current: number, size: number) {
  pageSize.value = size
  page.value = 1
  loadUsers()
}

function openEdit(user: User) {
  editing.value = user
  form.org_id = user.org_id
  // 内置超管只允许调整组织，角色固定为 system_admin；其他账号去掉不可分配的超级管理员角色。
  form.roles =
    user.username === 'fireadmin'
      ? ['system_admin']
      : (user.roles || []).filter((code) => code !== 'system_admin')
  accessError.value = ''
  modalOpen.value = true
}

async function saveAccess() {
  if (!editing.value) return
  if (form.roles.length === 0) {
    accessError.value = '至少需要分配一个角色'
    return
  }
  saving.value = true
  accessError.value = ''
  try {
    await usersApi.updateAccess(editing.value.id, {
      org_id: form.org_id ?? null,
      roles: [...form.roles],
    })
    message.success('用户权限已更新')
    modalOpen.value = false
    await loadUsers()
  } catch (err) {
    accessError.value = detailOf(err, '更新用户权限失败')
  } finally {
    saving.value = false
  }
}

onMounted(() => {
  loadUsers()
  loadOrgs()
  loadRoles()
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
.toolbar-left {
  display: flex;
  align-items: center;
  gap: 8px;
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
.fixed-role {
  display: flex;
  align-items: center;
  gap: 8px;
  min-height: 32px;
}
.fixed-role-note {
  font-size: 12px;
  color: var(--text-muted);
}
.role-checks {
  display: flex;
  flex-wrap: wrap;
  gap: 8px 18px;
}
.role-code-inline {
  margin-left: 4px;
  font-family: var(--font-mono, monospace);
  font-size: 11px;
  color: var(--text-muted);
}
.perm-preview {
  border: 1px solid var(--border-color);
  border-radius: 8px;
  background: var(--bg-secondary);
  padding: 10px 12px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.perm-preview-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  font-size: 12px;
  font-weight: 600;
  color: var(--text-primary);
}
.perm-scope {
  font-weight: 500;
  color: var(--primary-blue, #4a90d9);
}
.perm-preview-row {
  display: flex;
  gap: 10px;
  font-size: 12px;
  line-height: 1.6;
}
.perm-group-name {
  flex-shrink: 0;
  width: 76px;
  color: var(--text-secondary);
  font-weight: 600;
}
.perm-items {
  display: flex;
  flex-wrap: wrap;
  gap: 4px 12px;
}
.perm-item {
  color: var(--text-muted);
  white-space: nowrap;
}
.perm-item.on {
  color: var(--text-primary);
  font-weight: 500;
}
.perm-mark {
  margin-right: 2px;
}
.perm-item.on .perm-mark {
  color: #389e0d;
}
</style>
