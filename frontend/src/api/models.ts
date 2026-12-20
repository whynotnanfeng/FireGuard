import request from './request'

export interface DetectionModel {
  id: string
  name: string
  format: string
  input_types: string[]
  description: string
  status: string
  label_config?: Record<string, string>
  default_threshold?: number
  class_names?: string[]
  created_at: string
}

export interface ModelListRes {
  total: number
  items: DetectionModel[]
}

export interface ModelUpdatePayload {
  name?: string
  description?: string
  input_types?: string[]
  label_config?: Record<string, string> | null
  default_threshold?: number
}

export const modelsApi = {
  list: (params?: { skip?: number; limit?: number }): Promise<ModelListRes> =>
    request.get('/models', { params }),

  get: (id: string): Promise<DetectionModel> =>
    request.get(`/models/${id}`),

  create: (formData: FormData): Promise<DetectionModel> =>
    request.post('/models', formData, {
      headers: { 'Content-Type': 'multipart/form-data' },
      // 大模型解析 + 并发推理时可能较慢；由调用方做幂等重试与错误提示。
      timeout: 300000,
      skipErrorToast: true,
    } as Record<string, unknown>),

  analyze: (formData: FormData): Promise<{ label_config: Record<string, string>, class_names: string[], default_threshold: number }> =>
    request.post('/models/analyze', formData, {
      headers: { 'Content-Type': 'multipart/form-data' },
      timeout: 300000,
    } as Record<string, unknown>),

  update: (id: string, data: ModelUpdatePayload): Promise<DetectionModel> =>
    request.put(`/models/${id}`, data),

  delete: (id: string): Promise<{ message: string }> =>
    request.delete(`/models/${id}`),
}
