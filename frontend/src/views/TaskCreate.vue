<template>
  <a-modal
    :open="true"
    :footer="null"
    :closable="true"
    :mask-closable="false"
    :keyboard="false"
    @cancel="$emit('close')"
    width="920px"
    centered
    destroyOnClose
    class="task-create-modal"
  >
    <template #title>
      <div class="modal-title-wrap">
        <div class="modal-title">新建检测任务</div>
      </div>
    </template>

    <div class="task-create-form">
      <a-form :model="form" :rules="rules" ref="formRef" layout="vertical" class="task-form">

        <!-- 1. 基本信息 -->
        <section class="step-card">
          <header class="step-head">
            <span class="step-badge">1</span>
            <div>
              <h3 class="step-title">基本信息</h3>
            </div>
          </header>

          <div class="type-grid" role="radiogroup" aria-label="任务类型">
            <button
              type="button"
              class="type-card"
              :class="{ active: form.task_type === 'image' }"
              @click="selectTaskType('image')"
            >
              <span class="type-name">图片检测</span>
              <span class="type-desc">批量上传 RGB / IR 图片，输出标注结果与统计</span>
            </button>
            <button
              type="button"
              class="type-card"
              :class="{ active: form.task_type === 'video' }"
              @click="selectTaskType('video')"
            >
              <span class="type-name">视频检测</span>
              <span class="type-desc">上传本地视频文件，离线逐帧检测并导出结果</span>
            </button>
            <button
              type="button"
              class="type-card"
              :class="{ active: form.task_type === 'stream' }"
              @click="selectTaskType('stream')"
            >
              <span class="type-name">实时视频流</span>
              <span class="type-desc">接入 RTSP 摄像头或无人机图传，实时画框并触发告警</span>
            </button>
          </div>

          <a-form-item label="任务名称" name="name" class="first-field">
            <a-input v-model:value="form.name" placeholder="例如：一号仓库东侧通道实时监控" :maxlength="50" showCount />
          </a-form-item>

          <a-form-item label="任务描述" class="desc-item">
            <a-textarea v-model:value="form.description" :rows="2" placeholder="可选：记录点位说明、负责人或用途，便于后续检索" :maxlength="200" showCount />
          </a-form-item>
        </section>

        <!-- 2. 检测模型 -->
        <div class="steps-row">
          <section class="step-card">
            <header class="step-head">
              <span class="step-badge">2</span>
              <div>
                <h3 class="step-title">选择检测模型</h3>
                </div>
            </header>

            <TaskModelConfigSection
              :selected-models="selectedModels"
              :filtered-models="filteredModels"
              :loading-models="loadingModels"
              :fusion-config="fusionConfig"
              :is-model-selected-by-other="isModelSelectedByOther"
              @add-model="addModel"
              @remove-model="removeModel"
              @model-change="handleMultiModelChange"
              @configure-model="openPerModelConfig"
            />

            <div v-if="selectedModels.length === 1 && selectedModels[0].model_id" class="threshold-card">
              <div class="threshold-info">
                <span class="threshold-title">检测配置</span>
                <span v-if="categories.length > 0" class="threshold-summary">
                  已选择 {{ selectedCategoriesCount }}/{{ categories.length }} 个类别 · 全局阈值 {{ globalThreshold }}
                </span>
              </div>
              <a-button size="small" @click="showDetectionConfig = true">
                <template #icon><SettingOutlined /></template>
                配置类别和阈值
              </a-button>
            </div>

            <div v-if="hasAnyModelSelected" class="device-card">
              <div class="device-label">
                <ThunderboltOutlined />
                推理设备
              </div>
              <a-radio-group v-model:value="form.use_gpu" button-style="solid">
                <a-radio-button :value="false">CPU 推理</a-radio-button>
                <a-radio-button :value="true" :disabled="!gpuAvailable && !gpuChecking">GPU 推理</a-radio-button>
              </a-radio-group>
              <a-button @click="checkGpuStatus" :loading="gpuChecking">
                {{ gpuAvailable ? '重新检测 GPU' : '检测 GPU 状态' }}
              </a-button>
              <span v-if="gpuStatusMsg" class="gpu-status-msg" :class="gpuAvailable ? 'gpu-ok' : 'gpu-fail'">
                {{ gpuStatusMsg }}
              </span>
            </div>
          </section>
        </div>

        <!-- 3. 数据来源 -->
        <section class="step-card">
          <header class="step-head">
            <span class="step-badge">3</span>
            <div>
              <h3 class="step-title">数据来源</h3>
            </div>
          </header>

          <TaskSourceSection
            :form="form"
            :has-any-model-selected="hasAnyModelSelected"
            :has-ir-model="hasIrModel"
            :needs-dual-source="needsDualSource"
            :ir-only-source="irOnlySingleSource"
            :allowed-source-types="allowedSourceTypes"
            :source-url-placeholder="sourceUrlPlaceholder"
            :onvif-scanning="onvifScanning"
            v-model:rgb-files="rgbFiles"
            v-model:ir-files="irFiles"
            @source-change="handleSourceChange"
            @scan-onvif="scanOnvif"
          />

          <!-- 双光配准：只有实时流任务运行期会做 IR→主路空间配准 -->
          <div v-if="needsDualSource && form.task_type === 'stream'" class="registration-box">
            <div class="registration-head">
              <div class="registration-title-wrap">
                <span class="registration-title">双光空间配准（IR → 主路）</span>
                <a-tag color="blue">固定安装位 · 可选</a-tag>
              </div>
              <a-button type="link" size="small" @click="showRegistrationGuide = !showRegistrationGuide">
                {{ showRegistrationGuide ? '收起说明' : '查看怎么填' }}
              </a-button>
            </div>
            <p class="registration-desc">
              系统以<strong>主路 RGB 画面</strong>为统一坐标系：IR 帧先按此矩阵对齐到 RGB，再做检测与融合。
              同一双光镜头（共光轴）可留空；独立镜头或两个摄像头存在视差时必须填写，否则热成像检出的框会错位显示到 RGB 画面上。
            </p>
            <a-input
              v-model:value="form.homography"
              placeholder="按行填写 8 或 9 个数字，例如 1,0,6, 0,1,-4, 0,0,1"
              allow-clear
            />
            <div
              v-if="homographyCheck.message"
              class="registration-status"
              :class="homographyCheck.valid ? 'ok' : 'error'"
            >
              {{ homographyCheck.message }}
            </div>
            <div v-if="showRegistrationGuide" class="registration-guide">
              <div class="guide-title">配准矩阵怎么填？</div>
              <ol class="guide-steps">
                <li>
                  <strong>先判断是否需要：</strong>同一双光模组且两路画面基本重合 → 可留空；
                  两枚独立镜头或两个摄像头 → 必须填写。留空时系统按“两路像素直接对齐”处理，
                  IR 里的目标会按原像素位置画到 RGB 上，出现“RGB 上没有目标却有框”的错位现象。
                </li>
                <li>
                  <strong>取对应点：</strong>截取同一时刻的 RGB 与 IR 画面，找 4 个以上同一物理点
                  （墙角、门框、灯座等），分别记录它们在两张图中的像素坐标
                  <code>(x_ir, y_ir)</code> 与 <code>(x_rgb, y_rgb)</code>。
                  坐标按系统采集/检测分辨率（如 640×360 或 1280×720），不是摄像头原始 4K 分辨率。
                </li>
                <li>
                  <strong>求矩阵并填入：</strong>用 OpenCV <code>cv2.findHomography(ir_pts, rgb_pts)</code>
                  或单应矩阵工具算出 3×3 矩阵，按行写 8 或 9 个数（可省略最后的 1）。
                  仅平移/缩放时可手写：水平平移 dx、垂直平移 dy 对应
                  <code>1,0,dx, 0,1,dy, 0,0,1</code>；例如
                  <code>1,0,6, 0,1,-4, 0,0,1</code> 表示 IR 中 (100,100) 的点在 RGB 中位于 (106,96)。
                </li>
                <li>
                  <strong>验证与同步：</strong>两路画面时间差需在 500ms 内（超过时 IR 帧不参与双光模型配对）；
                  运行时对照 RGB 画面，确认框与真实目标重合，若仍有偏移说明矩阵需要重新取点计算。
                  IR 能看到而 RGB 看不到的热源/烟后目标，按配准位置画在 RGB 对应区域属于正常的跨模态检测；
                  但框明显偏到没有对应物理目标的位置，就说明未配准或矩阵不准。
                </li>
              </ol>
            </div>
          </div>
        </section>

        <!-- 4. 运行与保留 -->
        <section class="step-card">
          <header class="step-head">
            <span class="step-badge">4</span>
            <div>
              <h3 class="step-title">记录保留策略</h3>
            </div>
          </header>

          <div class="retention-grid">
            <a-form-item label="检测记录保留" class="retention-item">
              <a-select v-model:value="form.record_retention_days" style="width: 100%">
                <a-select-option :value="7">7 天</a-select-option>
                <a-select-option :value="30">30 天（推荐）</a-select-option>
                <a-select-option :value="90">90 天</a-select-option>
                <a-select-option :value="180">180 天</a-select-option>
                <a-select-option :value="365">365 天</a-select-option>
              </a-select>
              <div class="field-hint">检测记录与目标事件（Enter/Leave）的保存时长</div>
            </a-form-item>
            <a-form-item v-if="form.task_type === 'stream'" label="录像保留" class="retention-item">
              <a-select v-model:value="form.video_retention_hours" style="width: 100%">
                <a-select-option :value="6">6 小时</a-select-option>
                <a-select-option :value="12">12 小时（推荐）</a-select-option>
                <a-select-option :value="24">24 小时</a-select-option>
                <a-select-option :value="72">72 小时</a-select-option>
              </a-select>
              <div class="field-hint">仅影响历史回放录像分片，不影响实时观看</div>
            </a-form-item>
          </div>
        </section>
      </a-form>
    </div>

    <div class="modal-footer">
      <div class="footer-actions">
        <a-button @click="$emit('close')">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="submit">创建任务</a-button>
      </div>
    </div>

    <DetectionConfig
      :task-id="''"
      v-if="showDetectionConfig"
      :model-id="form.model_id"
      :initial-categories="categories"
      :initial-global-threshold="globalThreshold"
      @close="showDetectionConfig = false"
      @success="handleDetectionConfigSuccess"
    />

    <!-- 多模型：每模型类别配置 -->
    <DetectionConfig
      :task-id="''"
      v-if="showPerModelConfig && configuringModelIndex >= 0"
      :model-id="selectedModels[configuringModelIndex]?.model_id || ''"
      :initial-categories="selectedModels[configuringModelIndex]?.categories || []"
      :initial-global-threshold="selectedModels[configuringModelIndex]?.global_threshold || 0.6"
      @close="showPerModelConfig = false"
      @success="handlePerModelConfigSuccess"
    />

    <!-- ONVIF：局域网设备扫描与取流地址 -->
    <a-modal v-model:open="onvifOpen" title="扫描 ONVIF 设备" :footer="null" width="560px">
      <a-spin :spinning="onvifFetching">
        <div v-if="!onvifDevices.length" class="onvif-empty">
          未发现设备。请确认摄像头与电脑在同一网段、已开启 ONVIF，并允许防火墙的局域网组播（UDP 3702）。
        </div>
        <div v-else class="onvif-list">
          <div
            v-for="d in onvifDevices"
            :key="d.xaddr"
            class="onvif-item"
            :class="{ active: onvifSelected?.xaddr === d.xaddr }"
            @click="onvifSelected = d"
          >
            <div class="onvif-name">{{ d.name || d.hardware || d.host }}</div>
            <div class="onvif-sub">{{ d.host }}:{{ d.port }} · {{ d.xaddr }}</div>
          </div>
        </div>
        <a-form layout="vertical" style="margin-top: 12px">
          <a-form-item label="设备用户名" style="margin-bottom: 8px">
            <a-input v-model:value="onvifUser" placeholder="通常为 admin" />
          </a-form-item>
          <a-form-item label="设备密码" style="margin-bottom: 0">
            <a-input-password v-model:value="onvifPass" placeholder="摄像头管理密码" />
          </a-form-item>
        </a-form>
        <div class="onvif-actions">
          <a-button @click="onvifOpen = false">取消</a-button>
          <a-button type="primary" :disabled="!onvifSelected" :loading="onvifFetching" @click="fetchOnvifUri">
            获取 RTSP 地址
          </a-button>
        </div>
      </a-spin>
    </a-modal>
  </a-modal>
