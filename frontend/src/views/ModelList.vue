<template>
  <div class="model-list-page fade-in">
    <div class="filter-panel">
      <div class="filter-row">
        <div class="filter-fields">
          <span class="filter-label">模型名称</span>
          <a-input-search
            v-model:value="filters.search"
            placeholder="搜索..."
            class="filter-item search-input"
            allow-clear
            @search="applyFilters"
            @change="onSearchChange"
          />

          <span class="filter-label">格式</span>
          <a-select
            v-model:value="filters.format"
            placeholder="全部"
            allow-clear
            class="filter-item"
            @change="applyFilters"
          >
            <a-select-option value="onnx">ONNX</a-select-option>
          </a-select>

          <span class="filter-label">输入类型</span>
          <a-select
            v-model:value="filters.input_type"
            placeholder="全部"
            allow-clear
            class="filter-item"
            @change="applyFilters"
          >
            <a-select-option value="rgb">RGB</a-select-option>
            <a-select-option value="ir">IR</a-select-option>
            <a-select-option value="rgb,ir">RGB + IR</a-select-option>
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
          <template #icon><CloudUploadOutlined /></template>
          上传模型
        </a-button>
      </div>

      <div v-show="filtersExpanded" class="filter-advanced">
        <span class="filter-label">状态</span>
        <a-select
          v-model:value="filters.status"
          placeholder="全部"
          allow-clear
          class="filter-item"
          @change="applyFilters"
        >
          <a-select-option value="completed">可用</a-select-option>
          <a-select-option value="processing">处理中</a-select-option>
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
         :loading="loading" 
         :dataSource="pagedModels" 
         :columns="columns"
         rowKey="id"
         :pagination="false"
         class="model-table"
         :scroll="{ x: 1080 }"
      >
        <template #emptyText>
          <div class="table-empty">
            <a-empty description="暂无模型" />
          </div>
        </template>
        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'name'">
            <span :title="record.name">{{ record.name }}</span>
          </template>

          <template v-if="column.key === 'description'">
            <span :title="record.description || ''">{{ record.description || '—' }}</span>
          </template>

          <template v-if="column.key === 'format'">
            <a-tag>{{ record.format }}</a-tag>
          </template>
          
          <template v-if="column.key === 'input_types'">
            <a-tag v-for="t in record.input_types" :key="t" style="margin-right:4px">
              {{ t.toUpperCase() }}
            </a-tag>
          </template>
          
          <template v-if="column.key === 'status'">
            <a-tag :color="record.status === 'completed' ? 'success' : 'warning'">
               {{ record.status === 'completed' ? '可用' : '处理中' }}
            </a-tag>
          </template>

          <template v-if="column.key === 'created_at'">
             {{ formatDateTime(record.created_at) }}
          </template>

          <template v-if="column.key === 'action'">
            <a-space>
              <a-button 
                 type="link" 
                 :disabled="record.status !== 'completed'"
                 @click="openEditModel(record)"
              >编辑</a-button>
              <a-popconfirm title="确定删除该模型吗？" @confirm="handleDelete(record.id)">
                   <a-button type="link" danger :disabled="record.status !== 'completed'">删除</a-button>
              </a-popconfirm>
            </a-space>
          </template>
        </template>
      </a-table>

      <div class="pagination-wrap" v-if="totalFiltered > 0">
        <span class="pagination-info">
          第 {{ page }}/{{ totalPages }} 页，共 {{ totalFiltered }} 条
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
          :total="totalFiltered"
        />
      </div>
    </div>

    <!-- Upload Modal -->
    <a-modal 
      title="上传模型" 
      v-model:open="showCreate"
      width="500px"
      :bodyStyle="{ maxHeight: '550px', overflowY: 'auto' }"
      destroyOnClose
    >
      <a-form :model="form" ref="formRef" :rules="rules" :label-col="{ span: 5 }" :wrapper-col="{ span: 19 }">
        <a-form-item label="模型名称" name="name">
          <a-input v-model:value="form.name" placeholder="例如: fire-detection-v1.onnx" />
        </a-form-item>
        <a-form-item label="输入类型" name="input_types">
          <a-checkbox-group v-model:value="form.input_types">
            <a-checkbox value="rgb">RGB</a-checkbox>
            <a-checkbox value="ir">IR</a-checkbox>
          </a-checkbox-group>
        </a-form-item>
        <a-form-item label="模型描述">
          <a-textarea v-model:value="form.description" :rows="2" />
        </a-form-item>
        <a-form-item label="模型文件" required :extra="analyzing ? '正在解析元数据...' : ''">
          <div class="upload-zone" @click="fileInput?.click()">
             <CloudUploadOutlined v-if="!analyzing" class="icon" />
             <a-spin v-else size="large" style="margin-bottom: 8px" />
             <div class="text">{{ analyzing ? '解析中...' : '点击上传 .onnx 文件' }}</div>
             <div class="files" v-if="file && !analyzing">{{file.name}} ({{(file.size/1024/1024).toFixed(2)}}MB)</div>
          </div>
          <input type="file" ref="fileInput" accept=".onnx" style="display:none" @change="onFileChange" />
        </a-form-item>
        <a-form-item label="标签映射">
           <LabelMappingEditor v-model="form.label_config" />
        </a-form-item>
      </a-form>
      <template #footer>
        <a-button @click="showCreate = false">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="submit">开始上传</a-button>
      </template>
    </a-modal>

    <!-- Model Edit Modal -->
    <a-modal 
      title="编辑模型" 
      v-model:open="showEditModel"
      width="560px"
      :bodyStyle="{ maxHeight: '620px', overflowY: 'auto' }"
      destroyOnClose
    >
      <a-form
        v-if="editingModel"
        ref="editFormRef"
        :model="editForm"
        :rules="editRules"
        :label-col="{ span: 5 }"
        :wrapper-col="{ span: 19 }"
      >
        <a-form-item label="模型名称" name="name">
          <a-input v-model:value="editForm.name" placeholder="请输入模型名称" />
        </a-form-item>
        <a-form-item label="输入类型" name="input_types">
          <a-checkbox-group v-model:value="editForm.input_types">
            <a-checkbox value="rgb">RGB</a-checkbox>
            <a-checkbox value="ir">IR</a-checkbox>
          </a-checkbox-group>
        </a-form-item>
        <a-form-item label="默认阈值" name="default_threshold">
          <div class="threshold-row">
            <a-slider
              v-model:value="editForm.default_threshold"
              :min="0"
              :max="1"
              :step="0.01"
              class="threshold-slider"
            />
            <a-input-number
              v-model:value="editForm.default_threshold"
              :min="0"
              :max="1"
              :step="0.01"
              class="threshold-input"
            />
          </div>
        </a-form-item>
        <a-form-item label="模型描述">
          <a-textarea v-model:value="editForm.description" :rows="2" />
        </a-form-item>
        <a-form-item label="原始类别">
          <div class="class-names">
            <a-tag v-for="(name, idx) in (editingModel.class_names || [])" :key="idx">
              {{ idx }}: {{ name }}
            </a-tag>
            <span v-if="!editingModel.class_names?.length" class="class-empty">未从模型文件解析到类别</span>
          </div>
        </a-form-item>
        <a-form-item
          label="标签映射"
          extra="映射后的类别名才是检测结果与融合使用的名字；多个模型映射到同名类别才会合并为同一目标。"
        >
          <LabelMappingEditor v-model="editForm.label_config" />
        </a-form-item>
      </a-form>
      <template #footer>
        <a-button @click="showEditModel = false">取消</a-button>
        <a-button type="primary" :loading="updatingModel" @click="saveModelUpdate">保存修改</a-button>
      </template>
    </a-modal>
  </div>
