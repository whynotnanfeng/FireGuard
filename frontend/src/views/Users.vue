<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="当前账号没有管理用户的权限（需要 UserManage），请联系管理员分配角色。"
    />
    <template v-else>
      <div class="toolbar">
        <div class="toolbar-left">
          <span class="hint">用户列表来自本地账号库；组织与角色变更会写入审计。</span>
        </div>
        <a-button :loading="loading" @click="loadUsers">
          <template #icon><ReloadOutlined /></template>
          刷新
        </a-button>
      </div>

      <div class="table-card">
        <a-table
          :loading="loading"
          :data-source="users"
          :columns="columns"
          row-key="id"
          :pagination="false"
          :scroll="{ x: 900 }"
          size="middle"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'username'">
              <span>{{ record.username }}</span>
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
              <a-button type="link" size="small" @click="openEdit(record)">编辑权限</a-button>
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
        :title="editing ? `编辑权限 · ${editing.username}` : '编辑权限'"
        :width="560"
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
          style="margin-bottom: 16px"
        />
        <a-form layout="vertical">
          <a-form-item label="所属组织">
            <a-select
              v-model:value="form.org_id"
              placeholder="未分配（单租户）"
              allow-clear
              show-search
              option-filter-prop="label"
              :options="orgOptions"
            />
          </a-form-item>
          <a-form-item label="角色（至少一个）" required>
            <a-checkbox-group v-model:value="form.roles" :options="ROLE_OPTIONS" />
          </a-form-item>
          <a-alert
            type="info"
            show-icon
            message="三员分立：系统管理员与审计管理员不得并存，审计管理员只读。"
          />
        </a-form>
      </a-modal>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { message } from 'ant-design-vue'
import { ReloadOutlined } from '@ant-design/icons-vue'
import { ROLE_OPTIONS, usersApi, type Role, type User } from '@/api/users'
import { organizationsApi, type Organization } from '@/api/organizations'
import { formatDateTime } from '@/utils/time'

const ROLE_LABELS: Record<Role, string> = {
  system_admin: '系统管理员',
  security_admin: '安全管理员',
  audit_admin: '审计管理员',
  org_admin: '组织管理员',
  operator: '操作员',
  viewer: '只读用户',
}

const ROLE_COLORS: Record<Role, string> = {
  system_admin: 'red',
  security_admin: 'volcano',
  audit_admin: 'purple',
  org_admin: 'blue',
  operator: 'cyan',
  viewer: 'default',
}

const columns = [
  { title: '用户名', dataIndex: 'username', key: 'username', width: 180 },
  { title: '用户 ID', dataIndex: 'id', key: 'id', width: 220, ellipsis: true },
  { title: '所属组织', key: 'org_id', width: 200, ellipsis: true },
  { title: '角色', key: 'roles', width: 280 },
  { title: '创建时间', key: 'created_at', width: 170 },
  { title: '操作', key: 'action', width: 110, fixed: 'right' as const },
]

const users = ref<User[]>([])
const orgs = ref<Organization[]>([])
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
const form = reactive<{ org_id: string | null | undefined; roles: Role[] }>({
  org_id: undefined,
  roles: [],
})

const showTotal = (count: number) => `共 ${count} 条`

function roleLabel(value: Role): string {
  return ROLE_LABELS[value] ?? value
}

function roleColor(value: Role): string {
  return ROLE_COLORS[value] ?? 'default'
}

const orgOptions = computed(() =>
  orgs.value.map((org) => ({
    value: org.id,
    label: `${org.name}（${org.id}）`,
  })),
)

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
    // 组织列表只用于展示与下拉；无权限时仍可编辑角色，不阻塞用户页。
    orgs.value = []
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
  form.roles = [...user.roles]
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
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      // 400 通常是三员分立校验失败，把后端 detail 直接展示在弹窗里。
      accessError.value = detailOf(err, '更新用户权限失败')
    }
  } finally {
    saving.value = false
  }
}

onMounted(() => {
  loadUsers()
  loadOrgs()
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

.pager {
  display: flex;
  justify-content: flex-end;
  margin-top: 16px;
}
</style>
