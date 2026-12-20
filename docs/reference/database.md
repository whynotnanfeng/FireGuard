# 数据库设计文档

> **v3.0.0 起数据库由 Rust `fg-store`（sqlx + SQLite/WAL）读写**，所有 SQL 收敛在
> `rust/crates/fg-store/src/repo.rs` 的仓储中（`TaskRepository`、`ModelRepository`、
> `UserRepository`、`RecordRepository`），`fg-app`/`fg-server` 不再直接拼 SQL。
> 本文档下方基于 SQLModel 的描述对应 `backend/` 参考实现，表结构与字段保持兼容：
> 安装版数据库位于 `%ProgramData%\FireGuard\data\fire_detection.db`，
> 便携版位于程序目录 `data\fire_detection.db`。

系统采用 **SQLModel** (基于 SQLAlchemy 与 Pydantic) 进行模型定义（Python 参考实现）。
- **开发存储**: 路径位于 `backend/data/fire_detection.db`。
- **测试隔离**: 自动化测试使用独立数据库 `backend/test.db`，确保研发数据不受干扰。

## 实体 ER 关系

```mermaid
erDiagram
    USER ||--o{ DETECTION_MODEL : "拥有"
    USER ||--o{ TASK : "创建"
    DETECTION_MODEL ||--o{ TASK : "被引用"
    TASK ||--o{ RESULT : "产生"
    TASK ||--o{ TASK_MODEL : "包含多个模型"
    TASK_MODEL }o--|| DETECTION_MODEL : "引用"
    TASK ||--o{ DETECTION_RECORD : "产生"
    TASK ||--o{ DETECTION_EVENT : "产生"

    USER {
        string id PK
        string username
        string password
        datetime created_at
    }

    DETECTION_MODEL {
        string id PK
        string user_id FK
        string name
        string format "pt / onnx"
        string input_types "JSON string"
        string file_path
        string description
        string status
        string label_config "JSON string (标签映射)"
        string class_names "JSON string (类别名列表)"
        float default_threshold "默认阈值"
        datetime created_at
    }

    TASK {
        string id PK
        string user_id FK
        string model_id FK
        string name
        string task_type "image/video/stream"
        string status
        string source_type "upload/url/rtsp"
        string source_path
        string description "任务描述"
        int progress
        string error_msg "错误信息"
        string detection_config "JSON string"
        bool use_gpu "是否使用 GPU 推理 (v1.9.0)"
        bool has_history
        datetime first_session_start_time "首次 session 启动时间"
        int session_count "session 计数"
        int resolution_width "视频宽度"
        int resolution_height "视频高度"
        float cumulative_running_seconds "累计运行秒数 (v1.9.4)"
        datetime session_start_time "本次会话开始时间 (v1.9.4)"
        datetime created_at
        datetime updated_at
    }

    TASK_MODEL {
        string id PK
        string task_id FK
        string model_id FK
        float weight "融合权重 (默认1.0)"
        string per_class_thresholds "JSON: {class_id: threshold}"
        string enabled_classes "JSON: [class_id, ...]"
        int order_index "模型排序"
        datetime created_at "创建时间"
    }

    DETECTION_RECORD {
        string id PK
        string task_id FK
        string class_name
        float confidence
        string box "JSON [x1,y1,x2,y2]"
        datetime detected_at
        bigint abs_ms "UTC epoch 毫秒"
        bigint media_pts_ms "会话内媒体时间位置(毫秒)"
    }

    DETECTION_EVENT {
        string id PK
        string task_id FK
        int track_id
        string event_type "enter/leave"
        string class_name
        float confidence
        string box "JSON [x1,y1,x2,y2]"
        datetime entered_at
        datetime left_at
        int duration_ms
        float max_confidence
        float avg_confidence
        int update_count
    }
```

## 核心表字段说明

### 1. 模型表 (DetectionModel)
用于管理 AI 算法文件及其类别映射。
- **label_config**: 这是一个关键字段，存储为 JSON 字符串。它记录了模型输出索引与业务语义的转换关系（如 `{0: "smoke", 1: "fire"}`）。前端的映射编辑器会直接修改此字段。
- **input_types**: 标记模型支持的波段（如 `["rgb"]`），用于在创建任务时进行兼容性过滤。