</template>

<script setup lang="ts">
import { ref, reactive, computed, onMounted, watch } from 'vue'
import { useColumnResize } from '@/composables/useColumnResize'
import { modelsApi, type DetectionModel } from '@/api/models'
import { message, Modal } from 'ant-design-vue'
import { CloudUploadOutlined, ReloadOutlined, DownOutlined, UpOutlined } from '@ant-design/icons-vue'
import LabelMappingEditor from '@/components/LabelMappingEditor.vue'
import CustomPagination from '@/components/CustomPagination.vue'
import { formatDateTime, parseServerTime } from '@/utils/time'
import dayjs, { type Dayjs } from 'dayjs'

const models = ref<DetectionModel[]>([])
const loading = ref(false)
const showCreate = ref(false)

const formRef = ref()
const submitting = ref(false)
const analyzing = ref(false)
const fileInput = ref<HTMLInputElement>()
const file = ref<File | null>(null)
// 上传幂等键：同一文件/表单在响应丢失后重试时复用，服务端据此避免重复创建模型。
const uploadId = ref('')

const form = reactive({
  name: '',
  input_types: ['rgb'],
  description: '',
  label_config: null as Record<string, string> | null
})

// Edit Model State
const showEditModel = ref(false)
const editingModel = ref<DetectionModel | null>(null)
const editFormRef = ref()
const updatingModel = ref(false)
const editForm = reactive({
  name: '',
  input_types: [] as string[],
  description: '',
  default_threshold: 0.25,
  label_config: null as Record<string, string> | null,
})
const editRules = {
  name: [{ required: true, message: '请输入模型名称' }],
  input_types: [{ required: true, type: 'array', min: 1, message: '请选择至少一种输入类型' }],
  default_threshold: [
    {
      validator: (_rule: unknown, value: number) => {
        if (value === undefined || value === null || Number.isNaN(value) || value < 0 || value > 1) {
          return Promise.reject(new Error('阈值必须在 0 到 1 之间'))
        }
        return Promise.resolve()
      },
    },
  ],
}