</template>

<script setup lang="ts">
import { ref, reactive, onMounted, computed } from 'vue'
import { modelsApi, type DetectionModel } from '@/api/models'
import { onvifApi, type OnvifDevice } from '@/api/onvif'
import { useTaskStore } from '@/stores/task'
import { message } from 'ant-design-vue'
import { 
  SettingOutlined,
  ThunderboltOutlined,
} from '@ant-design/icons-vue'
import DetectionConfig from '@/components/DetectionConfig.vue'
import TaskSourceSection from '@/components/TaskSourceSection.vue'
import TaskModelConfigSection from '@/components/TaskModelConfigSection.vue'

const emit = defineEmits(['close', 'success'])
const taskStore = useTaskStore()
const formRef = ref()

const models = ref<DetectionModel[]>([])
const loadingModels = ref(false)
const submitting = ref(false)

const rgbFiles = ref<File[]>([])
const irFiles = ref<File[]>([])

const showDetectionConfig = ref(false)
const showRegistrationGuide = ref(false)
const showPerModelConfig = ref(false)
const configuringModelIndex = ref<number>(-1)
const categories = ref<Array<{ id: string; name: string; selected: boolean; threshold: number | null }>>([])
const globalThreshold = ref<number>(0.6)

// 多模型支持
interface SelectedModel {
  model_id: string
  weight: number
  input_types: string[]
  categories: Array<{ id: string; name: string; selected: boolean; threshold: number | null }>
  global_threshold: number
}
const selectedModels = ref<SelectedModel[]>([
  { model_id: '', weight: 1.0, input_types: [], categories: [], global_threshold: 0.6 }
])
const fusionConfig = reactive({ wbf_iou_threshold: 0.55 })

