<template>
  <div class="data-source-section">

    <div v-if="!hasAnyModelSelected" class="model-not-selected-placeholder">
      <div class="placeholder-content">
        <InfoCircleOutlined class="icon" />
        <span>请先选择模型，系统将根据模型要求自动开放上传区域</span>
      </div>
    </div>

    <div v-else class="data-source-content fade-in">
      <a-form-item name="source_type" class="source-type-item">
        <a-radio-group v-model:value="form.source_type" button-style="solid" @change="emit('source-change')">
          <a-radio-button value="upload" :disabled="!allowedSourceTypes.upload">
            <UploadOutlined /> 文件上传
          </a-radio-button>
          <a-radio-button value="url" :disabled="!allowedSourceTypes.url">
            <LinkOutlined /> URL链接
          </a-radio-button>
          <a-radio-button value="rtsp" :disabled="!allowedSourceTypes.rtsp">
            <VideoCameraOutlined /> RTSP流
          </a-radio-button>
        </a-radio-group>
      </a-form-item>

      <template v-if="form.source_type === 'upload'">
        <div class="upload-grid">
          <div class="upload-row" v-if="form.input_types.includes('rgb')">
            <div class="upload-label">
              <span class="required-mark">*</span> RGB 文件
            </div>
            <div class="upload-zone" @click="triggerUpload('rgb')">
              <CloudUploadOutlined class="icon" />
              <div class="text">点击上传 RGB {{ form.task_type === 'image' ? '图片' : '视频' }}</div>
              <div class="files" v-if="rgb.length">
                <CheckCircleOutlined /> {{ rgb.length }} 个文件已选择
              </div>
            </div>
            <input type="file" multiple ref="rgbInput" style="display:none" @change="onFileChange($event, 'rgb')" />
          </div>

          <div class="upload-row" v-if="form.input_types.includes('ir')">
            <div class="upload-label">
              <span class="required-mark">*</span> IR 文件
            </div>
            <div class="upload-zone" @click="triggerUpload('ir')">
              <CloudUploadOutlined class="icon" />
              <div class="text">点击上传 IR {{ form.task_type === 'image' ? '图片' : '视频' }}</div>
              <div class="files" v-if="ir.length">
                <CheckCircleOutlined /> {{ ir.length }} 个文件已选择
              </div>
            </div>
            <input type="file" multiple ref="irInput" style="display:none" @change="onFileChange($event, 'ir')" />
          </div>
        </div>
      </template>

      <a-form-item
        v-else
        :label="needsDualSource ? '主路（RGB 可见光）地址' : (irOnlySource ? 'IR（热成像）视频源地址' : '视频源地址')"
        name="source_url"
      >
        <a-input
          v-model:value="form.source_url"
          :placeholder="needsDualSource
            ? 'RGB 可见光视频流地址（检测框统一以主路画面坐标为基准）'
            : (irOnlySource ? 'IR 热成像视频流地址（纯 IR 单光模型）' : sourceUrlPlaceholder)"
        >
          <template #prefix>
            <LinkOutlined style="color: var(--text-muted)" />
          </template>
        </a-input>
      </a-form-item>
      <div v-if="form.source_type === 'rtsp'" class="onvif-scan-row">
        <a-button size="small" :loading="onvifScanning" @click="emit('scan-onvif')">
          <WifiOutlined /> 扫描局域网 ONVIF 设备
        </a-button>
        <span class="onvif-scan-hint">支持海康/大华/宇视等标准 ONVIF 摄像头</span>
      </div>
      <a-form-item
        v-if="form.source_type !== 'upload' && needsDualSource"
        label="副路（IR 热成像）地址"
        name="source_url_ir"
        required
      >
        <a-input v-model:value="form.source_url_ir" placeholder="IR 热成像视频流地址（双光模型必填，需与主路同轴同视场）">
          <template #prefix>
            <LinkOutlined style="color: var(--text-muted)" />
          </template>
        </a-input>
        <div class="ir-registration-hint">
          <template v-if="form.task_type === 'stream'">
            双光检测要求两路画面同轴、同视场且分辨率比例一致。若两枚镜头或两个摄像头存在视差/画面错位，请在下方填写「双光空间配准」矩阵，否则热成像检出的框会错位显示在 RGB 画面上。
          </template>
          <template v-else>
            图片/视频任务按两路同轴同视场处理，不支持运行时空间配准；若素材存在明显错位，请先裁剪/对齐两路画面，或改用实时视频流并配置配准矩阵。
          </template>
        </div>
      </a-form-item>
    </div>
  </div>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue'