// Filters
const filters = reactive({
  search: '',
  format: undefined as string | undefined,
  input_type: undefined as string | undefined,
  status: undefined as string | undefined,
  description: '',
  dateRange: undefined as [Dayjs, Dayjs] | undefined
})

const filtersExpanded = ref(false)

const page = ref(1)
const pageSize = ref(10)

const totalFiltered = computed(() => filteredModels.value.length)
const totalPages = computed(() => Math.ceil(totalFiltered.value / pageSize.value) || 1)


const filteredModels = computed(() => {
  return models.value.filter(m => {
    if (filters.search && !m.name.toLowerCase().includes(filters.search.toLowerCase())) {
      return false
    }
    if (filters.format && m.format !== filters.format) {
      return false
    }
    if (filters.status && m.status !== filters.status) {
      return false
    }
    if (filters.input_type) {
      const types = m.input_types || []
      if (filters.input_type === 'rgb,ir') {
        if (!types.includes('rgb') || !types.includes('ir')) return false
      } else if (!types.includes(filters.input_type)) {
        return false
      }
    }
    if (filters.description && !m.description.toLowerCase().includes(filters.description.toLowerCase())) {
      return false
    }
    if (filters.dateRange && filters.dateRange.length === 2) {
      // 解析失败保持 NaN，比较恒为 false，与旧的 new Date(...).getTime() 行为一致。
      const created = parseServerTime(m.created_at)?.getTime() ?? Number.NaN
      const start = filters.dateRange[0].startOf('day').valueOf()
      const end = filters.dateRange[1].endOf('day').valueOf()
      if (created < start || created > end) {
        return false
      }
    }
    return true
  })
})


const pagedModels = computed(() => {
  const start = (page.value - 1) * pageSize.value
  const end = start + pageSize.value
  return filteredModels.value.slice(start, end)
})

function onPageChange() {
  // pagination component handles page/pageSize updates, computed recalculates
}

function onPageSizeChange() {
  page.value = 1
}

function applyFilters() {
  page.value = 1
}

function onSearchChange() {
  page.value = 1
}

function resetFilters() {
  filters.search = ''
  filters.format = undefined
  filters.input_type = undefined
  filters.status = undefined
  filters.description = ''
  filters.dateRange = undefined
  page.value = 1
}