const hasIrModel = computed(() =>
  selectedModels.value.some(sm => sm.input_types.includes('ir'))
)
/**
 * 是否需要「双路源」（主路 RGB + 副路 IR）：
 * - 双光 RGBIR 模型（同时要 rgb 与 ir）必须两路；
 * - 同时选了 RGB 单光模型与 IR 单光模型也需要两路；
 * - 只选 yolo11ir 这类纯 IR 单光模型时，单路源本身就是热成像画面，不需要第二路。
 */
const needsDualSource = computed(() => {
  const models = selectedModels.value.filter(sm => sm.model_id)
  const dual = models.some(sm => sm.input_types.includes('rgb') && sm.input_types.includes('ir'))
  const rgbOnly = models.some(sm => sm.input_types.includes('rgb') && !sm.input_types.includes('ir'))
  const irOnly = models.some(sm => sm.input_types.includes('ir') && !sm.input_types.includes('rgb'))
  return dual || (rgbOnly && irOnly)
})
/** 纯 IR 单模态任务：只提供一个热成像源。 */
const irOnlySingleSource = computed(() =>
  !needsDualSource.value
  && selectedModels.value.some(sm => sm.input_types.includes('ir'))
  && !selectedModels.value.some(sm => sm.input_types.includes('rgb'))
)
const hasAnyModelSelected = computed(() =>
  selectedModels.value.some(sm => sm.model_id !== '')
)

