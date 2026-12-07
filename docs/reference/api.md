# API 文档 (FireGuard v3.0.0)

> 接口由 Rust 核心（`rust/crates/fg-server`）提供。默认地址 `http://localhost:8000`，
> 前端静态资源与 API 同端口。成功响应直接返回业务 JSON（不包 `data` 层），
> 失败统一返回 `{"detail": "..."}`。

## 基础信息

- **Base URL**: `http://localhost:8000/api`
- **认证**: `Authorization: Bearer {access_token}`
- **媒体鉴权**: `/storage`、`/results` 接受 HttpOnly Cookie `fg_token` 或 `?token={jwt}`，
  并校验任务属主（非属主 403）。
- **时间格式**: 带 `+08:00` 的 ISO8601。
- **错误码**: 401 未认证、403 无权限、404 不存在、409 状态冲突、422 参数校验失败。

## 1. 认证

| 方法 | 路径 | 说明 |
|------|------|------|
| POST | `/api/auth/register` | `{"username":"...","password":"..."}`，密码 ≥ 6 位 |
| POST | `/api/auth/login` | 返回 `access_token`，同时下发 Cookie `fg_token` |
| GET | `/api/auth/me` | 当前用户 |
| POST | `/api/auth/ws-ticket` | 返回 `{"ticket":"..."}`，短 TTL，仅用于 WebSocket |

## 2. 模型

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/models?skip=0&limit=20` | 返回 `{"total":N,"items":[...]}` |
| POST | `/api/models` | multipart：`name`、`file`(.onnx)、`input_types`(JSON)、`description`、`label_config` |
| POST | `/api/models/analyze` | multipart 上传 ONNX，解析类别元数据（不入库） |
| GET | `/api/models/{id}` | 模型详情 |
| PUT | `/api/models/{id}` | 更新名称/描述/标签映射等 |
| DELETE | `/api/models/{id}` | 删除；被任务引用时返回 409 |

模型对象关键字段：`id`、`name`、`input_types`、`label_config`、`class_names`、
`default_threshold`、`created_at`。

`/api/models/analyze` 响应：

```json
{ "label_config": { "0": "fire", "1": "smoke" }, "class_names": ["fire", "smoke"], "default_threshold": 0.25 }
```

## 3. 任务

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/tasks` | 列表；支持 `skip`、`limit`、`status`、`search`、`task_type`、`model_id`、`description`、`date_from`、`date_to` |
| POST | `/api/tasks` | 创建（multipart，见下） |
| GET | `/api/tasks/{id}` | 任务详情 |
| PUT | `/api/tasks/{id}` | 仅 `pending` 可改名称/描述 |
| DELETE | `/api/tasks/{id}` | 级联删除记录、事件、HLS 与结果目录 |
| POST | `/api/tasks/{id}/execute` | 开始执行 |
| POST | `/api/tasks/{id}/stop` | 停止；`/pause` 为兼容别名，行为相同 |
| GET | `/api/tasks/{id}/snapshot` | 监控首屏快照（任务状态 + 最近检测） |
| PUT | `/api/tasks/{id}/detection-config` | 仅 `pending` 可更新检测配置 |
| GET | `/api/tasks/gpu/status` | GPU 探测 |

### 创建任务（multipart/form-data）

| 字段 | 必填 | 说明 |
|------|------|------|
| `name` | 是 | 任务名称 |
| `task_type` | 是 | `image` / `video` / `stream` |
| `input_types` | 是 | JSON 数组，如 `["rgb"]`、`["rgb","ir"]` |
| `model_id` | 二选一 | 单模型 ID |
| `model_ids` | 二选一 | JSON 数组：`[{"model_id":"...","weight":1.0,"enabled_classes":["0"],"per_class_thresholds":{"0":0.7}}]` |
| `source_type` | 是 | `upload` / `url` / `rtsp` |
| `source_url` | 条件 | `url`/`rtsp` 必填 |
| `description` | 否 | 描述 |
| `use_gpu` | 否 | 兼容字段；运行时按 GPU 可用性自动选择 |
| `threshold` | 否 | 全局阈值 |
| `category_thresholds` | 否 | JSON：`{"0":0.7}` |
| `fusion_config` | 否 | JSON：`{"wbf_iou_threshold":0.55}` |
| `video_retention_hours` | 否 | 任务级 HLS 保留窗口（默认 12） |
| `record_retention_days` | 否 | 任务级记录保留天数（默认 30） |
| `rgb_files` / `ir_files` | 条件 | `upload` 时的文件（分块落盘，单文件 ≤ 4GB） |

列表响应：

```json
{
  "total": 1,
  "items": [{
    "id": "uuid", "name": "正门监控", "task_type": "stream", "status": "running",
    "input_types": ["rgb"], "model_name": "fire-v1",
    "task_models": [{ "model_id": "m1", "model_name": "fire-v1", "weight": 1.0,
                      "per_class_thresholds": {}, "enabled_classes": ["0"], "order_index": 0 }],
    "source_type": "rtsp", "source_path": "rtsp://...", "progress": 0,
    "detection_config": { "global_threshold": 0.6, "fusion_profile_version": 3 },
    "has_history": true, "cumulative_running_seconds": 3600.0,
    "created_at": "2026-11-16T10:00:00+08:00", "updated_at": "2026-11-16T10:10:00+08:00"
  }]
}
```

快照响应包含 `task`、`hls_ready`、`recent_detections`、`session_map` 等字段，
前端据此决定是否可播放以及从哪个分片开始。