const rules = {
  name: [{ required: true, message: '请输入模型名称' }],
  input_types: [{ required: true, type: 'array', min: 1, message: '请选择至少一种输入类型' }]
}

function resetForm() {
  form.name = ''
  form.description = ''
  form.input_types = ['rgb']
  form.label_config = null
  file.value = null
  uploadId.value = ''
  if (fileInput.value) {
    fileInput.value.value = ''
  }
}

function newUploadId(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID()
  }
  return 'xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx'.replace(/[xy]/g, (c) => {
    const r = (Math.random() * 16) | 0
    const v = c === 'x' ? r : (r & 0x3) | 0x8
    return v.toString(16)
  })
}

watch(showCreate, (val) => {
  if (!val) {
    resetForm()
  }
})

const columns = reactive([
  { title: '模型名称', dataIndex: 'name', key: 'name', width: 200, ellipsis: true },
  { title: '格式', key: 'format', width: 100 },
  { title: '支持输入类型', key: 'input_types', width: 150 },
  { title: '描述', dataIndex: 'description', key: 'description', width: 150, ellipsis: true },
  { title: '状态', key: 'status', width: 100 },
  { title: '创建时间', key: 'created_at', width: 180 },
  { title: '操作', key: 'action', width: 200, fixed: 'right' }
])

// 表头列可拖动调整宽度；重新打开页面恢复默认列宽。
const tableWrap = ref<HTMLElement | null>(null)
useColumnResize(tableWrap, columns)

async function loadData() {
  loading.value = true
  try {
    const res = await modelsApi.list({ limit: 100 })
    models.value = res.items
  } finally {
    loading.value = false
  }
}

onMounted(() => {
  loadData()
})

async function handleDelete(id: string) {
  try {
    await modelsApi.delete(id)
    message.success('删除成功')
    loadData()
  } catch(err: any) {
    if (err.response?.status === 409) {
      const detail = err.response.data?.detail || ''
      const match = detail.match(/tasks \[(.*)\]/)
      let countText = '一些'
      if (match && match[1]) {
        countText = match[1].split(',').length.toString()
      }
      
      Modal.error({
        title: '无法删除模型',
        content: `该模型正被 ${countText} 个任务使用，请先删除对应任务。`,
        okText: '知道了',
        centered: true
      })
    }
  }
}

async function onFileChange(e: Event) {
   const target = e.target as HTMLInputElement
   if (target.files && target.files.length > 0) {
      const selectedFile = target.files[0]
      file.value = selectedFile
      uploadId.value = newUploadId()

      // Auto analyze
      const fd = new FormData()
      fd.append('file', selectedFile)

      analyzing.value = true
      try {
        const res = await modelsApi.analyze(fd)
        if (res.label_config && Object.keys(res.label_config).length > 0) {
          form.label_config = res.label_config
          message.success('已自动提取模型标签')
        }
      } catch (err) {
        console.error('Failed to analyze model:', err)
      } finally {
        analyzing.value = false
      }
   }
}

async function submit() {
  if (!formRef.value) return
  try {
    await formRef.value.validate()
  } catch (err) {
    return
  }

  if (!file.value) {
     message.warning('请选择模型文件')
     return
  }

  if (!uploadId.value) uploadId.value = newUploadId()
  const selected = file.value
  const buildFormData = () => {
    const fd = new FormData()
    fd.append('name', form.name)
    fd.append('input_types', JSON.stringify(form.input_types))
    fd.append('description', form.description)
    if (form.label_config) {
      fd.append('label_config', JSON.stringify(form.label_config))
    }
    fd.append('upload_id', uploadId.value)
    fd.append('file', selected)
    return fd
  }

  submitting.value = true
  try {
     let created = false
     try {
       await modelsApi.create(buildFormData())
       created = true
     } catch (firstErr: any) {
       // 浏览器/代理偶发在服务端已处理成功后收不到响应（表现为 Network Error）。
       // 用同一个 upload_id 自动重试一次：若服务端已保存，会幂等返回既有模型。
       if (!firstErr?.response) {
         await new Promise((resolve) => setTimeout(resolve, 700))
         try {
           await modelsApi.create(buildFormData())
           created = true
         } catch (retryErr: any) {
           if (!retryErr?.response) {
             message.error('上传连接中断：后台可能正忙或连接被重置。请点击「开始上传」重试（相同内容不会重复创建模型）')
           } else {
             message.error(retryErr.response?.data?.detail || '上传失败')
           }
         }
       } else {
         message.error(firstErr.response?.data?.detail || '上传失败')
       }
     }
     if (created) {
       message.success('上传成功')
       showCreate.value = false
       // reset is now handled by watcher
       loadData()
     }
  } finally {
     submitting.value = false
  }
}