/** 双光配准矩阵格式校验：与后端一致接受 8/9 个数字，并检查是否可逆。 */
const homographyCheck = computed<{ valid: boolean; message: string }>(() => {
  const raw = form.homography.trim()
  if (!raw) return { valid: true, message: '' }
  const parts = raw.split(/[,;\s]+/).filter(Boolean)
  const nums = parts.map(Number)
  if (nums.some((v) => !Number.isFinite(v))) {
    return { valid: false, message: '格式有误：只能填写数字，用逗号、分号或空格分隔' }
  }
  if (nums.length !== 8 && nums.length !== 9) {
    return { valid: false, message: `需要 8 或 9 个数字（当前 ${nums.length} 个）` }
  }
  const m = nums.length === 8 ? [...nums, 1] : [...nums]
  if (Math.abs(m[8]) < 1e-12) {
    return { valid: false, message: '格式有误：矩阵最后一项不能为 0' }
  }
  const n = m.map((v) => v / m[8])
  const det =
    n[0] * (n[4] * n[8] - n[5] * n[7]) -
    n[1] * (n[3] * n[8] - n[5] * n[6]) +
    n[2] * (n[3] * n[7] - n[4] * n[6])
  if (!Number.isFinite(det) || Math.abs(det) < 1e-10) {
    return { valid: false, message: '格式有误：矩阵不可逆（奇异），请检查数值' }
  }
  return {
    valid: true,
    message: `格式正确：已识别 ${nums.length} 个数字${nums.length === 8 ? '（最后一项默认为 1）' : ''}`,
  }
})

const selectedCategoriesCount = computed(() => {
  return categories.value.filter(c => c.selected).length
})

interface TaskForm {
  name: string
  task_type: 'image' | 'video' | 'stream'
  input_types: string[]
  model_id: string
  source_type: 'upload' | 'url' | 'rtsp'
  source_url: string
  source_url_ir: string
  /** 双光配准矩阵文本（IR→主路），留空表示不配准。 */
  homography: string
  description: string
  use_gpu: boolean
  record_retention_days: number
  video_retention_hours: number
}

const form = reactive<TaskForm>({
  name: '',
  task_type: 'image',
  input_types: [],
  model_id: '',
  source_type: 'upload',
  source_url: '',
  source_url_ir: '',
  homography: '',
  description: '',
  use_gpu: false,
  record_retention_days: 30,
  video_retention_hours: 12
})

const gpuAvailable = ref(false)
const gpuChecking = ref(false)
const gpuStatusMsg = ref('')

// ONVIF 设备扫描
const onvifOpen = ref(false)
const onvifScanning = ref(false)
const onvifFetching = ref(false)
const onvifDevices = ref<OnvifDevice[]>([])
const onvifSelected = ref<OnvifDevice | null>(null)
const onvifUser = ref('admin')
const onvifPass = ref('')

async function scanOnvif() {
  onvifScanning.value = true
  try {
    const res = await onvifApi.discover(3000)
    onvifDevices.value = res.devices || []
    onvifSelected.value = onvifDevices.value[0] || null
    onvifOpen.value = true
    if (!onvifDevices.value.length) {
      message.warning('未发现 ONVIF 设备，请确认摄像头与电脑在同一网段')
    } else {
      message.success(`发现 ${onvifDevices.value.length} 台 ONVIF 设备`)
    }
  } catch (e) {
    // 错误提示由 axios 拦截器统一展示
  } finally {
    onvifScanning.value = false
  }
}

async function fetchOnvifUri() {
  if (!onvifSelected.value) return
  onvifFetching.value = true
  try {
    const res = await onvifApi.streamUri({
      xaddr: onvifSelected.value.xaddr,
      username: onvifUser.value,
      password: onvifPass.value
    })
    form.source_url = res.rtsp_url
    const label = [res.device?.manufacturer, res.device?.model].filter(Boolean).join(' ')
    message.success(label ? `已填入 RTSP 地址（${label}）` : '已填入 RTSP 地址')
    onvifOpen.value = false
  } catch (e) {
    // 错误提示由 axios 拦截器统一展示
  } finally {
    onvifFetching.value = false
  }
}

const allowedSourceTypes = computed(() => {
  const types = { upload: true, url: true, rtsp: true }
  if (form.task_type === 'stream') {
    types.upload = false
    types.url = false
    types.rtsp = true
  } else if (form.task_type === 'image') {
    types.rtsp = false
  } else if (form.task_type === 'video') {
    types.rtsp = false
  }
  return types
})

const sourceUrlPlaceholder = computed(() => {
  if (form.task_type === 'stream') return 'rtsp://...'
  return 'http://... 或 https://...'
})