import { message } from 'ant-design-vue'
import {
  CheckCircleOutlined,
  CloudUploadOutlined,
  InfoCircleOutlined,
  LinkOutlined,
  UploadOutlined,
  VideoCameraOutlined,
  WifiOutlined,
} from '@ant-design/icons-vue'

interface SourceForm {
  task_type: string
  input_types: string[]
  source_type: string
  source_url: string
  source_url_ir: string
}

interface SourceTypes {
  upload: boolean
  url: boolean
  rtsp: boolean
}

const props = withDefaults(defineProps<{
  form: SourceForm
  hasAnyModelSelected: boolean
  hasIrModel: boolean
  /** 是否需要主路 + 副路两路源（双光模型，或 RGB/IR 单光模型混用）。 */
  needsDualSource?: boolean
  /** 纯 IR 单模态：只需要一路热成像源。 */
  irOnlySource?: boolean
  allowedSourceTypes: SourceTypes
  sourceUrlPlaceholder: string
  onvifScanning: boolean
  rgbFiles: File[]
  irFiles: File[]
}>(), { needsDualSource: false, irOnlySource: false })

const emit = defineEmits<{
  'update:rgbFiles': [files: File[]]
  'update:irFiles': [files: File[]]
  'source-change': []
  'scan-onvif': []
}>()

const rgbInput = ref<HTMLInputElement>()
const irInput = ref<HTMLInputElement>()

const rgb = computed({
  get: () => props.rgbFiles,
  set: (files: File[]) => emit('update:rgbFiles', files),
})
const ir = computed({
  get: () => props.irFiles,
  set: (files: File[]) => emit('update:irFiles', files),
})

function triggerUpload(type: 'rgb' | 'ir') {
  if (type === 'rgb') rgbInput.value?.click()
  else irInput.value?.click()
}

function onFileChange(e: Event, type: 'rgb' | 'ir') {
  const target = e.target as HTMLInputElement
  if (!target.files) return
  const files = Array.from(target.files)
  const maxFileSize = 20 * 1024 * 1024 * 1024 // 20GB
  for (const file of files) {
    if (file.size > maxFileSize) {
      message.error(
        `文件 "${file.name}" 大小 ${(file.size / 1024 / 1024).toFixed(1)}MB 已超出 20GB 系统最大文件大小限制！`
      )
      target.value = ''
      return
    }
  }
  if (type === 'rgb') rgb.value = files
  else ir.value = files
}
</script>

<style scoped>
.data-source-section {
  display: flex;
  flex-direction: column;
}

.ir-registration-hint {
  margin-top: 4px;
  font-size: 12px;
  line-height: 1.5;
  color: var(--text-muted, #94a3b8);
}

.source-type-item {
  margin-bottom: 16px;
}

.upload-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 16px;
}

@media (max-width: 760px) {
  .upload-grid { grid-template-columns: 1fr; }
}

.upload-row {
  margin-bottom: 16px;
}

.upload-label {
  font-size: 14px;
  color: var(--text-primary);
  margin-bottom: 8px;
  font-weight: 500;
}

.required-mark {
  color: #ff4d4f;
  margin-right: 4px;
}

.upload-zone {
  width: 100%;
  border: 1px dashed var(--border-color, #cbd5e1);
  border-radius: 10px;
  padding: 20px 16px;
  text-align: center;
  cursor: pointer;
  transition: all 0.2s;
  background: var(--bg-secondary, #f8fafc);
}

.upload-zone:hover {
  border-color: var(--primary-blue, #4a90d9);
  background: rgba(74, 144, 217, 0.06);
}

.upload-zone .icon {
  font-size: 28px;
  color: var(--text-muted);
  margin-bottom: 8px;
}

.upload-zone .text {
  color: var(--text-secondary);
  font-size: 13px;
}

.files {
  margin-top: 8px;
  color: var(--success-green);
  font-weight: 600;
  font-size: 13px;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
}

.model-not-selected-placeholder {
  padding: 32px;
  text-align: center;
  background: var(--bg-secondary);
  border: 1px dashed var(--border-color);
  border-radius: 8px;
  color: var(--text-muted);
}

.placeholder-content {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 8px;
}

.placeholder-content .icon {
  font-size: 24px;
}

.onvif-scan-row {
  display: flex;
  align-items: center;
  gap: 10px;
  margin: -8px 0 16px;
}

.onvif-scan-hint {
  font-size: 12px;
  color: var(--text-muted);
}
</style>