function openEditModel(model: DetectionModel) {
  editingModel.value = model
  editForm.name = model.name
  editForm.input_types = [...(model.input_types || ['rgb'])]
  editForm.description = model.description || ''
  editForm.default_threshold = model.default_threshold ?? 0.25
  editForm.label_config = model.label_config ? JSON.parse(JSON.stringify(model.label_config)) : null
  showEditModel.value = true
}

async function saveModelUpdate() {
  if (!editingModel.value || !editFormRef.value) return
  try {
    await editFormRef.value.validate()
  } catch {
    return
  }
  updatingModel.value = true
  try {
    await modelsApi.update(editingModel.value.id, {
      name: editForm.name.trim(),
      description: editForm.description,
      input_types: [...editForm.input_types],
      default_threshold: editForm.default_threshold,
      label_config: editForm.label_config || {},
    })
    message.success('模型信息更新成功')
    showEditModel.value = false
    loadData()
  } catch (e) {
    console.error('SAVE MODEL FAILED:', e)
  } finally {
    updatingModel.value = false
  }
}
</script>

<style scoped>
.model-list-page {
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
.desc-input {
  width: 190px;
}
.date-picker {
  width: 250px;
}
.table-wrapper {
  display: flex;
  flex-direction: column;
  flex: 1;
  min-height: 0;
}
.model-table {
  background: var(--bg-card);
  border-radius: 8px;
  box-shadow: var(--shadow-card);
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
}

/* 表格区域始终撑满可用高度（无数据时也保持与有数据时一致的占位）。 */
.model-table :deep(.ant-spin-nested-loading),
.model-table :deep(.ant-spin-container),
.model-table :deep(.ant-table),
.model-table :deep(.ant-table-container) {
  flex: 1;
  display: flex;
  flex-direction: column;
  min-height: 0;
}

.model-table :deep(.ant-table-content) {
  flex: 1;
  display: flex;
  flex-direction: column;
  min-height: 0;
}

/* 行高由内容决定：不再把 table 拉伸到容器高度，否则数据少时每行会被均分撑高。
   数据不足一页时下方留白，与满页列表行高一致。 */
.model-table :deep(.ant-table-content > table) {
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
.upload-zone {
    width: 100%;
    border: 1px dashed var(--border-color);
    border-radius: 8px;
    padding: 20px;
    text-align: center;
    cursor: pointer;
    transition: all 0.3s;
    background: var(--bg-input);
}
.upload-zone:hover {
    border-color: var(--primary-blue);
    background: rgba(9, 30, 66, 0.04);
}
.upload-zone .icon {
    font-size: 32px;
    color: var(--text-secondary);
    margin-bottom: 8px;
}
.upload-zone .text {
    color: var(--text-primary);
    font-size: 14px;
}
.files {
    margin-top: 8px;
    color: var(--success-green);
    font-weight: bold;
}
.threshold-row {
  display: flex;
  align-items: center;
  gap: 12px;
}
.threshold-slider {
  flex: 1;
  margin: 4px 0;
}
.threshold-input {
  width: 90px;
}
.class-names {
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
}
.class-empty {
  color: var(--text-secondary);
  font-size: 13px;
}
</style>