const rules = {
  name: [
    { required: true, message: '请输入任务名称', trigger: 'blur' },
    { min: 2, max: 50, message: '名称长度 2-50 个字符', trigger: 'blur' }
  ],
  task_type: [{ required: true, message: '请选择任务类型', trigger: 'change' }],
  input_types: [{ required: true, type: 'array', min: 1, message: '模型要求输入类型缺失', trigger: 'change' }],
  model_id: [{ required: true, message: '请选择模型', trigger: 'change' }],
  source_type: [{ required: true, message: '请选择数据来源', trigger: 'change' }],
  source_url: [
    { required: true, message: '请输入资源地址', trigger: 'blur' },
    {
      validator: (_rule: any, value: string) => {
        if (!value) return Promise.resolve()
        const url = value.trim().toLowerCase()
        if (form.task_type === 'stream') {
          if (!url.startsWith('rtsp://')) {
            return Promise.reject(new Error('实时视频流地址必须以 rtsp:// 开头'))
          }
        } else {
          if (url.startsWith('rtsp://')) {
            return Promise.reject(new Error('图片或视频任务不支持 RTSP 地址'))
          }
          if (!url.startsWith('http://') && !url.startsWith('https://')) {
            return Promise.reject(new Error('请输入有效的 HTTP/HTTPS 地址'))
          }
        }
        return Promise.resolve()
      },
      trigger: 'blur'
    }
  ],
  // 双光模型的 IR 地址必须真的填了可用的流地址：只填空格、写错协议都要拦住。
  source_url_ir: [
    {
      validator: (_rule: any, value: string) => {
        if (!needsDualSource.value || form.source_type === 'upload') return Promise.resolve()
        const raw = (value || '').trim()
        if (!raw) return Promise.reject(new Error('双光模型必须填写 IR 视频流地址'))
        const url = raw.toLowerCase()
        if (form.task_type === 'stream') {
          if (!url.startsWith('rtsp://')) {
            return Promise.reject(new Error('IR 地址必须以 rtsp:// 开头'))
          }
        } else if (!url.startsWith('http://') && !url.startsWith('https://')) {
          return Promise.reject(new Error('请输入有效的 HTTP/HTTPS 地址'))
        }
        if (/[\s；]/.test(raw)) {
          return Promise.reject(new Error('IR 地址不能包含空格或分号'))
        }
        return Promise.resolve()
      },
      trigger: 'blur'
    }
  ]
}

onMounted(async () => {
    loadingModels.value = true
    try {
        const res = await modelsApi.list({ limit: 100 })
        models.value = res.items
    } finally {
        loadingModels.value = false
    }
    await checkGpuStatus()
})

const filteredModels = computed(() => {
    return models.value
})

function handleTaskTypeChange() {
    form.model_id = ''
    form.source_url = ''
    form.source_url_ir = ''
    form.input_types = []
    rgbFiles.value = []
    irFiles.value = []
    selectedModels.value = [{ model_id: '', weight: 1.0, input_types: [], categories: [], global_threshold: 0.6 }]
    categories.value = []

    if (form.task_type === 'stream') {
        form.source_type = 'rtsp'
    } else if (form.source_type === 'rtsp') {
        form.source_type = 'upload'
    }
}

function selectTaskType(type: 'image' | 'video' | 'stream') {
    if (form.task_type === type) return
    form.task_type = type
    handleTaskTypeChange()
}

function handleSourceChange() {
    form.source_url = ''
    form.source_url_ir = ''
    rgbFiles.value = []
    irFiles.value = []
}

function handleModelChange(modelId: string) {
    const model = models.value.find(m => m.id === modelId)
    console.log('Model changed:', modelId, model?.input_types)
    if (model) {
        form.input_types = [...model.input_types]
        
        let classList: Array<{ id: string; name: string }> = []
        if (model.label_config && Object.values(model.label_config).length > 0) {
            classList = Object.entries(model.label_config).map(([id, name]) => ({ id, name }))
        } else if (model.class_names && model.class_names.length > 0) {
            classList = model.class_names.map((name: string, idx: number) => ({ id: String(idx), name }))
        }
        
        if (classList.length === 0) {
            classList = [{ id: 'default', name: '默认类别' }]
        }
        
        categories.value = classList.map(cat => ({
            id: cat.id,
            name: cat.name,
            selected: true,
            threshold: null
        }))
        
        // V1.4.6: Force standard default threshold to 0.60 for initial creation
        globalThreshold.value = 0.6
    }
}

function handleTypeChange() {
    // 移除原有的手动触发逻辑，改为由模型驱动
}

// ── 多模型函数 ──

function addModel() {
    selectedModels.value.push({
        model_id: '', weight: 1.0, input_types: [], categories: [], global_threshold: 0.6
    })
}

function removeModel(idx: number) {
    selectedModels.value.splice(idx, 1)
    syncInputTypes()
    // 回到单模型时，同步 form.model_id 和类别配置
    if (selectedModels.value.length === 1) {
        const sm = selectedModels.value[0]
        if (sm.model_id) {
            form.model_id = sm.model_id
            form.input_types = [...sm.input_types]
            categories.value = [...sm.categories]
            globalThreshold.value = sm.global_threshold
        }
    }
}

function isModelSelectedByOther(modelId: string, currentIdx: number): boolean {
    return selectedModels.value.some((sm, i) => i !== currentIdx && sm.model_id === modelId)
}

function openPerModelConfig(idx: number) {
    configuringModelIndex.value = idx
    showPerModelConfig.value = true
}

function handleMultiModelChange(idx: number, modelId: string) {
    const model = models.value.find(m => m.id === modelId)
    if (!model) return
    const sm = selectedModels.value[idx]
    sm.input_types = [...model.input_types]
    // 构建该模型的类别配置
    let classList: Array<{ id: string; name: string }> = []
    if (model.label_config && Object.values(model.label_config).length > 0) {
        classList = Object.entries(model.label_config).map(([id, name]) => ({ id, name: name as string }))
    } else if (model.class_names && model.class_names.length > 0) {
        classList = model.class_names.map((name: string, i: number) => ({ id: String(i), name }))
    }
    if (classList.length === 0) classList = [{ id: 'default', name: '默认类别' }]
    sm.categories = classList.map(cat => ({ ...cat, selected: true, threshold: null }))
    sm.global_threshold = 0.6
    // 同步到主 form（兼容单模型模式）
    syncInputTypes()
    if (selectedModels.value.length === 1) {
        form.model_id = modelId
        form.input_types = [...sm.input_types]
        categories.value = [...sm.categories]
        globalThreshold.value = sm.global_threshold
    }
}