## 4. 检测数据

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/tasks/{id}/detections?start_time=&end_time=` | 时间区间内的检测框，按 `timestamp_ms` 分组 |
| GET | `/api/tasks/{id}/detection-records?skip=&limit=&order=&start_time=&end_time=` | 分页记录（`limit` ≤ 5000） |
| GET | `/api/tasks/{id}/detection-events?skip=&limit=&event_type=&class_name=&order=&at_time=` | 目标事件（`limit` ≤ 2000）；`at_time` 为历史回放时刻（Unix 毫秒），给出时按该时刻还原目标状态 |
| GET | `/api/tasks/{id}/detection-events/summary?at_time=` | 目标统计；`at_time` 语义同上，活跃数只算该时刻尚未离开的目标 |
| GET | `/api/tasks/{id}/videos` | 历史视频摘要；`include_segments=true` 或传时间窗口/分页时附分片 |
| GET | `/api/tasks/{id}/vod-stream?channel=rgb&end_time=` | 指定时刻的 HLS 快照播放列表 |
| POST | `/api/tasks/{id}/playback-log` | 前端回放诊断日志 |
| GET | `/api/tasks/{id}/download` | 结果 ZIP |
| GET | `/api/tasks/{id}/result` | 图片/视频结果文件列表与检测数据；流任务返回 `websocket_url` |

`/result`（图片/视频）：

```json
{
  "type": "image",
  "url": "/results/{user_id}/{task_id}/annotated_x.jpg",
  "urls": ["/results/{user_id}/{task_id}/annotated_x.jpg"],
  "ir_urls": [],
  "filenames": ["annotated_x.jpg"],
  "ir_filenames": [],
  "detections": [{ "class_name": "fire", "confidence": 0.95, "box": [10,20,80,60] }]
}
```

`/result`（流任务，仅在 `running` 时）：

```json
{ "type": "stream", "websocket_url": "ws://localhost:8000/ws/stream/{task_id}" }
```

WebSocket 地址不含票据，前端需先调用 `/api/auth/ws-ticket` 再拼接 `?ticket=`。

`/detection-events/summary`：

```json
{
  "total_targets": 12,
  "active_targets": 1,
  "completed_targets": 11,
  "class_stats": { "fire": { "count": 12, "avg_duration_ms": 4200.0, "avg_confidence": 0.82 } }
}
```

## 5. 系统

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/health` | `{"status":"ok","service":"Fire Detection API"}` |
| GET | `/api/health/pixel` | 1×1 PNG，用于前端探测 |
| POST | `/api/heartbeat` | 前端心跳；`leaving=1` 表示页面卸载 |
| GET | `/api/startup/status` | 启动阶段、运行时长、MediaMTX 是否就绪 |
| GET | `/api/tasks/gpu/status` | `available`/`checks`/`reason`，检测 DirectML/CUDA 运行时与显存 |
| POST | `/api/onvif/discover` | WS-Discovery 扫描 ONVIF 设备 |
| POST | `/api/onvif/stream-uri` | SOAP 获取设备 RTSP 地址 |
| POST | `/api/webrtc?stream=` | 代理浏览器 SDP offer 到 MediaMTX |
| POST | `/api/logs/batch` | 前端批量日志 |
| POST | `/api/logs/diag` | 前端诊断日志 |

## 6. 实时消息 (WebSocket)

```javascript
const { ticket } = await fetch('/api/auth/ws-ticket', {
  method: 'POST', headers: { Authorization: `Bearer ${token}` },
}).then(r => r.json())
const ws = new WebSocket(`ws://${location.host}/ws/stream/${taskId}?ticket=${ticket}`)
```

| 路径 | 用途 |
|------|------|
| `WS /ws/notifications?ticket=` | 全局任务状态通知 |
| `WS /ws/stream/{task_id}?ticket=` | 单任务检测流（校验任务属主） |

连接建立后先收到：

1. `snapshot`：最近 50 条检测记录；
2. `running`：任务已在运行时的 `hls_url`、累计运行时长与会话开始时间（页面晚打开时补发）。

实时消息类型：

| type | 说明 |
|------|------|
| `detection` | 实时框批次；无目标时也推送空 `boxes` |
| `record_event` | 按 `DETECTION_RECORD_FPS` 抽样的记录 |
| `track_event` | 目标进入/离开事件 |
| `status` | 任务状态变化 |

```json
{
  "type": "detection",
  "batch": [{
    "timestamp": 12.34, "timestamp_ms": 1715673600000, "wall_clock": 1715673678.9,
    "boxes": [{ "x": 10, "y": 20, "w": 80, "h": 60, "conf": 0.91, "label": "fire", "track_id": 3 }],
    "is_history": false
  }]
}
```

客户端可发送文本 `ping`，服务端回复 `pong`。

## 7. 媒体资源

| 路径 | 说明 |
|------|------|
| `/storage/{task_id}/stream_annotated.m3u8` | 标注 HLS 播放列表（分片同目录） |
| `/storage/{task_id}/stream_rgb.m3u8` | 原始通道（`RECORD_RAW_HLS=true` 时） |
| `/results/{user_id}/{task_id}/...` | 图片/视频结果与标注文件 |

HLS 响应禁用缓存并带正确 MIME；播放列表含 `PROGRAM-DATE-TIME`，前端按 `media_pts_ms` 对齐。

## 8. 模拟器

模拟器（`simulator/`）是独立项目，自带端口 `8001` 与 API，详见
[simulator.md](./simulator.md)，不属于本 API 路径。