### 2. 任务表 (Task)
记录检测执行的实例。
- **status**: 核心状态机。包括：
    - `pending`: 初始创建态。
    - `initializing` (v1.9.4 新增): 后端正在初始化（连接视频源+加载推理模型+生成HLS流），五要素尚未就绪，用户不可查看。
    - `running`: 后端已就绪并持续产出五要素数据，用户点击查看可看到当前时刻的五位一体画面。
    - `completed`: 任务正常退出。
    - `failed`: 发生致命异常（不可恢复，通常为 image/video 类型）。
    - `exception`: 运行时异常（可重试，通常为 stream 类型的视频源问题，可能有历史数据可供查看）。
- **source_path**: 物理文件的存储路径或流地址。
- **detection_config**: JSON 字符串，存储检测配置（类别阈值、启用/禁用等）。
- **use_gpu** (v1.9.0 新增): 布尔值，标记任务是否使用 GPU 推理。默认 `False`。当设为 `True` 时，推理管线使用 `CUDAExecutionProvider`。
- **has_history**: 标记任务是否有历史视频/检测记录。
- **first_session_start_time**: 任务首次启动录制的时间，用于进度条时间对齐。
- **session_count**: 任务累计启动次数，用于 session 目录命名。
- **resolution_width / resolution_height**: 视频分辨率，用于检测框坐标映射。
- **cumulative_running_seconds** (v1.9.4 新增): 累计运行秒数（不含停止期间），用于前端实时模式独立计时器计算直播时长。每次任务停止/异常时，将本次会话运行时间累加到此字段。
- **session_start_time** (v1.9.4 新增): 本次会话开始时间（`initializing → running` 时记录），用于与 `cumulative_running_seconds` 配合计算当前实时运行时长。

### 2.4 多模型关联表 (TaskModel) (v2.10.0 新增)
记录任务与模型的多对多关联关系，支持一个任务配置多个检测模型。
- **task_id**: 关联的任务 ID。
- **model_id**: 关联的模型 ID。
- **weight**: 该模型在融合时的权重（默认 1.0），用于 WBF 加权框融合。
- **per_class_thresholds**: JSON 字符串，存储每类别的检测阈值覆盖（如 `{"0": 0.7, "1": 0.5}`）。
- **enabled_classes**: JSON 字符串，存储该模型启用的类别 ID 列表（如 `["0", "1"]`）。
- **order_index**: 模型排序索引，决定加载和展示顺序。
- **created_at**: 记录创建时间。

### 2.5 检测记录表 (DetectionRecord)
存储每次检测的结果（每帧一条记录）。
- **task_id**: 关联的任务 ID。
- **class_name**: 检测到的类别名称。
- **confidence**: 检测置信度 (0-1)。
- **box**: 检测框坐标 `[x1, y1, x2, y2]`，存储为 JSON 字符串。
- **detected_at**: 检测时间（带 `+08:00` 时区的 ISO8601 输出），已建立索引。
- **abs_ms**: UTC epoch 毫秒，用于跨时区检索与展示。
- **media_pts_ms**: 会话内媒体时间位置（毫秒），与视频画面共用 `MediaClock` 时间线；历史回放按此字段对齐检测框。
- **迁移**: 旧库启动时会自动补齐 `abs_ms` / `media_pts_ms` 两列（SQLite `ALTER TABLE`），存量行按 `detected_at` 回填。

### 2.6 检测事件表 (DetectionEvent)
事件驱动的检测记录模型，每个目标生命周期一条记录（Enter -> Update x N -> Leave）。
相比 DetectionRecord 的每帧一条记录，数据量减少 99.8%。
- **task_id**: 关联的任务 ID。
- **track_id**: 目标追踪 ID。
- **event_type**: 事件类型 (`enter` / `leave`)。
- **class_name**: 检测到的类别名称。
- **confidence**: 检测置信度 (0-1)。
- **box**: 检测框坐标，存储为 JSON 字符串。
- **entered_at**: 目标进入时间。
- **left_at**: 目标离开时间（leave 事件时填充）。
- **duration_ms**: 目标持续时间（毫秒）。
- **max_confidence**: 生命周期内最高置信度。
- **avg_confidence**: 生命周期内平均置信度。
- **update_count**: 更新次数。