function syncInputTypes() {
    const allTypes = new Set<string>()
    selectedModels.value.forEach(sm => sm.input_types.forEach(t => allTypes.add(t)))
    form.input_types = [...allTypes]
}

async function checkGpuStatus() {
  gpuChecking.value = true
  gpuStatusMsg.value = ''
  try {
    const res = await taskStore.checkGpuStatus()
    gpuAvailable.value = res.available
    if (res.available) {
      gpuStatusMsg.value = `GPU就绪: ${res.checks.device_name || '未知'}, 显存: ${res.checks.vram_mb || 0}MB`
    } else {
      gpuStatusMsg.value = `GPU不可用: ${res.reason || '环境不满足要求'}`
    }
  } catch (e: any) {
    gpuAvailable.value = false
    gpuStatusMsg.value = `GPU检测失败: ${e?.message || '未知错误'}`
  } finally {
    gpuChecking.value = false
  }
}

async function submit() {
    if (!formRef.value) return
    try {
        await formRef.value.validate()
    } catch(err) {
        return
    }

    if (form.source_type === 'upload') {
        if (form.input_types.includes('rgb') && rgbFiles.value.length === 0) {
            message.warning('请上传 RGB 文件')
            return
        }
        if (form.input_types.includes('ir') && irFiles.value.length === 0) {
            message.warning('请上传 IR 文件')
            return
        }
    } else if (needsDualSource.value && !form.source_url_ir.trim()) {
        message.warning('双光模型需要同时提供主路（RGB）与副路（IR）源地址')
        return
    }
    if (form.task_type === 'stream' && needsDualSource.value && form.homography.trim() && !homographyCheck.value.valid) {
        message.warning(`双光配准矩阵格式有误：${homographyCheck.value.message}`)
        return
    }

    const validModels = selectedModels.value.filter(sm => sm.model_id)
    if (validModels.length === 0) {
        message.warning('请至少选择一个检测模型')
        return
    }

    // 模型输入要求必须与任务输入类型严格一致：RGBIR 双光模型必须同时有 RGB + IR。
    const mismatched = validModels.find(sm => {
        const model = models.value.find(m => m.id === sm.model_id)
        if (!model) return false
        const hasRgb = model.input_types.includes('rgb')
        const hasIr = model.input_types.includes('ir')
        if (hasRgb && hasIr) {
            return !(form.input_types.includes('rgb') && form.input_types.includes('ir'))
        }
        if (hasIr && !hasRgb) return true
        return hasRgb && !form.input_types.includes('rgb')
    })
    if (mismatched) {
        message.warning('模型输入要求与任务输入类型不一致：RGBIR 双光模型必须同时提供 RGB 与 IR')
        return
    }

    const fd = new FormData()
    fd.append('name', form.name)
    fd.append('task_type', form.task_type)
    fd.append('input_types', JSON.stringify(form.input_types))
    fd.append('source_type', form.source_type)
    fd.append('description', form.description)
    fd.append('use_gpu', String(form.use_gpu))
    fd.append('record_retention_days', String(form.record_retention_days))
    if (form.task_type === 'stream') {
        fd.append('video_retention_hours', String(form.video_retention_hours))
    }

    if (validModels.length > 1) {
        // 多模型模式：发送 model_ids + fusion_config
        const modelIdsPayload = validModels.map(sm => {
            const enabledClasses = sm.categories.filter(c => c.selected).map(c => c.id)
            const perClassThresholds: Record<string, number> = {}
            sm.categories.forEach(cat => {
                if (cat.selected && cat.threshold !== null) {
                    perClassThresholds[cat.id] = cat.threshold
                }
            })
            return {
                model_id: sm.model_id,
                weight: sm.weight,
                enabled_classes: enabledClasses,
                per_class_thresholds: perClassThresholds,
            }
        })
        fd.append('model_ids', JSON.stringify(modelIdsPayload))
        fd.append('fusion_config', JSON.stringify(fusionConfig))
        // 向后兼容：第一个模型作为主 model_id
        fd.append('model_id', validModels[0].model_id)
        fd.append('threshold', String(validModels[0].global_threshold))
    } else {
        // 单模型模式：从 selectedModels 派生，避免 form.model_id 不同步
        const sm0 = validModels[0]
        fd.append('model_id', sm0.model_id)
        fd.append('threshold', String(sm0.global_threshold || globalThreshold.value))

        const smCategories = sm0.categories.length > 0 ? sm0.categories : categories.value
        const selectedCategoryIds = smCategories.filter(c => c.selected).map(c => c.id)
        if (selectedCategoryIds.length > 0) {
            fd.append('enabled_classes', JSON.stringify(selectedCategoryIds))
        }

        const categoryThresholds: Record<string, number> = {}
        smCategories.forEach(cat => {
            if (cat.selected && cat.threshold !== null) {
                categoryThresholds[cat.id] = cat.threshold
            }
        })
        if (Object.keys(categoryThresholds).length > 0) {
            fd.append('category_thresholds', JSON.stringify(categoryThresholds))
        }
    }

    if (form.source_type === 'upload') {
        rgbFiles.value.forEach(f => fd.append('rgb_files', f))
        irFiles.value.forEach(f => fd.append('ir_files', f))
    } else {
        // 有 IR 模型时，用分号拼接 RGB 和 IR 源地址（两侧都 trim，避免空格混进 URL）
        const rgbUrl = form.source_url.trim()
        const irUrl = form.source_url_ir.trim()
        const url = needsDualSource.value && irUrl ? `${rgbUrl};${irUrl}` : rgbUrl
        fd.append('source_url', url)
        if (form.task_type === 'stream' && needsDualSource.value && form.homography.trim()) {
            fd.append('homography', form.homography.trim())
        }
    }

    submitting.value = true
    try {
        await taskStore.createTask(fd)
        message.success('任务创建成功')
        emit('success')
    } catch(e: any) {
        message.error('任务创建失败: ' + (e?.message || e?.detail || '未知错误'))
    } finally {
        submitting.value = false
    }
}

