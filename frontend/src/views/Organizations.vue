<template>
  <div class="page fade-in">
    <a-result
      v-if="forbidden"
      status="403"
      title="权限不足"
      sub-title="当前账号没有管理组织的权限（需要 UserManage），请联系管理员分配角色。"
    />
    <template v-else>
      <div class="toolbar">
        <div class="toolbar-left"></div>
        <div class="toolbar-right">
          <a-button :loading="loading" @click="loadOrgs">
            <template #icon><ReloadOutlined /></template>
            刷新
          </a-button>
          <a-button type="primary" @click="openCreate()">
            <template #icon><PlusOutlined /></template>
            新增组织
          </a-button>
        </div>
      </div>

      <div class="table-card" ref="tableWrap">
        <a-table
          :loading="loading"
          :data-source="treeData"
          :columns="columns"
          row-key="id"
          :pagination="false"
          :scroll="{ x: 1050 }"
          size="middle"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'name'">
              <span>{{ record.name }}</span>
            </template>

            <template v-else-if="column.key === 'member_count'">
              {{ record.member_count ?? 0 }} 人
            </template>

            <template v-else-if="column.key === 'tenant_id'">
              {{ record.tenant_id || '—' }}
            </template>

            <template v-else-if="column.key === 'created_at'">
              {{ formatDateTime(record.created_at) || '—' }}
            </template>

            <template v-else-if="column.key === 'action'">
              <a-space>
                <a-button type="link" size="small" @click="openCreate(record.id)">新增子节点</a-button>
                <a-button type="link" size="small" @click="openEdit(record)">编辑</a-button>
                <a-popconfirm
                  title="确定删除该组织吗？存在子节点时会被拒绝。"
                  ok-text="删除"
                  cancel-text="取消"
                  @confirm="removeOrg(record.id)"
                >
                  <a-button type="link" size="small" danger>删除</a-button>
                </a-popconfirm>
              </a-space>
            </template>
          </template>
        </a-table>
      </div>

      <a-modal
        v-model:open="modalOpen"
        :title="editingId ? `编辑组织 · ${editingId}` : '新增组织'"
        :width="520"
        :confirm-loading="saving"
        ok-text="保存"
        cancel-text="取消"
        destroy-on-close
        @ok="saveOrg"
      >
        <a-form layout="vertical">
          <a-form-item v-if="editingId !== null" label="组织 ID">
            <a-input :value="editingId" disabled />
          </a-form-item>
          <a-form-item label="组织名称" required>
            <a-input v-model:value="form.name" placeholder="如 一号厂区" />
          </a-form-item>
          <a-form-item label="父组织">
            <a-select
              v-model:value="form.parent_id"
              placeholder="留空表示根节点"
              allow-clear
              show-search
              option-filter-prop="label"
              :options="parentOptions"
            />
          </a-form-item>
          <a-form-item label="租户 ID（可选，留空继承父组织）">
            <a-input v-model:value="form.tenant_id" placeholder="单租户便携版可留空" />
          </a-form-item>
        </a-form>
      </a-modal>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { useColumnResize } from '@/composables/useColumnResize'
import { message } from 'ant-design-vue'
import { PlusOutlined, ReloadOutlined } from '@ant-design/icons-vue'
import { organizationsApi, type Organization, type OrgInput } from '@/api/organizations'
import { formatDateTime } from '@/utils/time'

interface OrgTreeNode extends Organization {
  children?: OrgTreeNode[]
}

const columns = reactive([
  { title: '组织名称', key: 'name', width: 240 },
  { title: '组织 ID', dataIndex: 'id', key: 'id', width: 170, ellipsis: true },
  { title: '成员数', key: 'member_count', width: 100 },
  { title: '租户 ID', key: 'tenant_id', width: 140 },
  { title: '创建时间', key: 'created_at', width: 170 },
  { title: '操作', key: 'action', width: 230, fixed: 'right' as const },
])

// 表头列可拖动调整宽度；重新打开页面恢复默认列宽。
const tableWrap = ref<HTMLElement | null>(null)
useColumnResize(tableWrap, columns)

const orgs = ref<Organization[]>([])
const loading = ref(false)
const forbidden = ref(false)
const modalOpen = ref(false)
const saving = ref(false)
const editingId = ref<string | null>(null)
const form = reactive<{
  id: string
  name: string
  parent_id: string | null | undefined
  tenant_id: string
}>({
  id: '',
  name: '',
  parent_id: undefined,
  tenant_id: '',
})

const treeData = computed<OrgTreeNode[]>(() => buildTree(orgs.value))

const parentOptions = computed(() =>
  orgs.value
    .filter((org) => org.id !== editingId.value)
    .map((org) => ({ value: org.id, label: org.name })),
)

function buildTree(items: Organization[]): OrgTreeNode[] {
  const map = new Map<string, OrgTreeNode>()
  items.forEach((org) => map.set(org.id, { ...org }))
  const roots: OrgTreeNode[] = []
  map.forEach((node) => {
    if (node.parent_id && map.has(node.parent_id)) {
      const parent = map.get(node.parent_id)
      if (parent) {
        parent.children = parent.children ?? []
        parent.children.push(node)
      }
    } else {
      roots.push(node)
    }
  })
  return roots
}

function isForbidden(err: unknown): boolean {
  return (err as { response?: { status?: number } }).response?.status === 403
}

function detailOf(err: unknown, fallback: string): string {
  const detail = (err as { response?: { data?: { detail?: unknown } } }).response?.data?.detail
  return typeof detail === 'string' && detail ? detail : fallback
}

async function loadOrgs() {
  loading.value = true
  try {
    const res = await organizationsApi.list()
    orgs.value = res.items
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '加载组织失败'))
    }
  } finally {
    loading.value = false
  }
}

function openCreate(parentId?: string) {
  editingId.value = null
  form.id = ''
  form.name = ''
  form.parent_id = parentId
  form.tenant_id = ''
  modalOpen.value = true
}

function openEdit(node: Organization) {
  editingId.value = node.id
  form.id = node.id
  form.name = node.name
  form.parent_id = node.parent_id ?? undefined
  form.tenant_id = node.tenant_id ?? ''
  modalOpen.value = true
}

async function saveOrg() {
  const name = form.name.trim()
  if (!name) {
    message.error('组织名称不能为空')
    return
  }
  const body: OrgInput = {
    name,
    parent_id: form.parent_id ?? null,
    tenant_id: form.tenant_id.trim() || null,
  }
  saving.value = true
  try {
    if (editingId.value) {
      await organizationsApi.update(editingId.value, { ...body, id: editingId.value })
    } else {
      await organizationsApi.create(body)
    }
    message.success(editingId.value ? '组织已更新' : '组织已创建')
    modalOpen.value = false
    await loadOrgs()
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      message.error(detailOf(err, '保存组织失败'))
    }
  } finally {
    saving.value = false
  }
}

async function removeOrg(id: string) {
  try {
    await organizationsApi.remove(id)
    message.success('组织已删除')
    await loadOrgs()
  } catch (err) {
    if (isForbidden(err)) {
      forbidden.value = true
    } else {
      // 409：仍有子节点，后端 detail 已说明原因。
      message.error(detailOf(err, '删除组织失败'))
    }
  }
}

onMounted(loadOrgs)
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

.table-card {
  background: var(--bg-card);
  border-radius: 8px;
  border: 1px solid var(--border-color);
  padding: 16px;
}
</style>