### 3. 用户表 (User)
基础登录信息。密码以 bcrypt 哈希保存（Rust：`fg-server/src/auth.rs`；Python：`app/auth.py`）。

---

## 运维与自愈机制

1. **僵尸状态清理**：Rust 核心启动时把上次异常退出遗留的 `running` / `initializing` /
   `queued` / `creating` 任务统一标记为 `failed`，并把会话开始时间之前的时间累加进
   `cumulative_running_seconds`，避免前端一直显示“运行中”。
2. **数据原子性**：任务停止/删除在事务中完成；流任务停止保留分片与记录，删除才级联清理。

---

## 性能与优化

1. **索引**：`user_id`、`created_at` 等字段建有索引，列表查询按筛选条件走索引。
2. **约束**：
   - 模型被任务引用时禁止删除（409）。
   - 数据库文件本地化，支持零配置即插即用。
3. **批量写**：检测记录经单写线程 `RecordRepository::write_batch` 提交，最多 512 条 / 30ms
   一个事务；禁止每帧独立事务。
4. **启动回收**：旧库空闲页 > 8MB 且数据库 < 512MB 时自动执行一次 `VACUUM`。

---

> [!TIP]
> 可用 DB Browser for SQLite 打开 `%ProgramData%\FireGuard\data\fire_detection.db`（安装版）
> 或程序目录 `data\fire_detection.db`（便携版）查看数据。生产表结构由 `fg-store` 的
> `db::init_pool` 创建/迁移；`SQLModel` 的自动建表仅适用于 Python 参考实现。

---

## 5. 模型元数据提取

`POST /api/models/analyze` 会解析 ONNX 的 `names`/`metadata`，在不入库的情况下返回
`label_config`、`class_names` 与 `default_threshold`；用户确认后的映射随模型保存。

---

## 6. Rust 核心新增表与字段（2026-12）

> 以下由 `fg-store/src/migrate.rs` 迁移脚本创建，SQLite 与 PostgreSQL 两套 schema 同步维护。

| 迁移 | 表 / 字段 | 说明 |
|------|-----------|------|
| v11 | `role_definitions(code PK, name, description, actions_json, data_scope, created_at, updated_at)` | 自定义角色定义；内置 6 个角色只读、由代码内置，超级管理员可新建/编辑/删除自定义角色（`role_xxxxxxxxxx` 自动生成）。`actions_json` 为动作权限数组，`data_scope` 取 `all / org_subtree / org_self / own`。 |
| v12 | `organizations` 预置行 `org_root`（默认组织） | 内置隐藏根组织：所有顶层组织的挂载点，组织列表接口不下发、不可编辑/删除；父组织留空的新建/更新自动挂到它下面。迁移同时清理悬空引用：孤立父节点的组织挂回 `org_root`，指向已删除组织的用户/任务清空 `org_id`。 |
| — | `users.org_id`、`users.roles_json` | 用户隶属组织（`org_id` 为空表示未分配）；`roles_json` 为角色代码数组，多角色权限取并集、数据范围取最宽。 |
| — | `tasks.org_id` | 任务归属组织，创建时继承创建者 `org_id`；用户首次获得组织时其 `org_id=''` 的历史任务自动归入该组织。 |
| — | `alerts.updated_at_ms` | 人工处置乐观锁版本（`ack / investigate / resolve` 以 `WHERE updated_at_ms = ?` 原子 CAS，过期返回 409）；后台证据/统计合并不修改该字段。 |
| — | `alerts.evidence_json` 中的 `shot|{...}` 条目 | 告警现场截图证据，文件存于 `video_storage/{task}/alert_snapshots/`，经 `GET /api/tasks/{task_id}/alert-snapshots/{file}` 受控访问。 |
| — | `alerts.timeline_json` | 处置时间线（认领 / 添加进展 / 办结，含操作人与时间）。 |

> 告警状态机：`new → acked → investigating → resolved`；`resolve` 必须先认领（`new` 直接办结返回 409）；
> 系统不再因目标消失自动办结告警。`POST /api/models` 支持 `upload_id` 幂等键（同一用户重复提交直接返回既有模型）。

