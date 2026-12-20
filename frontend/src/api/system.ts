import request from './request'

/** 运行形态信息，与 `fg-server::routes::system::info` 一致。 */
export interface SystemInfo {
  profile: string
  mode: string
  dispatch_mode: string
  portable: boolean
  /** 是否启用远程 Worker 调度（仅平台版且显式开启分发模式时为 true）。 */
  worker_scheduling: boolean
  registration_enabled: boolean
  version: string
}

export const systemApi = {
  info: (): Promise<SystemInfo> => request.get('/system/info'),
  /** 显式退出后台服务（停任务、关 MediaMTX、释放端口）。 */
  shutdown: (): Promise<{ ok: boolean; message: string }> => request.post('/system/shutdown'),
}