function handleDetectionConfigSuccess(config: any) {
    if (config.categories) {
        categories.value = config.categories
    }
    if (config.globalThreshold !== undefined) {
        globalThreshold.value = config.globalThreshold
    }
    showDetectionConfig.value = false
}

function handlePerModelConfigSuccess(config: any) {
    const idx = configuringModelIndex.value
    if (idx < 0 || idx >= selectedModels.value.length) return
    const sm = selectedModels.value[idx]
    if (config.categories) {
        sm.categories = config.categories
    }
    if (config.globalThreshold !== undefined) {
        sm.global_threshold = config.globalThreshold
    }
    showPerModelConfig.value = false
}
</script>

<style scoped>
/* 弹窗标题：主标题 + 操作引导副标题 */
.modal-title-wrap {
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding-right: 24px;
}

.modal-title {
  font-size: 17px;
  font-weight: 700;
  color: var(--text-primary, #1e293b);
  letter-spacing: 0.2px;
}

.modal-subtitle {
  font-size: 12px;
  font-weight: 400;
  color: var(--text-muted, #94a3b8);
}

.task-create-form {
  max-height: 70vh;
  overflow-y: auto;
  padding: 6px 10px 8px 2px;
}

/* 各步骤卡片是 a-form 的子项：把间距放在 form 上，卡片之间才会真正留白。 */
.task-form {
  display: flex;
  flex-direction: column;
  gap: 22px;
}

.task-form > * {
  flex-shrink: 0;
}

.steps-row {
  display: flex;
  flex-direction: column;
}

.step-card {
  padding: 20px 22px 18px;
  background: var(--bg-card, #fff);
  border: 1px solid var(--border-color, #e2e8f0);
  border-radius: 14px;
  box-shadow: 0 1px 3px rgba(15, 23, 42, 0.04);
}

.step-head {
  display: flex;
  align-items: center;
  gap: 10px;
  margin-bottom: 16px;
}

.step-badge {
  flex-shrink: 0;
  width: 26px;
  height: 26px;
  border-radius: 50%;
  background: linear-gradient(135deg, #4a90d9, #3a7bc8);
  color: #fff;
  font-size: 13px;
  font-weight: 700;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  margin-top: 1px;
  box-shadow: 0 2px 6px rgba(74, 144, 217, 0.35);
}

.step-title {
  margin: 0;
  font-size: 15px;
  font-weight: 600;
  color: var(--text-primary, #1e293b);
  line-height: 26px;
}

.step-desc {
  margin: 1px 0 0;
  font-size: 12px;
  color: var(--text-muted, #94a3b8);
  line-height: 1.5;
}

/* 任务类型卡片 */
.type-grid {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 12px;
  margin-bottom: 18px;
}

@media (max-width: 760px) {
  .type-grid { grid-template-columns: 1fr; }
}

.type-card {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 4px;
  padding: 12px 14px;
  text-align: left;
  background: var(--bg-secondary, #f8fafc);
  border: 1.5px solid var(--border-color, #e2e8f0);
  border-radius: 10px;
  cursor: pointer;
  transition: border-color 0.15s, box-shadow 0.15s, background 0.15s;
  font-family: inherit;
}

.type-card:hover {
  border-color: #9ec5ea;
  background: #f3f8fd;
}

.type-card.active {
  border-color: var(--primary-blue, #4a90d9);
  background: rgba(74, 144, 217, 0.08);
  box-shadow: 0 0 0 3px rgba(74, 144, 217, 0.12);
}

.type-icon {
  font-size: 18px;
  line-height: 1;
}

.type-name {
  font-size: 14px;
  font-weight: 600;
  color: var(--text-primary, #1e293b);
}

.type-desc {
  font-size: 12px;
  line-height: 1.5;
  color: var(--text-secondary, #64748b);
}

.registration-box {
  margin-top: 14px;
  padding: 14px 16px;
  background: rgba(74, 144, 217, 0.05);
  border: 1px dashed rgba(74, 144, 217, 0.45);
  border-radius: 10px;
}

.registration-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}

.registration-title-wrap {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.registration-title {
  font-size: 13px;
  font-weight: 600;
  color: var(--text-primary, #1e293b);
}

.registration-desc {
  margin: 6px 0 10px;
  font-size: 12px;
  line-height: 1.65;
  color: var(--text-secondary, #64748b);
}

.registration-desc strong {
  color: var(--text-primary, #1e293b);
  font-weight: 600;
}

.registration-status {
  margin-top: 5px;
  font-size: 12px;
  line-height: 1.5;
}

.registration-status.ok {
  color: #389e0d;
}

.registration-status.error {
  color: #cf1322;
}

.registration-guide {
  margin-top: 10px;
  padding: 12px 14px;
  background: var(--bg-card, #fff);
  border: 1px solid rgba(74, 144, 217, 0.22);
  border-radius: 8px;
}

.guide-title {
  font-size: 12px;
  font-weight: 600;
  color: var(--text-primary, #1e293b);
  margin-bottom: 6px;
}

.guide-steps {
  margin: 0;
  padding-left: 18px;
  display: flex;
  flex-direction: column;
  gap: 8px;
  font-size: 12px;
  line-height: 1.7;
  color: var(--text-secondary, #64748b);
}

.guide-steps strong {
  color: var(--text-primary, #1e293b);
  font-weight: 600;
}

.guide-steps code {
  padding: 1px 4px;
  border-radius: 3px;
  background: var(--bg-secondary, #f1f5f9);
  color: var(--text-primary, #1e293b);
  font-family: var(--font-mono, 'SF Mono', Consolas, monospace);
  font-size: 11px;
}

.type-card.active .type-name {
  color: var(--primary-blue, #4a90d9);
}

.first-field {
  margin-bottom: 12px;
}

.desc-item {
  margin-bottom: 0;
}

.field-hint {
  margin-top: 2px;
  font-size: 12px;
  line-height: 1.5;
  color: var(--text-muted, #94a3b8);
}

/* 阈值配置条 */
.threshold-card {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-top: 12px;
  padding: 10px 14px;
  background: var(--bg-secondary, #f8fafc);
  border: 1px solid var(--border-color, #e2e8f0);
  border-radius: 8px;
}

.threshold-info {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}

.threshold-title {
  font-size: 13px;
  font-weight: 600;
  color: var(--text-primary, #1e293b);
}

.threshold-summary {
  font-size: 12px;
  color: var(--text-secondary, #64748b);
}

/* 推理设备 */
.device-card {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 10px;
  margin-top: 10px;
  padding: 10px 14px;
  background: var(--bg-secondary, #f8fafc);
  border: 1px solid var(--border-color, #e2e8f0);
  border-radius: 8px;
}

.device-label {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 13px;
  font-weight: 600;
  color: var(--text-primary, #1e293b);
}

.gpu-status-msg {
  flex-basis: 100%;
  font-size: 12px;
  line-height: 1.5;
  padding: 4px 8px;
  border-radius: 4px;
}

.gpu-status-msg.gpu-ok {
  background: rgba(82, 196, 26, 0.1);
  color: #389e0d;
}

.gpu-status-msg.gpu-fail {
  background: rgba(255, 77, 79, 0.1);
  color: #cf1322;
}

/* 保留策略 */
.retention-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 0 16px;
}

@media (max-width: 640px) {
  .retention-grid { grid-template-columns: 1fr; }
}

.retention-item {
  margin-bottom: 4px;
}

:deep(.ant-form-item) {
  margin-bottom: 12px;
}

:deep(.ant-form-item-label > label) {
  font-weight: 500;
  font-size: 13px;
  color: var(--text-primary, #1e293b);
}

:deep(.ant-radio-group-solid .ant-radio-button-wrapper-checked) {
  background: var(--primary-blue, #4a90d9);
  border-color: var(--primary-blue, #4a90d9);
  color: #fff;
}

/* 底部操作栏 */
.modal-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  flex-wrap: wrap;
  margin-top: 14px;
  padding-top: 14px;
  border-top: 1px solid var(--border-color, #e2e8f0);
}

.footer-hint {
  font-size: 12px;
  color: var(--text-muted, #94a3b8);
}

.footer-actions {
  display: flex;
  gap: 10px;
  margin-left: auto;
}

/* ONVIF 弹窗 */
.onvif-list {
  max-height: 260px;
  overflow-y: auto;
  border: 1px solid var(--border-color, rgba(0, 0, 0, 0.08));
  border-radius: 6px;
}

.onvif-item {
  padding: 10px 12px;
  cursor: pointer;
  border-bottom: 1px solid var(--border-color, rgba(0, 0, 0, 0.06));
}

.onvif-item:last-child {
  border-bottom: none;
}

.onvif-item.active {
  background: rgba(22, 119, 255, 0.08);
}

.onvif-name {
  font-weight: 500;
  font-size: 13px;
}

.onvif-sub {
  margin-top: 2px;
  font-size: 12px;
  color: var(--text-muted);
  word-break: break-all;
}

.onvif-empty {
  padding: 12px;
  font-size: 13px;
  color: var(--text-muted);
  background: rgba(0, 0, 0, 0.03);
  border-radius: 6px;
}

.onvif-actions {
  margin-top: 16px;
  text-align: right;
  display: flex;
  gap: 8px;
  justify-content: flex-end;
}
</style>
