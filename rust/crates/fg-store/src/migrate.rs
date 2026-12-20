//! 版本化数据库迁移。
//!
//! 设计要点：
//! - `schema_migrations` 记录已应用版本，重复执行幂等。
//! - v1 是基线：全新库直接建表；v3.0.0 旧库没有版本表，先复用
//!   `db::create_schema` 的 `ensure_column` 逻辑把结构规范化再盖基线，
//!   否则旧库会被当成全新库而无法区分“已存在”与“需增量”。
//! - 增量允许新增表/索引/列；破坏性变更（如删除 `tasks.model_id`）
//!   拆成“回填 → 删除”放在 v3，先补齐 `task_models` 再删列，任何一步失败
//!   整体回滚，不会出现版本号推进了但数据没迁移的半成品。
//! - 每个迁移独占事务：任一条语句失败即回滚并中止启动。

use anyhow::{bail, Context, Result};
use sqlx::sqlite::SqliteConnection;
use sqlx::{Connection, FromRow, SqlitePool, Transaction};

use crate::db;

/// 最新 schema 版本，必须与 [`MIGRATIONS`] 最后一项一致（有测试校验）。
pub const LATEST_VERSION: i64 = 12;

/// 一个迁移单元；SQL 只能出现在 `fg-store` 内。
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub description: &'static str,
    up: &'static [&'static str],
    down: Option<&'static [&'static str]>,
}

impl Migration {
    /// 是否提供回滚路径。基线 v1 不可回滚（会丢掉全部业务数据）。
    pub fn reversible(&self) -> bool {
        self.down.is_some()
    }
}

/// v2：审计日志表与时间索引。
///
/// 索引依据：审计查询与轮转都按 `occurred_at_ms` 范围过滤/排序，
/// 没有索引时清理会全表扫描，记录积累后每次轮转都会长时间锁库。
const V2_UP: &[&str] = &[
    r#"CREATE TABLE IF NOT EXISTS audit_logs (
        id TEXT PRIMARY KEY,
        occurred_at_ms INTEGER NOT NULL,
        user_id TEXT NOT NULL,
        username TEXT NOT NULL,
        action TEXT NOT NULL,
        resource TEXT NOT NULL,
        detail TEXT NOT NULL DEFAULT '',
        ip TEXT NOT NULL DEFAULT '',
        result TEXT NOT NULL DEFAULT 'success'
    )"#,
    "CREATE INDEX IF NOT EXISTS ix_audit_logs_occurred_at ON audit_logs(occurred_at_ms)",
];

const V2_DOWN: &[&str] = &[
    "DROP INDEX IF EXISTS ix_audit_logs_occurred_at",
    "DROP TABLE IF EXISTS audit_logs",
];

/// v3：把 `tasks.model_id` 回填进 `task_models` 后删除遗留列。
///
/// SQL 无法独立表达（需要先判断列是否存在、且删列必须整表重建），
/// 因此 up/down 的具体动作在 [`apply_v3_up`] / [`apply_v3_down`] 中实现。
const V3_UP: &[&str] = &[];
const V3_DOWN: &[&str] = &[];

/// v4：检测记录与事件增加结果溯源列。
///
/// 全部列都带常量默认值，旧行读取时得到空字符串，不会破坏已有查询。
/// 事件额外保存 `models`（参与融合的模型 id 列表），记录只保存 `model_id`。
const V4_UP: &[&str] = &[
    "ALTER TABLE detection_records ADD COLUMN model_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_records ADD COLUMN model_version TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_records ADD COLUMN modality TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_records ADD COLUMN backend TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_records ADD COLUMN output_kind TEXT NOT NULL DEFAULT 'bbox'",
    "ALTER TABLE detection_events ADD COLUMN model_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_events ADD COLUMN model_version TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_events ADD COLUMN modality TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_events ADD COLUMN backend TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_events ADD COLUMN output_kind TEXT NOT NULL DEFAULT 'bbox'",
    "ALTER TABLE detection_events ADD COLUMN models TEXT NOT NULL DEFAULT ''",
];

/// 回滚 v4：SQLite 3.35+ 支持 DROP COLUMN，新增列未被任何索引引用，可直接删除。
const V4_DOWN: &[&str] = &[
    "ALTER TABLE detection_events DROP COLUMN models",
    "ALTER TABLE detection_events DROP COLUMN output_kind",
    "ALTER TABLE detection_events DROP COLUMN backend",
    "ALTER TABLE detection_events DROP COLUMN modality",
    "ALTER TABLE detection_events DROP COLUMN model_version",
    "ALTER TABLE detection_events DROP COLUMN model_id",
    "ALTER TABLE detection_records DROP COLUMN output_kind",
    "ALTER TABLE detection_records DROP COLUMN backend",
    "ALTER TABLE detection_records DROP COLUMN modality",
    "ALTER TABLE detection_records DROP COLUMN model_version",
    "ALTER TABLE detection_records DROP COLUMN model_id",
];

/// v5：任务配置版本号（热变更可追溯）。
///
/// 基线 `TASKS_COLUMNS` 刻意不含该列：全新库与旧库都走同一条 `ALTER TABLE`
/// 增量，避免“基线已建列、增量再建一次”导致重复列错误。
/// SQLite 允许带常量默认值的新增 `NOT NULL` 列，旧行自动得到 0。
const V5_UP: &[&str] = &["ALTER TABLE tasks ADD COLUMN config_version INTEGER NOT NULL DEFAULT 0"];

/// 回滚 v5：该列未被任何索引引用，可直接删除。
const V5_DOWN: &[&str] = &["ALTER TABLE tasks DROP COLUMN config_version"];

/// v10：告警处置流程字段（认领时间、处置结论、办结说明、办结人、处置时间线）。
///
/// 告警处理不再"点一下即解决"：认领/进入处置/办结都要留下处置人、时间与文字说明；
/// 时间线以 JSON 数组保存每次动作（`action/by/at_ms/note/disposition`）。
const V10_UP: &[&str] = &[
    "ALTER TABLE alerts ADD COLUMN disposition TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE alerts ADD COLUMN resolution_note TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE alerts ADD COLUMN resolved_by TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE alerts ADD COLUMN ack_at_ms INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE alerts ADD COLUMN timeline_json TEXT NOT NULL DEFAULT '[]'",
];

const V10_DOWN: &[&str] = &[
    "ALTER TABLE alerts DROP COLUMN timeline_json",
    "ALTER TABLE alerts DROP COLUMN ack_at_ms",
    "ALTER TABLE alerts DROP COLUMN resolved_by",
    "ALTER TABLE alerts DROP COLUMN resolution_note",
    "ALTER TABLE alerts DROP COLUMN disposition",
];

/// v11：自定义角色定义（RBAC 权限矩阵与数据范围可由超级管理员扩展）。
///
/// 内置角色仍由代码固定提供，本表只存自定义角色；`actions_json` 是动作代码数组，
/// `data_scope` 取值 all / org_subtree / org_self / own。
const V11_UP: &[&str] = &[r#"CREATE TABLE IF NOT EXISTS role_definitions (
        code TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        description TEXT NOT NULL DEFAULT '',
        actions_json TEXT NOT NULL DEFAULT '[]',
        data_scope TEXT NOT NULL DEFAULT 'org_self',
        created_at BIGINT NOT NULL DEFAULT 0,
        updated_at BIGINT NOT NULL DEFAULT 0
    )"#];

const V11_DOWN: &[&str] = &["DROP TABLE IF EXISTS role_definitions"];

/// v12：内置隐藏根组织 `org_root`，并清理悬空的组织引用。
///
/// 系统始终存在一个不展示的根组织，所有顶层组织默认挂载在它下面，保证组织树
/// 始终有且只有一个根（此前父组织留空时直接成为根节点，已有根节点时新建会报
/// “非空组织树必须恰好有一个根”）。同时修复历史数据：指向已删除组织的用户/任务
/// 清空组织归属，父组织不存在的孤立节点挂回默认根组织。
const V12_UP: &[&str] = &[
    "INSERT INTO organizations (id, name, parent_id, tenant_id, created_at) \
     VALUES ('org_root', '默认组织', '', '', 0) ON CONFLICT(id) DO NOTHING",
    // 顶层组织统一挂到隐藏根组织下。
    "UPDATE organizations SET parent_id = 'org_root' \
     WHERE id <> 'org_root' AND parent_id = ''",
    // 父节点已不存在的孤立组织也挂回默认根组织，避免成为多根。
    "UPDATE organizations SET parent_id = 'org_root' \
     WHERE id <> 'org_root' AND parent_id <> '' \
       AND parent_id NOT IN (SELECT id FROM organizations)",
    // 指向已删除组织的用户与任务：清空组织归属，界面显示“未分配”而不是孤立 ID。
    "UPDATE users SET org_id = '' \
     WHERE org_id <> '' AND org_id NOT IN (SELECT id FROM organizations)",
    "UPDATE tasks SET org_id = '' \
     WHERE org_id <> '' AND org_id NOT IN (SELECT id FROM organizations)",
];

const V12_DOWN: &[&str] = &[
    "UPDATE organizations SET parent_id = '' WHERE parent_id = 'org_root'",
    "DELETE FROM organizations WHERE id = 'org_root'",
];

/// v6：规则定义与告警持久化。
///
/// 告警查询固定按任务 + 创建时间/状态/规则过滤，四个索引与这三条访问路径对齐；
/// `rule_definitions.enabled` 索引服务于会话启动时的“只加载启用规则”查询。
const V6_UP: &[&str] = &[
    r#"CREATE TABLE IF NOT EXISTS rule_definitions (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        enabled INTEGER NOT NULL DEFAULT 1,
        config_json TEXT NOT NULL,
        created_at BIGINT NOT NULL,
        updated_at BIGINT NOT NULL
    )"#,
    r#"CREATE TABLE IF NOT EXISTS role_definitions (
        code TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        description TEXT NOT NULL DEFAULT '',
        actions_json TEXT NOT NULL DEFAULT '[]',
        data_scope TEXT NOT NULL DEFAULT 'org_self',
        created_at BIGINT NOT NULL DEFAULT 0,
        updated_at BIGINT NOT NULL DEFAULT 0
    )"#,
    r#"CREATE TABLE IF NOT EXISTS alerts (
        id TEXT PRIMARY KEY,
        dedupe_key TEXT NOT NULL,
        rule_id TEXT NOT NULL,
        task_id TEXT NOT NULL,
        severity TEXT NOT NULL,
        status TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL,
        updated_at_ms INTEGER NOT NULL,
        escalation_level INTEGER NOT NULL DEFAULT 0,
        hit_count INTEGER NOT NULL DEFAULT 1,
        evidence_json TEXT NOT NULL DEFAULT '[]',
        acked_by TEXT NOT NULL DEFAULT '',
        resolved_at_ms INTEGER NOT NULL DEFAULT 0
    )"#,
    "CREATE INDEX IF NOT EXISTS ix_alerts_task_created ON alerts(task_id, created_at_ms)",
    "CREATE INDEX IF NOT EXISTS ix_alerts_status ON alerts(status)",
    "CREATE INDEX IF NOT EXISTS ix_alerts_rule_id ON alerts(rule_id)",
    "CREATE INDEX IF NOT EXISTS ix_rule_definitions_enabled ON rule_definitions(enabled)",
];

const V6_DOWN: &[&str] = &[
    "DROP INDEX IF EXISTS ix_rule_definitions_enabled",
    "DROP INDEX IF EXISTS ix_alerts_rule_id",
    "DROP INDEX IF EXISTS ix_alerts_status",
    "DROP INDEX IF EXISTS ix_alerts_task_created",
    "DROP TABLE IF EXISTS alerts",
    "DROP TABLE IF EXISTS rule_definitions",
];

/// v7：组织树、用户角色/组织、任务数据范围与会话归属、审计哈希链。
///
/// 全部新增列都带常量默认值，旧行读取时得到空串，不会破坏已有查询。
/// 审计链的 seq/prev_hash/hash/entry_digest 需要 Rust 计算（见 [`apply_v7_up`]），
/// 因此 up 只包含 DDL，回填在迁移事务内单独完成。
const V7_UP: &[&str] = &[
    // 防御性建表：极少数旧库记录了 v2 版本却没有 audit_logs（历史手工修补），
    // 先按 v2 结构补建，再由下面的 ALTER 追加链字段。
    r#"CREATE TABLE IF NOT EXISTS audit_logs (
        id TEXT PRIMARY KEY,
        occurred_at_ms INTEGER NOT NULL,
        user_id TEXT NOT NULL,
        username TEXT NOT NULL,
        action TEXT NOT NULL,
        resource TEXT NOT NULL,
        detail TEXT NOT NULL DEFAULT '',
        ip TEXT NOT NULL DEFAULT '',
        result TEXT NOT NULL DEFAULT 'success'
    )"#,
    "ALTER TABLE users ADD COLUMN org_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE users ADD COLUMN roles TEXT NOT NULL DEFAULT 'system_admin'",
    r#"CREATE TABLE IF NOT EXISTS organizations (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        parent_id TEXT NOT NULL DEFAULT '',
        tenant_id TEXT NOT NULL DEFAULT '',
        created_at BIGINT NOT NULL
    )"#,
    "CREATE INDEX IF NOT EXISTS ix_organizations_parent ON organizations(parent_id)",
    "CREATE INDEX IF NOT EXISTS ix_organizations_tenant ON organizations(tenant_id)",
    "ALTER TABLE tasks ADD COLUMN org_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE tasks ADD COLUMN tenant_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE tasks ADD COLUMN session_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE tasks ADD COLUMN session_owner TEXT NOT NULL DEFAULT ''",
    "CREATE INDEX IF NOT EXISTS ix_tasks_org_id ON tasks(org_id)",
    "CREATE INDEX IF NOT EXISTS ix_tasks_tenant_id ON tasks(tenant_id)",
    "CREATE INDEX IF NOT EXISTS ix_tasks_session_owner ON tasks(session_owner)",
    "ALTER TABLE audit_logs ADD COLUMN seq INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE audit_logs ADD COLUMN prev_hash TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE audit_logs ADD COLUMN hash TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE audit_logs ADD COLUMN entry_digest TEXT NOT NULL DEFAULT ''",
    "CREATE INDEX IF NOT EXISTS ix_audit_logs_seq ON audit_logs(seq)",
    r#"CREATE TABLE IF NOT EXISTS audit_chain_anchors (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        seq INTEGER NOT NULL,
        hash TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL
    )"#,
    "CREATE INDEX IF NOT EXISTS ix_audit_chain_anchors_seq ON audit_chain_anchors(seq)",
];

/// 回滚 v7：先删索引再删列（SQLite 不允许删除被索引引用的列）。
///
/// 不可逆部分：审计链的 seq/hash/prev_hash/entry_digest 与锚点被删除后，
/// 已计算的历史链信息无法恢复；任务的 org/session 归属同样丢失。
const V7_DOWN: &[&str] = &[
    "DROP INDEX IF EXISTS ix_audit_chain_anchors_seq",
    "DROP TABLE IF EXISTS audit_chain_anchors",
    "DROP INDEX IF EXISTS ix_audit_logs_seq",
    "ALTER TABLE audit_logs DROP COLUMN entry_digest",
    "ALTER TABLE audit_logs DROP COLUMN hash",
    "ALTER TABLE audit_logs DROP COLUMN prev_hash",
    "ALTER TABLE audit_logs DROP COLUMN seq",
    "DROP INDEX IF EXISTS ix_tasks_session_owner",
    "DROP INDEX IF EXISTS ix_tasks_tenant_id",
    "DROP INDEX IF EXISTS ix_tasks_org_id",
    "ALTER TABLE tasks DROP COLUMN session_owner",
    "ALTER TABLE tasks DROP COLUMN session_id",
    "ALTER TABLE tasks DROP COLUMN tenant_id",
    "ALTER TABLE tasks DROP COLUMN org_id",
    "DROP INDEX IF EXISTS ix_organizations_tenant",
    "DROP INDEX IF EXISTS ix_organizations_parent",
    "DROP TABLE IF EXISTS organizations",
    "ALTER TABLE users DROP COLUMN roles",
    "ALTER TABLE users DROP COLUMN org_id",
];

/// v8：时间列统一为 UTC epoch 毫秒。
///
/// SQLite 不支持修改列类型，只能整表重建。这里只重建含时间列的表：新表按
/// `INTEGER` 定义，旧值按“无偏移北京时间”解释后转成 epoch 毫秒，索引按原名
/// 重建，外键定义原样保留。可空时间（会话开始/结束、目标离开）保持 `NULL`
/// 语义，其余时间列非法值落到 0。
///
/// 具体动作见 [`apply_v8_up`] / [`apply_v8_down`]。
const V8_UP: &[&str] = &[];
const V8_DOWN: &[&str] = &[];

/// 一张需要重建的表：新/旧列定义、列清单、时间列与索引。
struct TimeTable {
    name: &'static str,
    /// 新结构（epoch 毫秒）。
    body_up: &'static str,
    /// 回滚结构（旧的无偏移北京时间字符串）。
    body_down: &'static str,
    columns: &'static [&'static str],
    /// 可空时间列：转换时保留 NULL。
    nullable_time: &'static [&'static str],
    /// 非空时间列：NULL/非法值转为 0。
    not_null_time: &'static [&'static str],
    indexes: &'static [&'static str],
}

const V8_USERS_INDEXES: &[&str] =
    &["CREATE INDEX IF NOT EXISTS ix_users_username ON users(username)"];
const V8_TASKS_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS ix_tasks_user_id ON tasks(user_id)",
    "CREATE INDEX IF NOT EXISTS ix_tasks_org_id ON tasks(org_id)",
    "CREATE INDEX IF NOT EXISTS ix_tasks_tenant_id ON tasks(tenant_id)",
    "CREATE INDEX IF NOT EXISTS ix_tasks_session_owner ON tasks(session_owner)",
];
const V8_TASK_MODELS_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS ix_task_models_task_id ON task_models(task_id)",
    "CREATE INDEX IF NOT EXISTS ix_task_models_model_id ON task_models(model_id)",
];
const V8_RECORDS_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS ix_detection_records_task_id ON detection_records(task_id)",
    "CREATE INDEX IF NOT EXISTS ix_detection_records_detected_at ON detection_records(detected_at)",
    "CREATE INDEX IF NOT EXISTS ix_detection_records_media_pts ON detection_records(media_pts_ms)",
    "CREATE INDEX IF NOT EXISTS ix_detection_records_task_abs ON detection_records(task_id, abs_ms)",
    "CREATE INDEX IF NOT EXISTS ix_detection_records_task_detected ON detection_records(task_id, detected_at)",
];
const V8_EVENTS_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS ix_detection_events_task_id ON detection_events(task_id)",
    "CREATE INDEX IF NOT EXISTS ix_detection_events_entered_at ON detection_events(entered_at)",
    "CREATE INDEX IF NOT EXISTS ix_detection_events_task_entered ON detection_events(task_id, entered_at)",
];
const V8_ORGS_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS ix_organizations_parent ON organizations(parent_id)",
    "CREATE INDEX IF NOT EXISTS ix_organizations_tenant ON organizations(tenant_id)",
];
const V8_RULES_INDEXES: &[&str] =
    &["CREATE INDEX IF NOT EXISTS ix_rule_definitions_enabled ON rule_definitions(enabled)"];

static V8_TABLES: &[TimeTable] = &[
    TimeTable {
        name: "users",
        body_up: "id TEXT PRIMARY KEY, username TEXT NOT NULL UNIQUE, password_hash TEXT NOT NULL, \
                   created_at INTEGER NOT NULL DEFAULT 0, org_id TEXT NOT NULL DEFAULT '', \
                   roles TEXT NOT NULL DEFAULT 'system_admin'",
        body_down: "id TEXT PRIMARY KEY, username TEXT NOT NULL UNIQUE, password_hash TEXT NOT NULL, \
                    created_at DATETIME, org_id TEXT NOT NULL DEFAULT '', \
                    roles TEXT NOT NULL DEFAULT 'system_admin'",
        columns: &["id", "username", "password_hash", "created_at", "org_id", "roles"],
        nullable_time: &[],
        not_null_time: &["created_at"],
        indexes: V8_USERS_INDEXES,
    },
    TimeTable {
        name: "tasks",
        body_up: "id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id), name TEXT NOT NULL, \
                   task_type TEXT NOT NULL, input_types TEXT NOT NULL, \
                   source_path TEXT NOT NULL DEFAULT '', source_type TEXT NOT NULL, \
                   description TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'pending', \
                   progress INTEGER NOT NULL DEFAULT 0, error_msg TEXT NOT NULL DEFAULT '', \
                   detection_config TEXT NOT NULL DEFAULT '{}', use_gpu BOOLEAN NOT NULL DEFAULT 0, \
                   has_history BOOLEAN NOT NULL DEFAULT 0, \
                   cumulative_running_seconds FLOAT NOT NULL DEFAULT 0.0, \
                   session_start_time INTEGER, resolution_width INTEGER, resolution_height INTEGER, \
                   first_session_start_time INTEGER, session_count INTEGER NOT NULL DEFAULT 0, \
                   created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0, \
                   config_version INTEGER NOT NULL DEFAULT 0, org_id TEXT NOT NULL DEFAULT '', \
                   tenant_id TEXT NOT NULL DEFAULT '', session_id TEXT NOT NULL DEFAULT '', \
                   session_owner TEXT NOT NULL DEFAULT ''",
        body_down: "id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id), name TEXT NOT NULL, \
                    task_type TEXT NOT NULL, input_types TEXT NOT NULL, \
                    source_path TEXT NOT NULL DEFAULT '', source_type TEXT NOT NULL, \
                    description TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'pending', \
                    progress INTEGER NOT NULL DEFAULT 0, error_msg TEXT NOT NULL DEFAULT '', \
                    detection_config TEXT NOT NULL DEFAULT '{}', use_gpu BOOLEAN NOT NULL DEFAULT 0, \
                    has_history BOOLEAN NOT NULL DEFAULT 0, \
                    cumulative_running_seconds FLOAT NOT NULL DEFAULT 0.0, \
                    session_start_time DATETIME, resolution_width INTEGER, resolution_height INTEGER, \
                    first_session_start_time DATETIME, session_count INTEGER NOT NULL DEFAULT 0, \
                    created_at DATETIME, updated_at DATETIME, \
                    config_version INTEGER NOT NULL DEFAULT 0, org_id TEXT NOT NULL DEFAULT '', \
                    tenant_id TEXT NOT NULL DEFAULT '', session_id TEXT NOT NULL DEFAULT '', \
                    session_owner TEXT NOT NULL DEFAULT ''",
        columns: &[
            "id",
            "user_id",
            "name",
            "task_type",
            "input_types",
            "source_path",
            "source_type",
            "description",
            "status",
            "progress",
            "error_msg",
            "detection_config",
            "use_gpu",
            "has_history",
            "cumulative_running_seconds",
            "session_start_time",
            "resolution_width",
            "resolution_height",
            "first_session_start_time",
            "session_count",
            "created_at",
            "updated_at",
            "config_version",
            "org_id",
            "tenant_id",
            "session_id",
            "session_owner",
        ],
        nullable_time: &["session_start_time", "first_session_start_time"],
        not_null_time: &["created_at", "updated_at"],
        indexes: V8_TASKS_INDEXES,
    },
    TimeTable {
        name: "task_models",
        body_up: "id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id), \
                   model_id TEXT NOT NULL REFERENCES detection_models(id), \
                   weight FLOAT NOT NULL DEFAULT 1.0, \
                   per_class_thresholds TEXT NOT NULL DEFAULT '{}', \
                   enabled_classes TEXT NOT NULL DEFAULT '[]', \
                   order_index INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL DEFAULT 0",
        body_down: "id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id), \
                    model_id TEXT NOT NULL REFERENCES detection_models(id), \
                    weight FLOAT NOT NULL DEFAULT 1.0, \
                    per_class_thresholds TEXT NOT NULL DEFAULT '{}', \
                    enabled_classes TEXT NOT NULL DEFAULT '[]', \
                    order_index INTEGER NOT NULL DEFAULT 0, created_at DATETIME",
        columns: &[
            "id",
            "task_id",
            "model_id",
            "weight",
            "per_class_thresholds",
            "enabled_classes",
            "order_index",
            "created_at",
        ],
        nullable_time: &[],
        not_null_time: &["created_at"],
        indexes: V8_TASK_MODELS_INDEXES,
    },
    TimeTable {
        name: "detection_records",
        body_up: "id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id), \
                   class_name TEXT NOT NULL, confidence FLOAT NOT NULL, \
                   box TEXT NOT NULL DEFAULT '[]', detected_at INTEGER NOT NULL DEFAULT 0, \
                   abs_ms INTEGER, media_pts_ms INTEGER, model_id TEXT NOT NULL DEFAULT '', \
                   model_version TEXT NOT NULL DEFAULT '', modality TEXT NOT NULL DEFAULT '', \
                   backend TEXT NOT NULL DEFAULT '', output_kind TEXT NOT NULL DEFAULT 'bbox'",
        body_down: "id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id), \
                    class_name TEXT NOT NULL, confidence FLOAT NOT NULL, \
                    box TEXT NOT NULL DEFAULT '[]', detected_at DATETIME, \
                    abs_ms INTEGER, media_pts_ms INTEGER, model_id TEXT NOT NULL DEFAULT '', \
                    model_version TEXT NOT NULL DEFAULT '', modality TEXT NOT NULL DEFAULT '', \
                    backend TEXT NOT NULL DEFAULT '', output_kind TEXT NOT NULL DEFAULT 'bbox'",
        columns: &[
            "id",
            "task_id",
            "class_name",
            "confidence",
            "box",
            "detected_at",
            "abs_ms",
            "media_pts_ms",
            "model_id",
            "model_version",
            "modality",
            "backend",
            "output_kind",
        ],
        nullable_time: &[],
        not_null_time: &["detected_at"],
        indexes: V8_RECORDS_INDEXES,
    },
    TimeTable {
        name: "detection_events",
        body_up: "id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id), \
                   track_id INTEGER NOT NULL, event_type TEXT NOT NULL, class_name TEXT NOT NULL, \
                   confidence FLOAT NOT NULL, box TEXT NOT NULL DEFAULT '[]', \
                   entered_at INTEGER NOT NULL DEFAULT 0, left_at INTEGER, \
                   duration_ms INTEGER NOT NULL DEFAULT 0, \
                   max_confidence FLOAT NOT NULL DEFAULT 0.0, \
                   avg_confidence FLOAT NOT NULL DEFAULT 0.0, \
                   update_count INTEGER NOT NULL DEFAULT 0, model_id TEXT NOT NULL DEFAULT '', \
                   model_version TEXT NOT NULL DEFAULT '', modality TEXT NOT NULL DEFAULT '', \
                   backend TEXT NOT NULL DEFAULT '', output_kind TEXT NOT NULL DEFAULT 'bbox', \
                   models TEXT NOT NULL DEFAULT ''",
        body_down: "id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id), \
                    track_id INTEGER NOT NULL, event_type TEXT NOT NULL, class_name TEXT NOT NULL, \
                    confidence FLOAT NOT NULL, box TEXT NOT NULL DEFAULT '[]', \
                    entered_at DATETIME, left_at DATETIME, \
                    duration_ms INTEGER NOT NULL DEFAULT 0, \
                    max_confidence FLOAT NOT NULL DEFAULT 0.0, \
                    avg_confidence FLOAT NOT NULL DEFAULT 0.0, \
                    update_count INTEGER NOT NULL DEFAULT 0, model_id TEXT NOT NULL DEFAULT '', \
                    model_version TEXT NOT NULL DEFAULT '', modality TEXT NOT NULL DEFAULT '', \
                    backend TEXT NOT NULL DEFAULT '', output_kind TEXT NOT NULL DEFAULT 'bbox', \
                    models TEXT NOT NULL DEFAULT ''",
        columns: &[
            "id",
            "task_id",
            "track_id",
            "event_type",
            "class_name",
            "confidence",
            "box",
            "entered_at",
            "left_at",
            "duration_ms",
            "max_confidence",
            "avg_confidence",
            "update_count",
            "model_id",
            "model_version",
            "modality",
            "backend",
            "output_kind",
            "models",
        ],
        nullable_time: &["left_at"],
        not_null_time: &["entered_at"],
        indexes: V8_EVENTS_INDEXES,
    },
    TimeTable {
        name: "results",
        body_up: "id TEXT PRIMARY KEY, task_id TEXT NOT NULL UNIQUE REFERENCES tasks(id), \
                   result_path TEXT NOT NULL DEFAULT '', \
                   detections TEXT NOT NULL DEFAULT '[]', created_at INTEGER NOT NULL DEFAULT 0",
        body_down: "id TEXT PRIMARY KEY, task_id TEXT NOT NULL UNIQUE REFERENCES tasks(id), \
                    result_path TEXT NOT NULL DEFAULT '', \
                    detections TEXT NOT NULL DEFAULT '[]', created_at DATETIME",
        columns: &["id", "task_id", "result_path", "detections", "created_at"],
        nullable_time: &[],
        not_null_time: &["created_at"],
        indexes: &[],
    },
    TimeTable {
        name: "organizations",
        body_up: "id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT NOT NULL DEFAULT '', \
                   tenant_id TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL DEFAULT 0",
        body_down: "id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT NOT NULL DEFAULT '', \
                    tenant_id TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL",
        columns: &["id", "name", "parent_id", "tenant_id", "created_at"],
        nullable_time: &[],
        not_null_time: &["created_at"],
        indexes: V8_ORGS_INDEXES,
    },
    TimeTable {
        name: "rule_definitions",
        body_up: "id TEXT PRIMARY KEY, name TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1, \
                   config_json TEXT NOT NULL, created_at INTEGER NOT NULL DEFAULT 0, \
                   updated_at INTEGER NOT NULL DEFAULT 0",
        body_down: "id TEXT PRIMARY KEY, name TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1, \
                    config_json TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL",
        columns: &["id", "name", "enabled", "config_json", "created_at", "updated_at"],
        nullable_time: &[],
        not_null_time: &["created_at", "updated_at"],
        indexes: V8_RULES_INDEXES,
    },
];

/// v9：模型时间列收敛为 epoch 毫秒 + junction 两端外键。
///
/// - `detection_models.created_at` 从无偏移北京时间字符串改为 `INTEGER` 毫秒，
///   转换口径与 v8 完全一致（空/非法值落 0）。
/// - `task_models` 整表重建并补两端外键：任务删除级联清理绑定，模型仍被绑定时
///   拒绝删除（`RESTRICT`）。重建前先清理孤儿绑定，否则外键检查会失败。
///
/// 具体动作见 [`apply_v9_up`] / [`apply_v9_down`]。
const V9_UP: &[&str] = &[];
const V9_DOWN: &[&str] = &[];

const V9_DETECTION_MODELS_COLUMNS: &str = "id, user_id, name, format, input_types, file_path, \
    description, status, label_config, default_threshold, class_names, created_at";
const V9_TASK_MODELS_COLUMNS: &str = "id, task_id, model_id, weight, per_class_thresholds, \
    enabled_classes, order_index, created_at";

const V9_DETECTION_MODELS_BODY_UP: &str = "id TEXT PRIMARY KEY, \
    user_id TEXT NOT NULL REFERENCES users(id), name TEXT NOT NULL, format TEXT NOT NULL, \
    input_types TEXT NOT NULL, file_path TEXT NOT NULL, description TEXT NOT NULL DEFAULT '', \
    status TEXT NOT NULL, label_config TEXT, default_threshold FLOAT NOT NULL DEFAULT 0.25, \
    class_names TEXT NOT NULL DEFAULT '[]', created_at INTEGER NOT NULL DEFAULT 0";
const V9_DETECTION_MODELS_BODY_DOWN: &str = "id TEXT PRIMARY KEY, \
    user_id TEXT NOT NULL REFERENCES users(id), name TEXT NOT NULL, format TEXT NOT NULL, \
    input_types TEXT NOT NULL, file_path TEXT NOT NULL, description TEXT NOT NULL DEFAULT '', \
    status TEXT NOT NULL, label_config TEXT, default_threshold FLOAT NOT NULL DEFAULT 0.25, \
    class_names TEXT NOT NULL DEFAULT '[]', created_at DATETIME";
const V9_TASK_MODELS_BODY_UP: &str = "id TEXT PRIMARY KEY, task_id TEXT NOT NULL, \
    model_id TEXT NOT NULL, weight FLOAT NOT NULL DEFAULT 1.0, \
    per_class_thresholds TEXT NOT NULL DEFAULT '{}', enabled_classes TEXT NOT NULL DEFAULT '[]', \
    order_index INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL DEFAULT 0, \
    FOREIGN KEY(task_id) REFERENCES tasks(id) ON DELETE CASCADE, \
    FOREIGN KEY(model_id) REFERENCES detection_models(id) ON DELETE RESTRICT";
const V9_TASK_MODELS_BODY_DOWN: &str = "id TEXT PRIMARY KEY, task_id TEXT NOT NULL, \
    model_id TEXT NOT NULL, weight FLOAT NOT NULL DEFAULT 1.0, \
    per_class_thresholds TEXT NOT NULL DEFAULT '{}', enabled_classes TEXT NOT NULL DEFAULT '[]', \
    order_index INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL DEFAULT 0";

const V9_DETECTION_MODELS_INDEXES: &[&str] =
    &["CREATE INDEX IF NOT EXISTS ix_detection_models_user_id ON detection_models(user_id)"];
const V9_TASK_MODELS_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS ix_task_models_task_id ON task_models(task_id)",
    "CREATE INDEX IF NOT EXISTS ix_task_models_model_id ON task_models(model_id)",
];

/// 单列从旧字符串转 epoch 毫秒的 SQL 表达式（`nullable` 时保留 NULL）。
fn v8_up_expr(column: &str, nullable: bool) -> String {
    let conv = format!(
        "CASE \
         WHEN typeof({c}) IN ('integer','real') THEN CAST({c} AS INTEGER) \
         WHEN trim(CAST({c} AS TEXT)) = '' THEN 0 \
         ELSE COALESCE(((CAST(strftime('%s', {c}) AS INTEGER) - 28800) * 1000) \
                       + CAST(SUBSTR(strftime('%f', {c}), 4, 3) AS INTEGER), 0) END",
        c = column
    );
    if nullable {
        format!("(CASE WHEN {column} IS NULL THEN NULL ELSE {conv} END)")
    } else {
        conv
    }
}

/// 单列从 epoch 毫秒转旧北京时间字符串的 SQL 表达式。
fn v8_down_expr(column: &str, nullable: bool) -> String {
    let conv = format!("strftime('%Y-%m-%d %H:%M:%f', {column}/1000.0, 'unixepoch', '+8 hours')");
    if nullable {
        format!("(CASE WHEN {column} IS NULL THEN NULL ELSE {conv} END)")
    } else {
        format!("COALESCE({conv}, '1970-01-01 08:00:00.000')")
    }
}

/// 生成整表重建的拷贝 SQL（列清单 + 逐列转换表达式）。
fn v8_copy_sql(table: &TimeTable, up: bool) -> String {
    let mut selects = Vec::with_capacity(table.columns.len());
    for column in table.columns {
        let nullable = table.nullable_time.contains(column);
        let is_time = nullable || table.not_null_time.contains(column);
        if !is_time {
            selects.push((*column).to_string());
        } else if up {
            selects.push(v8_up_expr(column, nullable));
        } else {
            selects.push(v8_down_expr(column, nullable));
        }
    }
    format!(
        "INSERT INTO {t}__v8 ({cols}) SELECT {selects} FROM {t}",
        t = table.name,
        cols = table.columns.join(", "),
        selects = selects.join(", ")
    )
}

/// 审计链回填时读取的旧行（不含链字段）。
#[derive(Debug, FromRow)]
struct AuditBackfillRow {
    id: String,
    occurred_at_ms: i64,
    user_id: String,
    username: String,
    action: String,
    resource: String,
    detail: String,
    ip: String,
    result: String,
}

impl AuditBackfillRow {
    /// 按 [`fg_contracts::audit_chain::AUDIT_FIELDS`] 的口径构造条目。
    fn payload(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "occurred_at_ms": self.occurred_at_ms,
            "user_id": self.user_id,
            "username": self.username,
            "action": self.action,
            "resource": self.resource,
            "detail": self.detail,
            "ip": self.ip,
            "result": self.result,
        })
    }
}

/// 有序迁移列表。v1 的 `up` 为空，因为基线由 [`db::create_schema`] 建立；
/// 版本 1 只用于“盖基线”，后续增量从 v2 开始。
static MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        description: "baseline v3.0.0 schema",
        up: &[],
        down: None,
    },
    Migration {
        version: 2,
        description: "add audit_logs table and occurred_at index",
        up: V2_UP,
        down: Some(V2_DOWN),
    },
    Migration {
        version: 3,
        description: "backfill task_models from tasks.model_id and drop legacy column",
        up: V3_UP,
        down: Some(V3_DOWN),
    },
    Migration {
        version: 4,
        description: "add provenance columns to detection_records and detection_events",
        up: V4_UP,
        down: Some(V4_DOWN),
    },
    Migration {
        version: 5,
        description: "add tasks.config_version for recipe hot-reload tracking",
        up: V5_UP,
        down: Some(V5_DOWN),
    },
    Migration {
        version: 6,
        description: "add rule_definitions and alerts tables for rule engine and alert lifecycle",
        up: V6_UP,
        down: Some(V6_DOWN),
    },
    Migration {
        version: 7,
        description:
            "add organizations, user access, task data scope/session ownership and audit hash chain",
        up: V7_UP,
        down: Some(V7_DOWN),
    },
    Migration {
        version: 8,
        description: "store all business timestamps as UTC epoch milliseconds",
        up: V8_UP,
        down: Some(V8_DOWN),
    },
    Migration {
        version: 9,
        description: "model timestamps as epoch milliseconds and task_models foreign keys",
        up: V9_UP,
        down: Some(V9_DOWN),
    },
    Migration {
        version: 10,
        description: "add alert disposition, resolution note, resolver and handling timeline",
        up: V10_UP,
        down: Some(V10_DOWN),
    },
    Migration {
        version: 11,
        description: "add custom role definitions for RBAC permission matrix and data scope",
        up: V11_UP,
        down: Some(V11_DOWN),
    },
    Migration {
        version: 12,
        description:
            "add hidden default root organization and clean dangling organization references",
        up: V12_UP,
        down: Some(V12_DOWN),
    },
];

/// 全部已知迁移（CLI `--status` 用于展示说明）。
pub fn migrations() -> &'static [Migration] {
    MIGRATIONS
}

/// 已应用的迁移行。
#[derive(Debug, Clone, FromRow)]
pub struct AppliedMigration {
    pub version: i64,
    pub applied_at: String,
    pub description: String,
}

/// 迁移后的 schema 状态。
#[derive(Debug, Clone)]
pub struct SchemaStatus {
    pub current_version: i64,
    pub latest_version: i64,
    pub applied: Vec<AppliedMigration>,
}

/// 升级到最新版本；常规启动入口。
pub async fn run_migrations(pool: &SqlitePool) -> Result<SchemaStatus> {
    run_migrations_to(pool, LATEST_VERSION).await
}

/// 升级到指定版本（含基线处理），供迁移 CLI 使用。
pub async fn run_migrations_to(pool: &SqlitePool, target: i64) -> Result<SchemaStatus> {
    if target < 1 {
        bail!("目标版本必须 >= 1（v1 为基线）");
    }
    if target > LATEST_VERSION {
        bail!("目标版本 {target} 超过最新版本 {LATEST_VERSION}");
    }

    ensure_version_table(pool).await?;
    let mut applied = load_applied(pool).await?;
    if applied.is_empty() {
        // 旧库（v3.0.0 及更早）与全新库走同一条基线路径：建表 + 补列 + 建索引，
        // 成功后立刻盖版本 1，之后只按版本递增执行增量，不会重复补列。
        db::create_schema(pool).await?;
        let now = fg_domain::time::fmt_db(fg_domain::time::now_beijing());
        sqlx::query(
            "INSERT INTO schema_migrations (version, applied_at, description) VALUES (?, ?, ?)",
        )
        .bind(1_i64)
        .bind(&now)
        .bind("baseline v3.0.0 schema")
        .execute(pool)
        .await
        .context("记录基线版本失败")?;
        tracing::info!("[DB] 基线迁移 v1 已应用（旧库结构已规范化）");
        applied = load_applied(pool).await?;
    }

    let current = applied.last().map(|m| m.version).unwrap_or(0);
    for migration in MIGRATIONS
        .iter()
        .copied()
        .filter(|m| m.version > current && m.version <= target)
    {
        apply_up(pool, &migration).await?;
    }

    Ok(build_status(load_applied(pool).await?))
}

/// 回滚到指定版本（含）。只对提供了 down 的迁移生效。
pub async fn migrate_down_to(pool: &SqlitePool, target: i64) -> Result<SchemaStatus> {
    if target < 1 {
        // 基线 down 需要 DROP 全部业务表，风险远大于收益；
        // 需要清空数据时请删除数据库文件，而不是靠迁移回滚。
        bail!("基线版本 v1 不可回滚（会删除全部业务表）；目标版本必须 >= 1");
    }

    ensure_version_table(pool).await?;
    let applied = load_applied(pool).await?;
    let current = applied.last().map(|m| m.version).unwrap_or(0);
    if target > current {
        bail!("目标版本 {target} 高于当前版本 {current}，请使用正向迁移");
    }

    for migration in MIGRATIONS
        .iter()
        .rev()
        .copied()
        .filter(|m| m.version > target && m.version <= current)
    {
        let Some(down) = migration.down else {
            bail!(
                "迁移 v{} 未提供回滚路径，无法回滚到 v{target}",
                migration.version
            );
        };
        // v8 需要整表重建并临时关闭外键，走专用连接完成，再单独删除版本行。
        if migration.version == 8 {
            apply_v8_down(pool).await?;
            sqlx::query("DELETE FROM schema_migrations WHERE version = ?")
                .bind(migration.version)
                .execute(pool)
                .await
                .with_context(|| format!("删除迁移版本 v{} 失败", migration.version))?;
            continue;
        }
        // v9 同样需要整表重建并临时关闭外键。
        if migration.version == 9 {
            apply_v9_down(pool).await?;
            sqlx::query("DELETE FROM schema_migrations WHERE version = ?")
                .bind(migration.version)
                .execute(pool)
                .await
                .with_context(|| format!("删除迁移版本 v{} 失败", migration.version))?;
            continue;
        }
        let mut tx = pool.begin().await?;
        for stmt in down {
            sqlx::query(stmt)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("回滚 v{} 执行失败: {stmt}", migration.version))?;
        }
        if migration.version == 3 {
            apply_v3_down(&mut tx).await?;
        }
        sqlx::query("DELETE FROM schema_migrations WHERE version = ?")
            .bind(migration.version)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("删除迁移版本 v{} 失败", migration.version))?;
        tx.commit().await?;
        tracing::info!("[DB] 已回滚迁移 v{}", migration.version);
    }

    Ok(build_status(load_applied(pool).await?))
}

/// 只读查看当前版本，不执行任何迁移（CLI `--status`）。
pub async fn current_status(pool: &SqlitePool) -> Result<SchemaStatus> {
    let applied = if table_exists(pool, "schema_migrations").await? {
        load_applied(pool).await?
    } else {
        Vec::new()
    };
    Ok(build_status(applied))
}

fn build_status(applied: Vec<AppliedMigration>) -> SchemaStatus {
    let current_version = applied.last().map(|m| m.version).unwrap_or(0);
    SchemaStatus {
        current_version,
        latest_version: LATEST_VERSION,
        applied,
    }
}

async fn apply_up(pool: &SqlitePool, migration: &Migration) -> Result<()> {
    // v3 需要整表重建，无法走通用 SQL 路径（见 apply_v3_up 说明）。
    if migration.version == 3 {
        return apply_v3_up(pool, migration).await;
    }
    // v7 需要 Rust 计算审计哈希链，DDL 与回填必须在同一事务内完成。
    if migration.version == 7 {
        return apply_v7_up(pool, migration).await;
    }
    // v8 需要整表重建并临时关闭外键，占专用连接执行。
    if migration.version == 8 {
        return apply_v8_up(pool, migration).await;
    }
    // v9 需要整表重建、清理孤儿绑定并补外键。
    if migration.version == 9 {
        return apply_v9_up(pool, migration).await;
    }
    let mut tx = pool.begin().await?;
    for stmt in migration.up {
        sqlx::query(stmt)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("迁移 v{} 执行失败: {stmt}", migration.version))?;
    }
    record_version(&mut tx, migration).await?;
    tx.commit().await?;
    tracing::info!(
        "[DB] 已应用迁移 v{}: {}",
        migration.version,
        migration.description
    );
    Ok(())
}

/// 回填旧主模型进 junction 表。
///
/// - 已有同 `(task_id, model_id)` 绑定时不重复插入；
/// - 任务已有其他绑定（数据异常）时新行用 `order_index = -1`，
///   保证旧主模型仍是 `ORDER BY order_index ASC` 的第一条。
const V3_BACKFILL_SQL: &str = r#"
INSERT INTO task_models
    (id, task_id, model_id, weight, per_class_thresholds, enabled_classes, order_index, created_at)
SELECT lower(hex(randomblob(16))), t.id, t.model_id, 1.0, '{}', '[]',
       CASE WHEN EXISTS (SELECT 1 FROM task_models tm WHERE tm.task_id = t.id) THEN -1 ELSE 0 END,
       datetime('now', '+8 hours')
FROM tasks t
WHERE t.model_id IS NOT NULL AND t.model_id <> ''
  AND NOT EXISTS (
      SELECT 1 FROM task_models tm WHERE tm.task_id = t.id AND tm.model_id = t.model_id
  )
"#;

/// 拷贝旧 `tasks` 数据到同构新表（列必须与 [`db::TASKS_COLUMNS`] 一致）。
const V3_COPY_SQL: &str = r#"
INSERT INTO tasks_new
    (id, user_id, name, task_type, input_types, source_path, source_type, description,
     status, progress, error_msg, detection_config, use_gpu, has_history,
     cumulative_running_seconds, session_start_time, resolution_width, resolution_height,
     first_session_start_time, session_count, created_at, updated_at)
SELECT
    id, user_id, name, task_type, input_types, source_path, source_type, description,
    status, progress, error_msg, detection_config, use_gpu, has_history,
    cumulative_running_seconds, session_start_time, resolution_width, resolution_height,
    first_session_start_time, session_count, created_at, updated_at
FROM tasks
"#;

/// 回滚：用主模型（`order_index` 最小）回填加回的 `tasks.model_id`。
const V3_RESTORE_SQL: &str = r#"
UPDATE tasks SET model_id = COALESCE(
    (SELECT tm.model_id FROM task_models tm WHERE tm.task_id = tasks.id
      ORDER BY tm.order_index ASC LIMIT 1),
    model_id
)
"#;

const IX_TASKS_USER_ID: &str = "CREATE INDEX IF NOT EXISTS ix_tasks_user_id ON tasks(user_id)";
const IX_TASK_MODELS_MODEL_ID: &str =
    "CREATE INDEX IF NOT EXISTS ix_task_models_model_id ON task_models(model_id)";

/// v3 正向迁移：先回填再删除 `tasks.model_id`。
///
/// 不能直接 `ALTER TABLE tasks DROP COLUMN model_id`：该列声明了外键，
/// SQLite 的 DROP COLUMN 不允许删除参与外键约束的列，只能整表重建（12 步
/// 流程的精简版）。重建包含 `DROP TABLE tasks`，子表有数据时必须关闭外键；
/// `PRAGMA foreign_keys` 只能在事务外切换且必须与事务共用同一连接，
/// 因此这里显式占用一条连接，而不是走 `pool.begin()`。
async fn apply_v3_up(pool: &SqlitePool, migration: &Migration) -> Result<()> {
    let mut conn = pool.acquire().await.context("v3 迁移获取连接失败")?;

    if !table_has_column(&mut conn, "tasks", "model_id").await? {
        // 全新库的基线已不含该列；重复执行同理，只补索引与版本记录。
        let mut tx = conn.begin().await?;
        sqlx::query(IX_TASK_MODELS_MODEL_ID)
            .execute(&mut *tx)
            .await
            .context("v3 迁移创建 task_models.model_id 索引失败")?;
        record_version(&mut tx, migration).await?;
        tx.commit().await?;
        tracing::info!(
            "[DB] 已应用迁移 v{}: {}",
            migration.version,
            migration.description
        );
        return Ok(());
    }

    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .context("v3 迁移关闭外键失败")?;

    let outcome = async {
        let mut tx = conn.begin().await?;
        sqlx::query(V3_BACKFILL_SQL)
            .execute(&mut *tx)
            .await
            .context("v3 迁移回填 task_models 失败")?;
        sqlx::query(&db::tasks_table_sql("tasks_new"))
            .execute(&mut *tx)
            .await
            .context("v3 迁移创建 tasks_new 失败")?;
        sqlx::query(V3_COPY_SQL)
            .execute(&mut *tx)
            .await
            .context("v3 迁移拷贝 tasks 数据失败")?;
        sqlx::query("DROP TABLE tasks")
            .execute(&mut *tx)
            .await
            .context("v3 迁移删除旧 tasks 表失败")?;
        sqlx::query("ALTER TABLE tasks_new RENAME TO tasks")
            .execute(&mut *tx)
            .await
            .context("v3 迁移重命名 tasks_new 失败")?;
        for stmt in [IX_TASKS_USER_ID, IX_TASK_MODELS_MODEL_ID] {
            sqlx::query(stmt)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("v3 迁移重建索引失败: {stmt}"))?;
        }
        record_version(&mut tx, migration).await?;
        tx.commit().await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    // 无论成败都要恢复外键开关，否则该连接回到池里会影响后续业务。
    if let Err(err) = sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
    {
        tracing::error!("[DB] v3 迁移后恢复外键开关失败: {err}");
    }
    outcome?;

    tracing::info!(
        "[DB] 已应用迁移 v{}: {}",
        migration.version,
        migration.description
    );
    Ok(())
}

/// v3 回滚：加回 `tasks.model_id` 并用主模型回填。
///
/// 回滚出的列不带外键约束（SQLite 不支持给已有表补外键），但值语义与旧版
/// 一致，足够让旧代码继续读取；真正的“回退到旧版本”应使用旧二进制。
async fn apply_v3_down(tx: &mut Transaction<'_, sqlx::Sqlite>) -> Result<()> {
    if !table_has_column(tx, "tasks", "model_id").await? {
        sqlx::query("ALTER TABLE tasks ADD COLUMN model_id TEXT NOT NULL DEFAULT ''")
            .execute(&mut **tx)
            .await
            .context("回滚 v3：加回 tasks.model_id 失败")?;
    }
    sqlx::query(V3_RESTORE_SQL)
        .execute(&mut **tx)
        .await
        .context("回滚 v3：回填主模型失败")?;
    sqlx::query("CREATE INDEX IF NOT EXISTS ix_tasks_model_id ON tasks(model_id)")
        .execute(&mut **tx)
        .await
        .context("回滚 v3：重建 ix_tasks_model_id 失败")?;
    Ok(())
}

/// v7 正向迁移：建表/加列 → 回填任务组织 → 回填审计哈希链，全程单事务。
///
/// 回填顺序固定为 `occurred_at_ms, id`，与链路校验口径一致；回填失败整体回滚，
/// 不会出现“版本号推进了但链没补齐”的半成品。
async fn apply_v7_up(pool: &SqlitePool, migration: &Migration) -> Result<()> {
    let mut tx = pool.begin().await?;
    for stmt in migration.up {
        sqlx::query(stmt)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("迁移 v7 执行失败: {stmt}"))?;
    }

    // 任务数据范围：只能从属主的组织归属推导，用户没有组织时保持空串。
    backfill_task_org(&mut tx).await?;

    backfill_audit_chain_sqlite(&mut tx).await?;

    record_version(&mut tx, migration).await?;
    tx.commit().await?;
    tracing::info!(
        "[DB] 已应用迁移 v{}: {}",
        migration.version,
        migration.description
    );
    Ok(())
}

/// v8 正向迁移：在单事务内重建所有含时间列的表。
///
/// 外键需要暂时关闭（重建会 DROP 父表），`PRAGMA foreign_keys` 只能在事务外
/// 切换且必须与事务共用同一条连接，因此这里独占一条连接；无论成败都恢复开关。
async fn apply_v8_up(pool: &SqlitePool, migration: &Migration) -> Result<()> {
    apply_v8_rebuild(pool, true, Some(migration)).await?;
    tracing::info!(
        "[DB] 已应用迁移 v{}: {}",
        migration.version,
        migration.description
    );
    Ok(())
}

/// v8 回滚：把 epoch 毫秒还原成旧的无偏移北京时间字符串。
async fn apply_v8_down(pool: &SqlitePool) -> Result<()> {
    apply_v8_rebuild(pool, false, None).await?;
    tracing::info!("[DB] 已回滚迁移 v{}", 8);
    Ok(())
}

/// 统一的重建执行器；`record` 为 `Some` 时在同一事务内记录版本。
async fn apply_v8_rebuild(pool: &SqlitePool, up: bool, record: Option<&Migration>) -> Result<()> {
    let mut conn = pool.acquire().await.context("v8 迁移获取连接失败")?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .context("v8 迁移关闭外键失败")?;

    let outcome = async {
        let mut tx = conn.begin().await?;
        for table in V8_TABLES {
            let body = if up { table.body_up } else { table.body_down };
            let create = format!("CREATE TABLE {t}__v8 ({body})", t = table.name);
            sqlx::query(&create)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("v8 迁移创建 {}__v8 失败", table.name))?;
            let copy = v8_copy_sql(table, up);
            sqlx::query(&copy)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("v8 迁移拷贝 {} 数据失败", table.name))?;
            sqlx::query(&format!("DROP TABLE {}", table.name))
                .execute(&mut *tx)
                .await
                .with_context(|| format!("v8 迁移删除旧表 {} 失败", table.name))?;
            sqlx::query(&format!(
                "ALTER TABLE {t}__v8 RENAME TO {t}",
                t = table.name
            ))
            .execute(&mut *tx)
            .await
            .with_context(|| format!("v8 迁移重命名 {} 失败", table.name))?;
            for stmt in table.indexes {
                sqlx::query(stmt)
                    .execute(&mut *tx)
                    .await
                    .with_context(|| format!("v8 迁移重建索引失败: {stmt}"))?;
            }
        }

        // 重建会同时搬运外键列，必须在记录版本前确认没有悬空引用。
        let violations = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&mut *tx)
            .await
            .context("v8 迁移外键检查失败")?;
        if !violations.is_empty() {
            bail!("v8 迁移后发现 {} 条外键违规，已回滚", violations.len());
        }

        if let Some(migration) = record {
            record_version(&mut tx, migration).await?;
        }
        tx.commit().await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    // 无论成败都要恢复外键开关，否则该连接回到池里会影响后续业务。
    if let Err(err) = sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
    {
        tracing::error!("[DB] v8 迁移后恢复外键开关失败: {err}");
    }
    outcome
}

/// v9 正向迁移：清理孤儿绑定 → 重建 `detection_models` / `task_models`。
///
/// 外键需要暂时关闭（重建会 DROP 父表），`PRAGMA foreign_keys` 只能在事务外
/// 切换且必须与事务共用同一条连接，因此这里独占一条连接；无论成败都恢复开关。
async fn apply_v9_up(pool: &SqlitePool, migration: &Migration) -> Result<()> {
    apply_v9_rebuild(pool, true, Some(migration)).await?;
    tracing::info!(
        "[DB] 已应用迁移 v{}: {}",
        migration.version,
        migration.description
    );
    Ok(())
}

/// v9 回滚：去掉外键并把模型时间还原成旧的无偏移北京时间字符串。
async fn apply_v9_down(pool: &SqlitePool) -> Result<()> {
    apply_v9_rebuild(pool, false, None).await?;
    tracing::info!("[DB] 已回滚迁移 v{}", 9);
    Ok(())
}

/// 统一的重建执行器；`record` 为 `Some` 时在同一事务内记录版本。
async fn apply_v9_rebuild(pool: &SqlitePool, up: bool, record: Option<&Migration>) -> Result<()> {
    let mut conn = pool.acquire().await.context("v9 迁移获取连接失败")?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .context("v9 迁移关闭外键失败")?;

    let outcome = async {
        let mut tx = conn.begin().await?;

        if up {
            // 先把指向不存在模型/任务的绑定删掉，否则补外键时检查必然失败。
            let orphan_models = sqlx::query(
                "DELETE FROM task_models WHERE model_id NOT IN (SELECT id FROM detection_models)",
            )
            .execute(&mut *tx)
            .await
            .context("v9 迁移清理孤儿模型绑定失败")?
            .rows_affected();
            let orphan_tasks =
                sqlx::query("DELETE FROM task_models WHERE task_id NOT IN (SELECT id FROM tasks)")
                    .execute(&mut *tx)
                    .await
                    .context("v9 迁移清理孤儿任务绑定失败")?
                    .rows_affected();
            if orphan_models + orphan_tasks > 0 {
                tracing::warn!(
                    "[DB] v9 迁移清理 {} 条孤儿 task_models 绑定（模型 {} / 任务 {}）",
                    orphan_models + orphan_tasks,
                    orphan_models,
                    orphan_tasks
                );
            }

            // 模型表先重建，任务绑定随后引用新表。
            let model_copy = format!(
                "INSERT INTO detection_models__v9 ({cols}) SELECT \
                 id, user_id, name, format, input_types, file_path, description, status, \
                 label_config, default_threshold, class_names, {created} FROM detection_models",
                cols = V9_DETECTION_MODELS_COLUMNS,
                created = v8_up_expr("created_at", false)
            );
            v9_rebuild_table(
                &mut tx,
                "detection_models",
                V9_DETECTION_MODELS_BODY_UP,
                &model_copy,
                V9_DETECTION_MODELS_INDEXES,
            )
            .await?;

            let task_model_copy = format!(
                "INSERT INTO task_models__v9 ({cols}) SELECT {cols} FROM task_models",
                cols = V9_TASK_MODELS_COLUMNS
            );
            v9_rebuild_table(
                &mut tx,
                "task_models",
                V9_TASK_MODELS_BODY_UP,
                &task_model_copy,
                V9_TASK_MODELS_INDEXES,
            )
            .await?;
        } else {
            // 回滚顺序与正向相反：先去掉引用，再还原模型时间格式。
            let task_model_copy = format!(
                "INSERT INTO task_models__v9 ({cols}) SELECT {cols} FROM task_models",
                cols = V9_TASK_MODELS_COLUMNS
            );
            v9_rebuild_table(
                &mut tx,
                "task_models",
                V9_TASK_MODELS_BODY_DOWN,
                &task_model_copy,
                V9_TASK_MODELS_INDEXES,
            )
            .await?;

            let model_copy = format!(
                "INSERT INTO detection_models__v9 ({cols}) SELECT \
                 id, user_id, name, format, input_types, file_path, description, status, \
                 label_config, default_threshold, class_names, {created} FROM detection_models",
                cols = V9_DETECTION_MODELS_COLUMNS,
                created = v8_down_expr("created_at", false)
            );
            v9_rebuild_table(
                &mut tx,
                "detection_models",
                V9_DETECTION_MODELS_BODY_DOWN,
                &model_copy,
                V9_DETECTION_MODELS_INDEXES,
            )
            .await?;
        }

        // 重建会搬运外键列，必须在记录版本前确认没有悬空引用。
        let violations = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&mut *tx)
            .await
            .context("v9 迁移外键检查失败")?;
        if !violations.is_empty() {
            bail!("v9 迁移后发现 {} 条外键违规，已回滚", violations.len());
        }

        if let Some(migration) = record {
            record_version(&mut tx, migration).await?;
        }
        tx.commit().await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    // 无论成败都要恢复外键开关，否则该连接回到池里会影响后续业务。
    if let Err(err) = sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
    {
        tracing::error!("[DB] v9 迁移后恢复外键开关失败: {err}");
    }
    outcome
}

/// 重建单张表：建 `__v9` → 拷贝 → 删旧表 → 改名 → 重建索引。
async fn v9_rebuild_table(
    tx: &mut Transaction<'_, sqlx::Sqlite>,
    table: &str,
    body: &str,
    copy_sql: &str,
    indexes: &[&str],
) -> Result<()> {
    sqlx::query(&format!("CREATE TABLE {table}__v9 ({body})"))
        .execute(&mut **tx)
        .await
        .with_context(|| format!("v9 迁移创建 {table}__v9 失败"))?;
    sqlx::query(copy_sql)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("v9 迁移拷贝 {table} 数据失败"))?;
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&mut **tx)
        .await
        .with_context(|| format!("v9 迁移删除旧表 {table} 失败"))?;
    sqlx::query(&format!("ALTER TABLE {table}__v9 RENAME TO {table}"))
        .execute(&mut **tx)
        .await
        .with_context(|| format!("v9 迁移重命名 {table} 失败"))?;
    for stmt in indexes {
        sqlx::query(stmt)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("v9 迁移重建索引失败: {stmt}"))?;
    }
    Ok(())
}

/// 把任务的 `org_id` 从属主用户的组织归属回填（仅补空值）。
///
/// 独立成函数便于单测直接验证回填 SQL，而不必伪造“旧库已有 org 列”的中间态。
async fn backfill_task_org(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::query(
        "UPDATE tasks SET org_id = COALESCE(\
            (SELECT u.org_id FROM users u WHERE u.id = tasks.user_id), '') \
         WHERE org_id = ''",
    )
    .execute(&mut *conn)
    .await
    .context("迁移 v7 回填任务组织失败")?;
    Ok(())
}

/// 把旧审计行按时间顺序补进哈希链（SQLite）。已具备链字段的行不重复处理。
async fn backfill_audit_chain_sqlite(tx: &mut Transaction<'_, sqlx::Sqlite>) -> Result<()> {
    use fg_contracts::audit_chain::{next_link, AuditLink};

    let rows = sqlx::query_as::<_, AuditBackfillRow>(
        "SELECT id, occurred_at_ms, user_id, username, action, resource, detail, ip, result \
         FROM audit_logs ORDER BY occurred_at_ms ASC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await
    .context("v7 回填审计链：读取旧审计失败")?;

    let mut prev: Option<AuditLink> = None;
    for (seq, row) in rows.into_iter().enumerate() {
        let seq = seq as u64;
        let link = next_link(prev.as_ref(), seq, row.occurred_at_ms, &row.payload());
        sqlx::query(
            "UPDATE audit_logs SET seq = ?, prev_hash = ?, hash = ?, entry_digest = ? WHERE id = ?",
        )
        .bind(link.seq as i64)
        .bind(&link.prev_hash)
        .bind(&link.hash)
        .bind(&link.entry_digest)
        .bind(&row.id)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("v7 回填审计链：更新 {} 失败", row.id))?;
        prev = Some(link);
    }
    Ok(())
}

/// 读取表结构判断列是否存在；表不存在时 `PRAGMA table_info` 返回空集。
async fn table_has_column(conn: &mut SqliteConnection, table: &str, column: &str) -> Result<bool> {
    use sqlx::Row;
    let rows = sqlx::query(&format!("PRAGMA table_info({table})"))
        .fetch_all(&mut *conn)
        .await
        .with_context(|| format!("读取表结构失败: {table}"))?;
    Ok(rows
        .iter()
        .any(|row| row.try_get::<String, _>("name").ok().as_deref() == Some(column)))
}

async fn record_version(conn: &mut SqliteConnection, migration: &Migration) -> Result<()> {
    let now = fg_domain::time::fmt_db(fg_domain::time::now_beijing());
    sqlx::query(
        "INSERT INTO schema_migrations (version, applied_at, description) VALUES (?, ?, ?)",
    )
    .bind(migration.version)
    .bind(&now)
    .bind(migration.description)
    .execute(&mut *conn)
    .await
    .with_context(|| format!("记录迁移 v{} 失败", migration.version))?;
    Ok(())
}

async fn ensure_version_table(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL,
            description TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await
    .context("创建 schema_migrations 失败")?;
    Ok(())
}

async fn load_applied(pool: &SqlitePool) -> Result<Vec<AppliedMigration>> {
    Ok(sqlx::query_as::<_, AppliedMigration>(
        "SELECT version, applied_at, description FROM schema_migrations ORDER BY version ASC",
    )
    .fetch_all(pool)
    .await?)
}

async fn table_exists(pool: &SqlitePool, name: &str) -> Result<bool> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?")
            .bind(name)
            .fetch_optional(pool)
            .await?;
    Ok(row.is_some())
}

// ---------------------------------------------------------------- PostgreSQL
//
// 中心版的结构演进与 SQLite 版本表共用版本号语义，但实现方式不同：
// - 新库直接按 v5 结构一次建全（`CREATE TABLE IF NOT EXISTS` 幂等）；
// - 已有库通过 `ALTER TABLE ... ADD COLUMN IF NOT EXISTS` 补齐后补列；
// - 版本日志补齐到最新，`migrations()` / `LATEST_VERSION` 在两种后端一致。
//
// 时间列与 SQLite 一致存 BIGINT（UTC epoch 毫秒），数值列用 BIGINT / DOUBLE PRECISION，
// SQLite 的 BOOLEAN 列（use_gpu / has_history）在 PG 侧同样用 BIGINT 保存 0/1，
// 使两种后端的绑定值与 `models::TaskRow` 完全一致。
//
// 注意：fg-store 的 PG 迁移是 tasks/检测表结构的唯一事实源。不要让其他模块
// （如 `fg-infra::postgres::ensure_schema`）在同一数据库上另行建表，否则
// `IF NOT EXISTS` 会保留先建的类型定义，导致绑定类型不匹配。

/// PostgreSQL 结构（v5）与索引；幂等执行。
#[cfg(feature = "postgres")]
static PG_SCHEMA: &[&str] = &[
    r#"CREATE TABLE IF NOT EXISTS users (
        id TEXT PRIMARY KEY,
        username TEXT NOT NULL UNIQUE,
        password_hash TEXT NOT NULL,
        created_at BIGINT,
        org_id TEXT NOT NULL DEFAULT '',
        roles TEXT NOT NULL DEFAULT 'system_admin'
    )"#,
    r#"CREATE TABLE IF NOT EXISTS detection_models (
        id TEXT PRIMARY KEY,
        user_id TEXT NOT NULL REFERENCES users(id),
        name TEXT NOT NULL,
        format TEXT NOT NULL,
        input_types TEXT NOT NULL,
        file_path TEXT NOT NULL,
        description TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL,
        label_config TEXT,
        default_threshold DOUBLE PRECISION NOT NULL DEFAULT 0.25,
        class_names TEXT NOT NULL DEFAULT '[]',
        created_at BIGINT NOT NULL DEFAULT 0
    )"#,
    r#"CREATE TABLE IF NOT EXISTS tasks (
        id TEXT PRIMARY KEY,
        user_id TEXT NOT NULL REFERENCES users(id),
        name TEXT NOT NULL,
        task_type TEXT NOT NULL,
        input_types TEXT NOT NULL,
        source_path TEXT NOT NULL DEFAULT '',
        source_type TEXT NOT NULL,
        description TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL DEFAULT 'pending',
        progress BIGINT NOT NULL DEFAULT 0,
        error_msg TEXT NOT NULL DEFAULT '',
        detection_config TEXT NOT NULL DEFAULT '{}',
        use_gpu BIGINT NOT NULL DEFAULT 0,
        has_history BIGINT NOT NULL DEFAULT 0,
        cumulative_running_seconds DOUBLE PRECISION NOT NULL DEFAULT 0.0,
        session_start_time BIGINT,
        resolution_width BIGINT,
        resolution_height BIGINT,
        first_session_start_time BIGINT,
        session_count BIGINT NOT NULL DEFAULT 0,
        config_version BIGINT NOT NULL DEFAULT 0,
        org_id TEXT NOT NULL DEFAULT '',
        tenant_id TEXT NOT NULL DEFAULT '',
        session_id TEXT NOT NULL DEFAULT '',
        session_owner TEXT NOT NULL DEFAULT '',
        created_at BIGINT,
        updated_at BIGINT
    )"#,
    r#"CREATE TABLE IF NOT EXISTS task_models (
        id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        weight DOUBLE PRECISION NOT NULL DEFAULT 1.0,
        per_class_thresholds TEXT NOT NULL DEFAULT '{}',
        enabled_classes TEXT NOT NULL DEFAULT '[]',
        order_index BIGINT NOT NULL DEFAULT 0,
        created_at BIGINT,
        CONSTRAINT fk_task_models_task FOREIGN KEY (task_id)
            REFERENCES tasks(id) ON DELETE CASCADE,
        CONSTRAINT fk_task_models_model FOREIGN KEY (model_id)
            REFERENCES detection_models(id) ON DELETE RESTRICT
    )"#,
    r#"CREATE TABLE IF NOT EXISTS detection_records (
        id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL REFERENCES tasks(id),
        class_name TEXT NOT NULL,
        confidence DOUBLE PRECISION NOT NULL,
        box TEXT NOT NULL DEFAULT '[]',
        detected_at BIGINT,
        abs_ms BIGINT,
        media_pts_ms BIGINT,
        model_id TEXT NOT NULL DEFAULT '',
        model_version TEXT NOT NULL DEFAULT '',
        modality TEXT NOT NULL DEFAULT '',
        backend TEXT NOT NULL DEFAULT '',
        output_kind TEXT NOT NULL DEFAULT 'bbox'
    )"#,
    r#"CREATE TABLE IF NOT EXISTS detection_events (
        id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL REFERENCES tasks(id),
        track_id BIGINT NOT NULL,
        event_type TEXT NOT NULL,
        class_name TEXT NOT NULL,
        confidence DOUBLE PRECISION NOT NULL,
        box TEXT NOT NULL DEFAULT '[]',
        entered_at BIGINT,
        left_at BIGINT,
        duration_ms BIGINT NOT NULL DEFAULT 0,
        max_confidence DOUBLE PRECISION NOT NULL DEFAULT 0.0,
        avg_confidence DOUBLE PRECISION NOT NULL DEFAULT 0.0,
        update_count BIGINT NOT NULL DEFAULT 0,
        model_id TEXT NOT NULL DEFAULT '',
        model_version TEXT NOT NULL DEFAULT '',
        modality TEXT NOT NULL DEFAULT '',
        backend TEXT NOT NULL DEFAULT '',
        output_kind TEXT NOT NULL DEFAULT 'bbox',
        models TEXT NOT NULL DEFAULT ''
    )"#,
    r#"CREATE TABLE IF NOT EXISTS results (
        id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL UNIQUE REFERENCES tasks(id),
        result_path TEXT NOT NULL DEFAULT '',
        detections TEXT NOT NULL DEFAULT '[]',
        created_at BIGINT
    )"#,
    r#"CREATE TABLE IF NOT EXISTS audit_logs (
        id TEXT PRIMARY KEY,
        occurred_at_ms BIGINT NOT NULL,
        user_id TEXT NOT NULL,
        username TEXT NOT NULL,
        action TEXT NOT NULL,
        resource TEXT NOT NULL,
        detail TEXT NOT NULL DEFAULT '',
        ip TEXT NOT NULL DEFAULT '',
        result TEXT NOT NULL DEFAULT 'success',
        seq BIGINT NOT NULL DEFAULT 0,
        prev_hash TEXT NOT NULL DEFAULT '',
        hash TEXT NOT NULL DEFAULT '',
        entry_digest TEXT NOT NULL DEFAULT ''
    )"#,
    r#"CREATE TABLE IF NOT EXISTS organizations (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        parent_id TEXT NOT NULL DEFAULT '',
        tenant_id TEXT NOT NULL DEFAULT '',
        created_at BIGINT NOT NULL
    )"#,
    r#"CREATE TABLE IF NOT EXISTS audit_chain_anchors (
        id BIGSERIAL PRIMARY KEY,
        seq BIGINT NOT NULL,
        hash TEXT NOT NULL,
        created_at_ms BIGINT NOT NULL
    )"#,
    r#"CREATE TABLE IF NOT EXISTS rule_definitions (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        enabled BIGINT NOT NULL DEFAULT 1,
        config_json TEXT NOT NULL,
        created_at BIGINT NOT NULL,
        updated_at BIGINT NOT NULL
    )"#,
    r#"CREATE TABLE IF NOT EXISTS alerts (
        id TEXT PRIMARY KEY,
        dedupe_key TEXT NOT NULL,
        rule_id TEXT NOT NULL,
        task_id TEXT NOT NULL,
        severity TEXT NOT NULL,
        status TEXT NOT NULL,
        created_at_ms BIGINT NOT NULL,
        updated_at_ms BIGINT NOT NULL,
        escalation_level BIGINT NOT NULL DEFAULT 0,
        hit_count BIGINT NOT NULL DEFAULT 1,
        evidence_json TEXT NOT NULL DEFAULT '[]',
        acked_by TEXT NOT NULL DEFAULT '',
        resolved_at_ms BIGINT NOT NULL DEFAULT 0,
        disposition TEXT NOT NULL DEFAULT '',
        resolution_note TEXT NOT NULL DEFAULT '',
        resolved_by TEXT NOT NULL DEFAULT '',
        ack_at_ms BIGINT NOT NULL DEFAULT 0,
        timeline_json TEXT NOT NULL DEFAULT '[]'
    )"#,
    // 旧库补列（与 SQLite v3/v4/v5 增量对齐），全部幂等。
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS description TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS detection_config TEXT NOT NULL DEFAULT '{}'",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS use_gpu BIGINT NOT NULL DEFAULT 0",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS has_history BIGINT NOT NULL DEFAULT 0",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS cumulative_running_seconds DOUBLE PRECISION NOT NULL DEFAULT 0.0",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS session_start_time BIGINT",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS resolution_width BIGINT",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS resolution_height BIGINT",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS first_session_start_time BIGINT",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS session_count BIGINT NOT NULL DEFAULT 0",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS config_version BIGINT NOT NULL DEFAULT 0",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS org_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS tenant_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS session_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS session_owner TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE users ADD COLUMN IF NOT EXISTS org_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE users ADD COLUMN IF NOT EXISTS roles TEXT NOT NULL DEFAULT 'system_admin'",
    "ALTER TABLE alerts ADD COLUMN IF NOT EXISTS disposition TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE alerts ADD COLUMN IF NOT EXISTS resolution_note TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE alerts ADD COLUMN IF NOT EXISTS resolved_by TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE alerts ADD COLUMN IF NOT EXISTS ack_at_ms BIGINT NOT NULL DEFAULT 0",
    "ALTER TABLE alerts ADD COLUMN IF NOT EXISTS timeline_json TEXT NOT NULL DEFAULT '[]'",
    "ALTER TABLE audit_logs ADD COLUMN IF NOT EXISTS seq BIGINT NOT NULL DEFAULT 0",
    "ALTER TABLE audit_logs ADD COLUMN IF NOT EXISTS prev_hash TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE audit_logs ADD COLUMN IF NOT EXISTS hash TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE audit_logs ADD COLUMN IF NOT EXISTS entry_digest TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_records ADD COLUMN IF NOT EXISTS model_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_records ADD COLUMN IF NOT EXISTS model_version TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_records ADD COLUMN IF NOT EXISTS modality TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_records ADD COLUMN IF NOT EXISTS backend TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_records ADD COLUMN IF NOT EXISTS output_kind TEXT NOT NULL DEFAULT 'bbox'",
    "ALTER TABLE detection_events ADD COLUMN IF NOT EXISTS model_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_events ADD COLUMN IF NOT EXISTS model_version TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_events ADD COLUMN IF NOT EXISTS modality TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_events ADD COLUMN IF NOT EXISTS backend TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE detection_events ADD COLUMN IF NOT EXISTS output_kind TEXT NOT NULL DEFAULT 'bbox'",
    "ALTER TABLE detection_events ADD COLUMN IF NOT EXISTS models TEXT NOT NULL DEFAULT ''",
    // 索引与 SQLite 基线一致。
    "CREATE INDEX IF NOT EXISTS ix_users_username ON users(username)",
    "CREATE INDEX IF NOT EXISTS ix_detection_models_user_id ON detection_models(user_id)",
    "CREATE INDEX IF NOT EXISTS ix_tasks_user_id ON tasks(user_id)",
    "CREATE INDEX IF NOT EXISTS ix_task_models_task_id ON task_models(task_id)",
    "CREATE INDEX IF NOT EXISTS ix_task_models_model_id ON task_models(model_id)",
    "CREATE INDEX IF NOT EXISTS ix_detection_records_task_id ON detection_records(task_id)",
    "CREATE INDEX IF NOT EXISTS ix_detection_records_detected_at ON detection_records(detected_at)",
    "CREATE INDEX IF NOT EXISTS ix_detection_records_media_pts ON detection_records(media_pts_ms)",
    "CREATE INDEX IF NOT EXISTS ix_detection_records_task_abs ON detection_records(task_id, abs_ms)",
    "CREATE INDEX IF NOT EXISTS ix_detection_records_task_detected ON detection_records(task_id, detected_at)",
    "CREATE INDEX IF NOT EXISTS ix_detection_events_task_id ON detection_events(task_id)",
    "CREATE INDEX IF NOT EXISTS ix_detection_events_entered_at ON detection_events(entered_at)",
    "CREATE INDEX IF NOT EXISTS ix_detection_events_task_entered ON detection_events(task_id, entered_at)",
    "CREATE INDEX IF NOT EXISTS ix_audit_logs_occurred_at ON audit_logs(occurred_at_ms)",
    "CREATE INDEX IF NOT EXISTS ix_audit_logs_seq ON audit_logs(seq)",
    "CREATE INDEX IF NOT EXISTS ix_audit_chain_anchors_seq ON audit_chain_anchors(seq)",
    "CREATE INDEX IF NOT EXISTS ix_organizations_parent ON organizations(parent_id)",
    "CREATE INDEX IF NOT EXISTS ix_organizations_tenant ON organizations(tenant_id)",
    "CREATE INDEX IF NOT EXISTS ix_tasks_org_id ON tasks(org_id)",
    "CREATE INDEX IF NOT EXISTS ix_tasks_tenant_id ON tasks(tenant_id)",
    "CREATE INDEX IF NOT EXISTS ix_tasks_session_owner ON tasks(session_owner)",
    "CREATE INDEX IF NOT EXISTS ix_alerts_task_created ON alerts(task_id, created_at_ms)",
    "CREATE INDEX IF NOT EXISTS ix_alerts_status ON alerts(status)",
    "CREATE INDEX IF NOT EXISTS ix_alerts_rule_id ON alerts(rule_id)",
    "CREATE INDEX IF NOT EXISTS ix_rule_definitions_enabled ON rule_definitions(enabled)",
];

/// PostgreSQL v9：把 `task_models` 的两端外键统一成带级联语义的命名约束。
///
/// 旧库的内联外键（`task_models_task_id_fkey` / `task_models_model_id_fkey`）
/// 没有 `ON DELETE` 行为，先删除再用 `IF NOT EXISTS` 补齐命名约束，
/// 因而重复执行只做检查、不再改动结构。
#[cfg(feature = "postgres")]
const PG_V9_TASK_MODELS_FK_SQL: &str = r#"
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_constraint c
        JOIN pg_class t ON t.oid = c.conrelid
        WHERE t.relname = 'task_models' AND c.conname = 'task_models_task_id_fkey'
    ) THEN
        ALTER TABLE task_models DROP CONSTRAINT task_models_task_id_fkey;
    END IF;
    IF EXISTS (
        SELECT 1 FROM pg_constraint c
        JOIN pg_class t ON t.oid = c.conrelid
        WHERE t.relname = 'task_models' AND c.conname = 'task_models_model_id_fkey'
    ) THEN
        ALTER TABLE task_models DROP CONSTRAINT task_models_model_id_fkey;
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint c
        JOIN pg_class t ON t.oid = c.conrelid
        WHERE t.relname = 'task_models' AND c.conname = 'fk_task_models_task'
    ) THEN
        ALTER TABLE task_models ADD CONSTRAINT fk_task_models_task
            FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE;
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint c
        JOIN pg_class t ON t.oid = c.conrelid
        WHERE t.relname = 'task_models' AND c.conname = 'fk_task_models_model'
    ) THEN
        ALTER TABLE task_models ADD CONSTRAINT fk_task_models_model
            FOREIGN KEY (model_id) REFERENCES detection_models(id) ON DELETE RESTRICT;
    END IF;
END $$;
"#;

/// PostgreSQL 迁移入口：建结构并把版本日志补齐到最新。
///
/// 与 SQLite 的差异：PG 新库直接落 v5 结构（无 v3 整表重建需求），随后把
/// v1..=LATEST_VERSION 的版本行补齐；已有库重复执行只做幂等 `CREATE/ALTER`。
#[cfg(feature = "postgres")]
pub async fn run_migrations_pg(pool: &sqlx::PgPool) -> Result<SchemaStatus> {
    // 多进程/多测试并发启动时，CREATE TABLE IF NOT EXISTS 仍可能在系统目录层冲突
    // （pg_type_typname_nsp_index）。用事务级 advisory lock 串行化整个迁移；
    // 锁随事务提交/回滚释放，连接异常断开时也会自动释放。
    let mut lock_tx = pool.begin().await.context("开启迁移锁事务失败")?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(PG_MIGRATION_LOCK_KEY)
        .execute(&mut *lock_tx)
        .await
        .context("获取 PostgreSQL 迁移 advisory lock 失败")?;

    let result = run_migrations_pg_locked(pool).await;
    lock_tx.commit().await.context("提交迁移锁事务失败")?;
    result
}

/// 迁移串行化用的 advisory lock key（与审计链 key 不重叠）。
#[cfg(feature = "postgres")]
const PG_MIGRATION_LOCK_KEY: i64 = 0x4647_4D49_4752_0001;

#[cfg(feature = "postgres")]
async fn run_migrations_pg_locked(pool: &sqlx::PgPool) -> Result<SchemaStatus> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version BIGINT PRIMARY KEY,
            applied_at TEXT NOT NULL,
            description TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await
    .context("创建 schema_migrations 失败")?;

    for stmt in PG_SCHEMA {
        sqlx::query(stmt)
            .execute(pool)
            .await
            .with_context(|| format!("PostgreSQL 建表/建索引失败: {stmt}"))?;
    }

    // v8：已有库的时间列可能还是 TEXT，按“无偏移北京时间”幂等转成 BIGINT。
    convert_pg_text_times(pool).await?;

    // v9：先清理孤儿绑定，再确保 task_models 两端外键带预期级联语义（幂等）。
    let orphan = sqlx::query(
        "DELETE FROM task_models WHERE model_id NOT IN (SELECT id FROM detection_models) \
         OR task_id NOT IN (SELECT id FROM tasks)",
    )
    .execute(pool)
    .await
    .context("PostgreSQL v9 清理孤儿 task_models 失败")?
    .rows_affected();
    if orphan > 0 {
        tracing::warn!("[DB] PostgreSQL v9 清理 {orphan} 条孤儿 task_models 绑定");
    }
    sqlx::query(PG_V9_TASK_MODELS_FK_SQL)
        .execute(pool)
        .await
        .context("PostgreSQL v9 建立 task_models 外键失败")?;

    // v7 回填：旧库的组织归属与审计哈希链。全部幂等，可重复执行。
    sqlx::query(
        "UPDATE tasks SET org_id = COALESCE(\
            (SELECT u.org_id FROM users u WHERE u.id = tasks.user_id), '') \
         WHERE org_id = ''",
    )
    .execute(pool)
    .await
    .context("PostgreSQL v7 回填任务组织失败")?;
    backfill_audit_chain_pg(pool).await?;

    let applied = load_applied_pg(pool).await?;
    let current = applied.last().map(|m| m.version).unwrap_or(0);
    let now = fg_domain::time::fmt_db(fg_domain::time::now_beijing());
    for migration in MIGRATIONS.iter().filter(|m| m.version > current) {
        sqlx::query(
            "INSERT INTO schema_migrations (version, applied_at, description) VALUES ($1, $2, $3) \
             ON CONFLICT (version) DO NOTHING",
        )
        .bind(migration.version)
        .bind(&now)
        .bind(migration.description)
        .execute(pool)
        .await
        .with_context(|| format!("记录迁移 v{} 失败", migration.version))?;
    }
    Ok(build_status(load_applied_pg(pool).await?))
}

/// PostgreSQL：把旧 TEXT 时间列幂等转换为 epoch 毫秒（BIGINT）。
///
/// 只处理仍是 `text` 的列，因此可重复执行；转换口径与 SQLite 一致：
/// 无偏移字符串按北京时间解释（`- 8h`）。
#[cfg(feature = "postgres")]
async fn convert_pg_text_times(pool: &sqlx::PgPool) -> Result<()> {
    const TIME_COLUMNS: &[(&str, &str, bool)] = &[
        ("users", "created_at", false),
        ("detection_models", "created_at", false),
        ("tasks", "session_start_time", true),
        ("tasks", "first_session_start_time", true),
        ("tasks", "created_at", false),
        ("tasks", "updated_at", false),
        ("task_models", "created_at", false),
        ("detection_records", "detected_at", false),
        ("detection_events", "entered_at", false),
        ("detection_events", "left_at", true),
        ("results", "created_at", false),
        ("organizations", "created_at", false),
        ("rule_definitions", "created_at", false),
        ("rule_definitions", "updated_at", false),
    ];
    for (table, column, nullable) in TIME_COLUMNS {
        let kind: Option<String> = sqlx::query_scalar(
            "SELECT data_type FROM information_schema.columns \
             WHERE table_name = $1 AND column_name = $2",
        )
        .bind(table)
        .bind(column)
        .fetch_optional(pool)
        .await?;
        if kind.as_deref() != Some("text") {
            continue;
        }
        let conv = format!(
            "(CASE WHEN {c} IS NULL THEN NULL \
             WHEN trim({c}) = '' THEN 0 \
             WHEN {c} ~ '^[0-9]+$' THEN {c}::BIGINT \
             ELSE ((EXTRACT(EPOCH FROM ({c}::timestamp - TIMESTAMP '1970-01-01 00:00:00'))::BIGINT \
                    - 28800) * 1000) END)",
            c = column
        );
        // 旧默认值是文本字面量，转换前必须先移除，否则 ALTER TYPE 类型不匹配。
        let _ = sqlx::query(&format!(
            "ALTER TABLE {table} ALTER COLUMN {column} DROP DEFAULT"
        ))
        .execute(pool)
        .await;
        sqlx::query(&format!(
            "ALTER TABLE {table} ALTER COLUMN {column} TYPE BIGINT USING {conv}"
        ))
        .execute(pool)
        .await
        .with_context(|| format!("v8 PostgreSQL 转换 {table}.{column} 失败"))?;
        if !*nullable {
            let _ = sqlx::query(&format!(
                "ALTER TABLE {table} ALTER COLUMN {column} SET DEFAULT 0"
            ))
            .execute(pool)
            .await;
            // 旧行可能是 NULL，Rust 侧按 i64 读取，统一回落为 0。
            let _ = sqlx::query(&format!(
                "UPDATE {table} SET {column} = 0 WHERE {column} IS NULL"
            ))
            .execute(pool)
            .await;
        }
    }
    Ok(())
}

#[cfg(feature = "postgres")]
async fn load_applied_pg(pool: &sqlx::PgPool) -> Result<Vec<AppliedMigration>> {
    Ok(sqlx::query_as::<_, AppliedMigration>(
        "SELECT version, applied_at, description FROM schema_migrations ORDER BY version ASC",
    )
    .fetch_all(pool)
    .await?)
}

/// 把旧审计行补进哈希链（PostgreSQL）。
///
/// 用事务级 advisory lock 串行化回填，避免多副本同时启动时重复计算同一条链。
#[cfg(feature = "postgres")]
async fn backfill_audit_chain_pg(pool: &sqlx::PgPool) -> Result<()> {
    use fg_contracts::audit_chain::{next_link, AuditLink};

    let mut tx = pool.begin().await?;
    // PostgreSQL 占位符是 $1；写成 ? 会在准备语句时报语法错误。
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(AUDIT_CHAIN_LOCK)
        .execute(&mut *tx)
        .await
        .context("v7 回填审计链：加锁失败")?;

    let last: Option<(i64, String)> = sqlx::query_as(
        "SELECT seq, hash FROM audit_logs WHERE hash <> '' ORDER BY seq DESC LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await
    .context("v7 回填审计链：读取链尾失败")?;

    let rows = sqlx::query_as::<_, AuditBackfillRow>(
        "SELECT id, occurred_at_ms, user_id, username, action, resource, detail, ip, result \
         FROM audit_logs WHERE hash = '' ORDER BY occurred_at_ms ASC, id ASC",
    )
    .fetch_all(&mut *tx)
    .await
    .context("v7 回填审计链：读取旧审计失败")?;

    let mut prev = last.map(|(seq, hash)| AuditLink {
        seq: seq.max(0) as u64,
        prev_hash: String::new(),
        hash,
        entry_digest: String::new(),
        occurred_at_ms: 0,
    });
    let start_seq = prev.as_ref().map(|link| link.seq + 1).unwrap_or(0);
    for (offset, row) in rows.into_iter().enumerate() {
        let seq = start_seq + offset as u64;
        let link = next_link(prev.as_ref(), seq, row.occurred_at_ms, &row.payload());
        sqlx::query(
            "UPDATE audit_logs SET seq = $1, prev_hash = $2, hash = $3, entry_digest = $4 WHERE id = $5",
        )
        .bind(link.seq as i64)
        .bind(&link.prev_hash)
        .bind(&link.hash)
        .bind(&link.entry_digest)
        .bind(&row.id)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("v7 回填审计链：更新 {} 失败", row.id))?;
        prev = Some(link);
    }
    tx.commit().await?;
    Ok(())
}

/// 审计链追加/回填共用的 advisory lock key（事务级）。
#[cfg(feature = "postgres")]
pub(crate) const AUDIT_CHAIN_LOCK: i64 = 0x4647_4155_4449_5401u64 as i64;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn temp_pool() -> (TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let pool = db::open_pool(&dir.path().join("store.db"))
            .await
            .expect("打开数据库");
        (dir, pool)
    }

    async fn column_exists(pool: &SqlitePool, table: &str, column: &str) -> bool {
        use sqlx::Row;
        let rows = sqlx::query(&format!("PRAGMA table_info({table})"))
            .fetch_all(pool)
            .await
            .expect("读取表结构");
        rows.iter()
            .any(|row| row.try_get::<String, _>("name").ok().as_deref() == Some(column))
    }

    async fn index_exists(pool: &SqlitePool, name: &str) -> bool {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT name FROM sqlite_master WHERE type = 'index' AND name = ?")
                .bind(name)
                .fetch_optional(pool)
                .await
                .expect("读取索引");
        row.is_some()
    }

    #[test]
    fn latest_version_matches_migration_list() {
        assert_eq!(
            MIGRATIONS.last().map(|m| m.version),
            Some(LATEST_VERSION),
            "LATEST_VERSION 必须与迁移列表最后一项一致"
        );
    }

    #[tokio::test]
    async fn fresh_database_gets_latest_schema() {
        let (_dir, pool) = temp_pool().await;
        let status = run_migrations(&pool).await.expect("全新库迁移");

        assert_eq!(status.current_version, LATEST_VERSION);
        assert_eq!(status.latest_version, LATEST_VERSION);
        assert_eq!(
            status.applied.iter().map(|m| m.version).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
        );
        assert!(column_exists(&pool, "tasks", "config_version").await);
        assert!(column_exists(&pool, "tasks", "org_id").await);
        assert!(column_exists(&pool, "tasks", "session_owner").await);
        assert!(column_exists(&pool, "users", "roles").await);
        assert!(column_exists(&pool, "audit_logs", "seq").await);
        assert!(column_exists(&pool, "audit_logs", "hash").await);
        assert!(index_exists(&pool, "ix_tasks_org_id").await);
        assert!(index_exists(&pool, "ix_audit_logs_seq").await);
        assert!(table_exists(&pool, "organizations").await.unwrap());
        assert!(table_exists(&pool, "audit_chain_anchors").await.unwrap());
        assert!(table_exists(&pool, "schema_migrations").await.unwrap());
        assert!(table_exists(&pool, "audit_logs").await.unwrap());
        assert!(table_exists(&pool, "rule_definitions").await.unwrap());
        assert!(table_exists(&pool, "alerts").await.unwrap());
        assert!(column_exists(&pool, "tasks", "session_count").await);
        // v10：告警处置流程字段。
        assert!(column_exists(&pool, "alerts", "disposition").await);
        assert!(column_exists(&pool, "alerts", "resolution_note").await);
        assert!(column_exists(&pool, "alerts", "resolved_by").await);
        assert!(column_exists(&pool, "alerts", "timeline_json").await);
        // v11：自定义角色表。
        assert!(column_exists(&pool, "role_definitions", "actions_json").await);
        assert!(column_exists(&pool, "role_definitions", "data_scope").await);
        // v12：内置隐藏根组织。
        let root_org: Option<(String, String)> =
            sqlx::query_as("SELECT id, name FROM organizations WHERE id = 'org_root'")
                .fetch_optional(&pool)
                .await
                .expect("读取默认根组织");
        assert_eq!(
            root_org,
            Some(("org_root".to_string(), "默认组织".to_string())),
            "全新库应预置隐藏根组织"
        );
        // 全新库不应再创建遗留列，v3 直接跳过删除动作。
        assert!(!column_exists(&pool, "tasks", "model_id").await);
        assert!(index_exists(&pool, "ix_task_models_model_id").await);
        for column in [
            "model_id",
            "model_version",
            "modality",
            "backend",
            "output_kind",
        ] {
            assert!(column_exists(&pool, "detection_records", column).await);
            assert!(column_exists(&pool, "detection_events", column).await);
        }
        assert!(column_exists(&pool, "detection_events", "models").await);
    }

    #[tokio::test]
    async fn old_database_without_version_table_is_upgraded() {
        let (_dir, pool) = temp_pool().await;
        // 模拟 v3.0.0 旧库：没有 schema_migrations，tasks 缺 use_gpu/session_count 等后补列。
        sqlx::query(
            "CREATE TABLE users (id TEXT PRIMARY KEY, username TEXT NOT NULL UNIQUE, \
             password_hash TEXT NOT NULL, created_at DATETIME)",
        )
        .execute(&pool)
        .await
        .expect("建旧 users 表");
        sqlx::query(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, \
             model_id TEXT NOT NULL, name TEXT NOT NULL, task_type TEXT NOT NULL, \
             input_types TEXT NOT NULL, source_path TEXT NOT NULL DEFAULT '', \
             source_type TEXT NOT NULL, description TEXT NOT NULL DEFAULT '', \
             status TEXT NOT NULL DEFAULT 'pending', progress INTEGER NOT NULL DEFAULT 0, \
             error_msg TEXT NOT NULL DEFAULT '', detection_config TEXT NOT NULL DEFAULT '{}', \
             created_at DATETIME, updated_at DATETIME)",
        )
        .execute(&pool)
        .await
        .expect("建旧 tasks 表");
        assert!(!table_exists(&pool, "schema_migrations").await.unwrap());
        assert!(!column_exists(&pool, "tasks", "use_gpu").await);

        let status = run_migrations(&pool).await.expect("旧库升级");

        assert_eq!(status.current_version, LATEST_VERSION);
        assert!(table_exists(&pool, "schema_migrations").await.unwrap());
        assert!(column_exists(&pool, "tasks", "use_gpu").await);
        assert!(column_exists(&pool, "tasks", "session_count").await);
        assert!(column_exists(&pool, "detection_models", "class_names").await);
        assert!(table_exists(&pool, "audit_logs").await.unwrap());
        // v3 也会把旧库的遗留列删掉。
        assert!(!column_exists(&pool, "tasks", "model_id").await);
    }

    /// 构造 v2 形态旧库并写入可验证的绑定数据：
    /// - `tasks.model_id` 带外键与旧索引；
    /// - `t1` 已有多模型绑定（主模型 ma + 第二模型 mb）；
    /// - `t2` 只有 `tasks.model_id`，没有 junction 记录。
    async fn v2_legacy_pool_with_tasks() -> (TempDir, SqlitePool) {
        let (dir, pool) = temp_pool().await;
        db::create_schema(&pool)
            .await
            .expect("先建全新库结构（含 task_models 等）");
        // v2 旧库没有 v3 新增的 junction 索引，确保测试真实覆盖 v3 的创建动作。
        sqlx::query("DROP INDEX IF EXISTS ix_task_models_model_id")
            .execute(&pool)
            .await
            .expect("移除 v3 新索引");
        // create_schema 的 tasks 已是新结构，这里换回带 model_id 的 v2 表。
        sqlx::query("DROP TABLE tasks")
            .execute(&pool)
            .await
            .expect("删除新 tasks 表");
        sqlx::query(
            r#"CREATE TABLE tasks (
                id TEXT PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users(id),
                model_id TEXT NOT NULL REFERENCES detection_models(id),
                name TEXT NOT NULL,
                task_type TEXT NOT NULL,
                input_types TEXT NOT NULL,
                source_path TEXT NOT NULL DEFAULT '',
                source_type TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'pending',
                progress INTEGER NOT NULL DEFAULT 0,
                error_msg TEXT NOT NULL DEFAULT '',
                detection_config TEXT NOT NULL DEFAULT '{}',
                use_gpu BOOLEAN NOT NULL DEFAULT 0,
                has_history BOOLEAN NOT NULL DEFAULT 0,
                cumulative_running_seconds FLOAT NOT NULL DEFAULT 0.0,
                session_start_time DATETIME,
                resolution_width INTEGER,
                resolution_height INTEGER,
                first_session_start_time DATETIME,
                session_count INTEGER NOT NULL DEFAULT 0,
                created_at DATETIME,
                updated_at DATETIME
            )"#,
        )
        .execute(&pool)
        .await
        .expect("建 v2 tasks 表");
        // 旧库可能残留同名索引（并行用例/上次迁移）；测试前置统一幂等，
        // 避免非确定性失败掩盖迁移逻辑本身的问题。
        sqlx::query("DROP INDEX IF EXISTS ix_tasks_user_id")
            .execute(&pool)
            .await
            .expect("清理旧 tasks 索引");
        sqlx::query("DROP INDEX IF EXISTS ix_tasks_model_id")
            .execute(&pool)
            .await
            .expect("清理旧 tasks 模型索引");
        sqlx::query("CREATE INDEX IF NOT EXISTS ix_tasks_user_id ON tasks(user_id)")
            .execute(&pool)
            .await
            .expect("建 tasks user 索引");
        sqlx::query("CREATE INDEX IF NOT EXISTS ix_tasks_model_id ON tasks(model_id)")
            .execute(&pool)
            .await
            .expect("建 tasks model 索引");
        sqlx::query(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL, description TEXT NOT NULL)",
        )
        .execute(&pool)
        .await
        .expect("建版本表");
        for (version, description) in [
            (1_i64, "baseline v3.0.0 schema"),
            (2_i64, "add audit_logs table and occurred_at index"),
        ] {
            sqlx::query(
                "INSERT INTO schema_migrations (version, applied_at, description) VALUES (?, '2026-01-01 00:00:00', ?)",
            )
            .bind(version)
            .bind(description)
            .execute(&pool)
            .await
            .expect("记录旧版本");
        }

        sqlx::query(
            "INSERT INTO users (id, username, password_hash) VALUES ('u1', 'alice', 'hash')",
        )
        .execute(&pool)
        .await
        .expect("写入用户");
        sqlx::query(
            "INSERT INTO detection_models (id, user_id, name, format, input_types, file_path, status) \
             VALUES ('ma', 'u1', 'ma', 'onnx', 'rgb', 'a.onnx', 'completed'), \
                    ('mb', 'u1', 'mb', 'onnx', 'rgb', 'b.onnx', 'completed')",
        )
        .execute(&pool)
        .await
        .expect("写入模型");
        sqlx::query(
            "INSERT INTO tasks (id, user_id, model_id, name, task_type, input_types, source_type) \
             VALUES ('t1', 'u1', 'ma', 't1', 'stream', 'rgb', 'rtsp'), \
                    ('t2', 'u1', 'mb', 't2', 'stream', 'rgb', 'rtsp')",
        )
        .execute(&pool)
        .await
        .expect("写入任务");
        sqlx::query(
            "INSERT INTO task_models (id, task_id, model_id, weight, per_class_thresholds, enabled_classes, order_index, created_at) \
             VALUES ('tm1', 't1', 'ma', 1.0, '{}', '[]', 0, '2026-01-01 00:00:00'), \
                    ('tm2', 't1', 'mb', 1.0, '{}', '[]', 1, '2026-01-01 00:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入多模型绑定");
        (dir, pool)
    }

    #[tokio::test]
    async fn v3_backfills_legacy_model_id_and_drops_column() {
        let (_dir, pool) = v2_legacy_pool_with_tasks().await;

        let status = run_migrations(&pool).await.expect("v2 旧库升级到 v3");
        assert_eq!(status.current_version, LATEST_VERSION);

        // 列与旧索引都必须消失。
        assert!(!column_exists(&pool, "tasks", "model_id").await);
        assert!(!index_exists(&pool, "ix_tasks_model_id").await);
        // 新索引与受影响的其它索引保留。
        assert!(index_exists(&pool, "ix_task_models_model_id").await);
        assert!(index_exists(&pool, "ix_tasks_user_id").await);

        // t1 原有两条绑定不能被回填重复；主模型仍是 ma。
        let (count, primary): (i64, String) = sqlx::query_as(
            "SELECT COUNT(*), (SELECT model_id FROM task_models WHERE task_id = 't1' ORDER BY order_index ASC LIMIT 1) \
             FROM task_models WHERE task_id = 't1'",
        )
        .fetch_one(&pool)
        .await
        .expect("统计 t1 绑定");
        assert_eq!(count, 2, "已有多模型绑定不得重复");
        assert_eq!(primary, "ma");

        // t2 只有遗留列，必须回填成 order_index=0 的主模型。
        let t2: Vec<(String, i64)> = sqlx::query_as(
            "SELECT model_id, order_index FROM task_models WHERE task_id = 't2' ORDER BY order_index ASC",
        )
        .fetch_all(&pool)
        .await
        .expect("读取 t2 绑定");
        assert_eq!(t2, vec![("mb".to_string(), 0)]);

        // 任务数据完整保留，外键无悬空。
        let tasks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks")
            .fetch_one(&pool)
            .await
            .expect("统计任务");
        assert_eq!(tasks, 2);
        let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
            .fetch_one(&pool)
            .await
            .expect("外键检查");
        assert_eq!(violations, 0);

        // 重复执行保持幂等。
        let status = run_migrations(&pool).await.expect("重复执行");
        assert_eq!(status.current_version, LATEST_VERSION);
        assert!(!column_exists(&pool, "tasks", "model_id").await);
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM task_models WHERE task_id = 't1'")
                .fetch_one(&pool)
                .await
                .expect("统计 t1 绑定");
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn v3_rollback_restores_primary_model_id() {
        let (_dir, pool) = v2_legacy_pool_with_tasks().await;
        run_migrations(&pool).await.expect("升级到 v3");

        let status = migrate_down_to(&pool, 2).await.expect("回滚 v3");
        assert_eq!(status.current_version, 2);
        assert!(column_exists(&pool, "tasks", "model_id").await);
        assert!(index_exists(&pool, "ix_tasks_model_id").await);

        let restored: (String, String) = sqlx::query_as(
            "SELECT (SELECT model_id FROM tasks WHERE id = 't1'), \
                    (SELECT model_id FROM tasks WHERE id = 't2')",
        )
        .fetch_one(&pool)
        .await
        .expect("读取回填的主模型");
        assert_eq!(restored, ("ma".to_string(), "mb".to_string()));

        // 再次正向迁移：列删除、绑定数量保持稳定。
        let status = run_migrations(&pool).await.expect("重新应用 v3");
        assert_eq!(status.current_version, LATEST_VERSION);
        assert!(!column_exists(&pool, "tasks", "model_id").await);
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM task_models WHERE task_id = 't1'")
                .fetch_one(&pool)
                .await
                .expect("统计 t1 绑定");
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn audit_migration_roundtrip() {
        let (_dir, pool) = temp_pool().await;
        run_migrations(&pool).await.expect("迁移到最新");

        let status = migrate_down_to(&pool, 1).await.expect("回滚 v2");
        assert_eq!(status.current_version, 1);
        assert!(!table_exists(&pool, "audit_logs").await.unwrap());

        let status = run_migrations(&pool).await.expect("重新应用 v2");
        assert_eq!(status.current_version, LATEST_VERSION);
        assert!(table_exists(&pool, "audit_logs").await.unwrap());
    }

    #[tokio::test]
    async fn v4_provenance_columns_roundtrip() {
        let (_dir, pool) = temp_pool().await;
        run_migrations(&pool).await.expect("迁移到最新");
        for (table, column) in [
            ("detection_records", "model_id"),
            ("detection_records", "model_version"),
            ("detection_records", "modality"),
            ("detection_records", "backend"),
            ("detection_records", "output_kind"),
            ("detection_events", "model_id"),
            ("detection_events", "model_version"),
            ("detection_events", "modality"),
            ("detection_events", "backend"),
            ("detection_events", "output_kind"),
            ("detection_events", "models"),
        ] {
            assert!(
                column_exists(&pool, table, column).await,
                "v4 应新增 {table}.{column}"
            );
        }

        let status = migrate_down_to(&pool, 3).await.expect("回滚 v4");
        assert_eq!(status.current_version, 3);
        for (table, column) in [
            ("detection_records", "model_id"),
            ("detection_records", "output_kind"),
            ("detection_events", "models"),
            ("detection_events", "model_id"),
        ] {
            assert!(
                !column_exists(&pool, table, column).await,
                "回滚后 {table}.{column} 应不存在"
            );
        }

        let status = run_migrations(&pool).await.expect("重新应用 v4");
        assert_eq!(status.current_version, LATEST_VERSION);
        assert!(column_exists(&pool, "detection_events", "models").await);
    }

    #[tokio::test]
    async fn v5_config_version_roundtrip() {
        let (_dir, pool) = temp_pool().await;
        run_migrations(&pool).await.expect("迁移到最新");
        assert!(column_exists(&pool, "tasks", "config_version").await);

        // 旧行（迁移前创建的）默认值为 0。
        sqlx::query(
            "INSERT INTO users (id, username, password_hash) VALUES ('u1', 'alice', 'hash')",
        )
        .execute(&pool)
        .await
        .expect("写入用户");
        sqlx::query(
            "INSERT INTO tasks (id, user_id, name, task_type, input_types, source_type) \
             VALUES ('t1', 'u1', 't1', 'stream', 'rgb', 'rtsp')",
        )
        .execute(&pool)
        .await
        .expect("写入任务");
        let version: i64 = sqlx::query_scalar("SELECT config_version FROM tasks WHERE id = 't1'")
            .fetch_one(&pool)
            .await
            .expect("读取版本");
        assert_eq!(version, 0, "新增列默认版本必须为 0");

        let status = migrate_down_to(&pool, 4).await.expect("回滚 v5");
        assert_eq!(status.current_version, 4);
        assert!(!column_exists(&pool, "tasks", "config_version").await);

        let status = run_migrations(&pool).await.expect("重新应用 v5");
        assert_eq!(status.current_version, LATEST_VERSION);
        assert!(column_exists(&pool, "tasks", "config_version").await);
    }

    #[tokio::test]
    async fn v6_rules_and_alerts_roundtrip() {
        let (_dir, pool) = temp_pool().await;
        run_migrations(&pool).await.expect("迁移到最新");
        assert!(table_exists(&pool, "rule_definitions").await.unwrap());
        assert!(table_exists(&pool, "alerts").await.unwrap());
        for index in [
            "ix_alerts_task_created",
            "ix_alerts_status",
            "ix_alerts_rule_id",
            "ix_rule_definitions_enabled",
        ] {
            assert!(index_exists(&pool, index).await, "v6 应创建索引 {index}");
        }

        let status = migrate_down_to(&pool, 5).await.expect("回滚 v6");
        assert_eq!(status.current_version, 5);
        assert!(!table_exists(&pool, "rule_definitions").await.unwrap());
        assert!(!table_exists(&pool, "alerts").await.unwrap());
        assert!(!index_exists(&pool, "ix_alerts_status").await);

        let status = run_migrations(&pool).await.expect("重新应用 v6");
        assert_eq!(status.current_version, LATEST_VERSION);
        assert!(table_exists(&pool, "alerts").await.unwrap());
    }

    #[tokio::test]
    async fn repeated_runs_are_idempotent() {
        let (_dir, pool) = temp_pool().await;
        run_migrations(&pool).await.expect("首次迁移");
        let status = run_migrations(&pool).await.expect("重复迁移");
        assert_eq!(status.current_version, LATEST_VERSION);
        assert_eq!(status.applied.len(), LATEST_VERSION as usize);
    }

    #[tokio::test]
    async fn baseline_cannot_be_rolled_back() {
        let (_dir, pool) = temp_pool().await;
        run_migrations(&pool).await.expect("迁移到最新");
        let err = migrate_down_to(&pool, 0).await;
        assert!(err.is_err(), "回滚到 v0 应被拒绝");
    }

    #[tokio::test]
    async fn migrate_to_baseline_only() {
        let (_dir, pool) = temp_pool().await;
        let status = run_migrations_to(&pool, 1).await.expect("只建基线");
        assert_eq!(status.current_version, 1);
        assert_eq!(status.applied.len(), 1);
        assert!(!table_exists(&pool, "audit_logs").await.unwrap());
    }

    /// 构造 v6 结构并写入旧数据：用户无组织、任务无数据范围、审计无链字段。
    async fn v6_pool_with_legacy_rows() -> (TempDir, SqlitePool) {
        let (dir, pool) = temp_pool().await;
        run_migrations_to(&pool, 6).await.expect("升级到 v6");
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at) \
             VALUES ('u1', 'alice', 'hash', '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入旧用户");
        sqlx::query(
            "INSERT INTO tasks (id, user_id, name, task_type, input_types, source_type) \
             VALUES ('t1', 'u1', 't1', 'stream', 'rgb', 'rtsp')",
        )
        .execute(&pool)
        .await
        .expect("写入旧任务");
        for (id, ts) in [("a", 100), ("b", 300), ("c", 200)] {
            sqlx::query(
                "INSERT INTO audit_logs (id, occurred_at_ms, user_id, username, action, resource, detail, ip, result) \
                 VALUES (?, ?, 'u1', 'alice', 'login', 'session', '', '127.0.0.1', 'success')",
            )
            .bind(id)
            .bind(ts)
            .execute(&pool)
            .await
            .expect("写入旧审计");
        }
        (dir, pool)
    }

    #[tokio::test]
    async fn v7_migrates_legacy_rows_and_roundtrips() {
        use fg_contracts::audit_chain::GENESIS_HASH;

        let (_dir, pool) = v6_pool_with_legacy_rows().await;
        let status = run_migrations(&pool).await.expect("升级到 v7");
        assert_eq!(status.current_version, LATEST_VERSION);

        let (org, roles): (String, String) =
            sqlx::query_as("SELECT org_id, roles FROM users WHERE id = 'u1'")
                .fetch_one(&pool)
                .await
                .expect("读取用户回填");
        assert_eq!(org, "", "无组织的旧用户回填为空");
        assert_eq!(roles, "system_admin", "旧用户默认系统管理员，避免锁死");

        let (task_org, tenant, session_id, owner): (String, String, String, String) =
            sqlx::query_as(
                "SELECT org_id, tenant_id, session_id, session_owner FROM tasks WHERE id = 't1'",
            )
            .fetch_one(&pool)
            .await
            .expect("读取任务回填");
        assert_eq!(task_org, "");
        assert_eq!(tenant, "");
        assert_eq!(session_id, "");
        assert_eq!(owner, "");

        // 审计链按 occurred_at_ms, id 排序回填：a(100) → c(200) → b(300)。
        let rows: Vec<(String, i64, String, String, String)> = sqlx::query_as(
            "SELECT id, seq, prev_hash, hash, entry_digest FROM audit_logs ORDER BY seq ASC",
        )
        .fetch_all(&pool)
        .await
        .expect("读取回填审计");
        assert_eq!(
            rows.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
            vec!["a", "c", "b"]
        );
        assert_eq!(
            rows.iter().map(|row| row.1).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(rows[0].2, GENESIS_HASH);
        assert!(rows.iter().all(|row| row.3.len() == 64));
        assert!(rows.iter().all(|row| row.4.len() == 64));
        assert!(crate::audit::AuditRepository::new(pool.clone())
            .verify_chain(None)
            .await
            .expect("验证回填链")
            .is_empty());

        // 回滚 v7：列、表、索引全部移除。
        let status = migrate_down_to(&pool, 6).await.expect("回滚 v7");
        assert_eq!(status.current_version, 6);
        assert!(!column_exists(&pool, "users", "org_id").await);
        assert!(!column_exists(&pool, "tasks", "session_owner").await);
        assert!(!column_exists(&pool, "audit_logs", "hash").await);
        assert!(!table_exists(&pool, "organizations").await.unwrap());
        assert!(!table_exists(&pool, "audit_chain_anchors").await.unwrap());
        assert!(!index_exists(&pool, "ix_tasks_org_id").await);

        // 重新升级后结构恢复。
        let status = run_migrations(&pool).await.expect("重新应用 v7");
        assert_eq!(status.current_version, LATEST_VERSION);
        assert!(table_exists(&pool, "organizations").await.unwrap());
        assert!(column_exists(&pool, "audit_logs", "entry_digest").await);
    }

    #[tokio::test]
    async fn v7_task_org_backfill_follows_user_org() {
        let (_dir, pool) = temp_pool().await;
        run_migrations(&pool).await.expect("迁移到最新");
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at) \
             VALUES ('u1', 'alice', 'hash', '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入用户");
        sqlx::query("UPDATE users SET org_id = 'org-x' WHERE id = 'u1'")
            .execute(&pool)
            .await
            .expect("设置用户组织");
        sqlx::query(
            "INSERT INTO tasks (id, user_id, name, task_type, input_types, source_type) \
             VALUES ('t1', 'u1', 't1', 'stream', 'rgb', 'rtsp')",
        )
        .execute(&pool)
        .await
        .expect("写入任务");

        let mut conn = pool.acquire().await.expect("获取连接");
        backfill_task_org(&mut conn).await.expect("回填任务组织");
        drop(conn);

        let org: String = sqlx::query_scalar("SELECT org_id FROM tasks WHERE id = 't1'")
            .fetch_one(&pool)
            .await
            .expect("读取任务组织");
        assert_eq!(org, "org-x", "任务组织必须继承属主用户");
    }

    /// 构造 v7 结构并写入旧格式（无偏移北京时间）的时间值。
    async fn v7_pool_with_legacy_times() -> (TempDir, SqlitePool) {
        let (dir, pool) = temp_pool().await;
        run_migrations_to(&pool, 7).await.expect("升级到 v7");
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at) \
             VALUES ('u1', 'alice', 'hash', '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入旧用户");
        sqlx::query(
            "INSERT INTO tasks (id, user_id, name, task_type, input_types, source_type, \
             status, session_start_time, first_session_start_time, created_at, updated_at) \
             VALUES ('t1', 'u1', 't1', 'stream', 'rgb', 'rtsp', 'running', \
             '2026-01-01 08:00:00', '2026-01-01 08:00:00', '2026-01-01 08:00:00', \
             '2026-01-01 08:00:01')",
        )
        .execute(&pool)
        .await
        .expect("写入旧任务");
        sqlx::query("UPDATE tasks SET updated_at = '2026-01-01 08:00:01' WHERE id = 't1'")
            .execute(&pool)
            .await
            .expect("更新时间");
        sqlx::query(
            "INSERT INTO detection_models (id, user_id, name, format, input_types, file_path, status, created_at) \
             VALUES ('m1', 'u1', 'm1', 'onnx', 'rgb', 'm.onnx', 'completed', '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入模型");
        sqlx::query(
            "INSERT INTO task_models (id, task_id, model_id, created_at) \
             VALUES ('tm1', 't1', 'm1', '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入绑定");
        sqlx::query(
            "INSERT INTO detection_records (id, task_id, class_name, confidence, detected_at) \
             VALUES ('r1', 't1', 'fire', 0.9, '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入记录");
        sqlx::query(
            "INSERT INTO detection_events (id, task_id, track_id, event_type, class_name, confidence, entered_at) \
             VALUES ('e1', 't1', 1, 'enter', 'fire', 0.9, '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入事件");
        sqlx::query(
            "INSERT INTO results (id, task_id, created_at) \
             VALUES ('res1', 't1', '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入结果");
        sqlx::query(
            "INSERT INTO organizations (id, name, created_at) \
             VALUES ('o1', '总部', '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入组织");
        sqlx::query(
            "INSERT INTO rule_definitions (id, name, config_json, created_at, updated_at) \
             VALUES ('r1', '火焰', '{}', '2026-01-01 08:00:00', '2026-01-01 08:00:01')",
        )
        .execute(&pool)
        .await
        .expect("写入规则");
        (dir, pool)
    }

    #[tokio::test]
    async fn v8_converts_legacy_times_to_epoch_ms_and_roundtrips() {
        let (_dir, pool) = v7_pool_with_legacy_times().await;

        let status = run_migrations(&pool).await.expect("升级到 v8");
        assert_eq!(status.current_version, LATEST_VERSION);

        // 旧值按“无偏移北京时间”解释：2026-01-01 08:00:00 +08:00。
        let (user_created,): (i64,) =
            sqlx::query_as("SELECT created_at FROM users WHERE id = 'u1'")
                .fetch_one(&pool)
                .await
                .expect("读取用户时间");
        assert_eq!(user_created, 1_767_225_600_000);

        let (start, first, created, updated): (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT session_start_time, first_session_start_time, created_at, updated_at \
             FROM tasks WHERE id = 't1'",
        )
        .fetch_one(&pool)
        .await
        .expect("读取任务时间");
        assert_eq!(start, 1_767_225_600_000);
        assert_eq!(first, 1_767_225_600_000);
        assert_eq!(created, 1_767_225_600_000);
        assert_eq!(updated, 1_767_225_601_000);

        let (record_at, event_at, left_at): (i64, i64, Option<i64>) = sqlx::query_as(
            "SELECT (SELECT detected_at FROM detection_records WHERE id = 'r1'), \
                    (SELECT entered_at FROM detection_events WHERE id = 'e1'), \
                    (SELECT left_at FROM detection_events WHERE id = 'e1')",
        )
        .fetch_one(&pool)
        .await
        .expect("读取记录/事件时间");
        assert_eq!(record_at, 1_767_225_600_000);
        assert_eq!(event_at, 1_767_225_600_000);
        assert_eq!(left_at, None, "未离开必须保持 NULL");

        let (result_at, org_at, rule_at): (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT created_at FROM results WHERE id = 'res1'), \
                    (SELECT created_at FROM organizations WHERE id = 'o1'), \
                    (SELECT created_at FROM rule_definitions WHERE id = 'r1')",
        )
        .fetch_one(&pool)
        .await
        .expect("读取结果/组织/规则时间");
        assert_eq!(result_at, 1_767_225_600_000);
        assert_eq!(org_at, 1_767_225_600_000);
        assert_eq!(rule_at, 1_767_225_600_000);

        // 外键与索引必须保留。
        let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
            .fetch_one(&pool)
            .await
            .expect("外键检查");
        assert_eq!(violations, 0);
        assert!(index_exists(&pool, "ix_tasks_user_id").await);
        assert!(index_exists(&pool, "ix_detection_events_task_entered").await);

        // 回滚：列恢复为可读的北京时间字符串。
        let status = migrate_down_to(&pool, 7).await.expect("回滚 v8");
        assert_eq!(status.current_version, 7);
        let (rolled_back,): (String,) =
            sqlx::query_as("SELECT created_at FROM users WHERE id = 'u1'")
                .fetch_one(&pool)
                .await
                .expect("读取回滚时间");
        assert_eq!(rolled_back, "2026-01-01 08:00:00.000");

        // 再次升级保持幂等。
        let status = run_migrations(&pool).await.expect("重新应用 v8");
        assert_eq!(status.current_version, LATEST_VERSION);
        let (again,): (i64,) = sqlx::query_as("SELECT created_at FROM users WHERE id = 'u1'")
            .fetch_one(&pool)
            .await
            .expect("读取重新转换时间");
        assert_eq!(again, 1_767_225_600_000);
    }

    #[tokio::test]
    async fn v8_converts_empty_and_invalid_times_to_zero() {
        let (_dir, pool) = v7_pool_with_legacy_times().await;
        sqlx::query("UPDATE users SET created_at = '' WHERE id = 'u1'")
            .execute(&pool)
            .await
            .expect("写入空时间");
        run_migrations(&pool).await.expect("升级到 v8");
        let (ms,): (i64,) = sqlx::query_as("SELECT created_at FROM users WHERE id = 'u1'")
            .fetch_one(&pool)
            .await
            .expect("读取空时间");
        assert_eq!(ms, 0, "空串/非法值必须按 0 处理");
    }

    async fn foreign_key_list(pool: &SqlitePool, table: &str) -> Vec<(String, String, String)> {
        sqlx::query_as::<_, (String, String, String)>(&format!(
            "SELECT \"table\", \"from\", on_delete FROM pragma_foreign_key_list('{table}')"
        ))
        .fetch_all(pool)
        .await
        .expect("读取外键")
    }

    /// 构造 v8 结构并写入合法/孤儿绑定：模型时间仍是旧字符串，junction 无级联外键。
    async fn v8_pool_with_models_and_junction() -> (TempDir, SqlitePool) {
        let (dir, pool) = temp_pool().await;
        run_migrations_to(&pool, 8).await.expect("升级到 v8");
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at) \
             VALUES ('u1', 'alice', 'hash', 1767225600000)",
        )
        .execute(&pool)
        .await
        .expect("写入用户");
        sqlx::query(
            "INSERT INTO detection_models (id, user_id, name, format, input_types, file_path, status, created_at) \
             VALUES ('m1', 'u1', 'm1', 'onnx', 'rgb', 'm.onnx', 'completed', '2026-01-01 08:00:00')",
        )
        .execute(&pool)
        .await
        .expect("写入模型");
        sqlx::query(
            "INSERT INTO tasks (id, user_id, name, task_type, input_types, source_type, created_at, updated_at) \
             VALUES ('t1', 'u1', 't1', 'stream', 'rgb', 'rtsp', 1767225600000, 1767225600000)",
        )
        .execute(&pool)
        .await
        .expect("写入任务");
        sqlx::query(
            "INSERT INTO task_models (id, task_id, model_id, created_at) \
             VALUES ('tm1', 't1', 'm1', 1767225600000)",
        )
        .execute(&pool)
        .await
        .expect("写入合法绑定");

        // 孤儿绑定来自历史脏数据：临时关闭外键才能写入，模拟升级前状态。
        let mut conn = pool.acquire().await.expect("获取连接");
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .expect("关闭外键");
        sqlx::query(
            "INSERT INTO task_models (id, task_id, model_id, created_at) \
             VALUES ('orphan', 't1', 'ghost', 1767225600000)",
        )
        .execute(&mut *conn)
        .await
        .expect("写入孤儿绑定");
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *conn)
            .await
            .expect("恢复外键");
        (dir, pool)
    }

    #[tokio::test]
    async fn v9_converts_model_time_adds_fk_and_cleans_orphans() {
        let (_dir, pool) = v8_pool_with_models_and_junction().await;

        let status = run_migrations(&pool).await.expect("升级到 v9");
        assert_eq!(status.current_version, LATEST_VERSION);

        let (created,): (i64,) =
            sqlx::query_as("SELECT created_at FROM detection_models WHERE id = 'm1'")
                .fetch_one(&pool)
                .await
                .expect("读取模型时间");
        assert_eq!(created, 1_767_225_600_000, "模型时间必须转成 epoch 毫秒");

        let orphan: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM task_models WHERE id = 'orphan'")
                .fetch_one(&pool)
                .await
                .expect("统计孤儿绑定");
        assert_eq!(orphan, 0, "孤儿绑定必须被清理");
        let valid: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_models WHERE id = 'tm1'")
            .fetch_one(&pool)
            .await
            .expect("统计合法绑定");
        assert_eq!(valid, 1, "合法绑定不得被删除");

        let keys = foreign_key_list(&pool, "task_models").await;
        assert!(
            keys.iter().any(|(table, from, on_delete)| table == "tasks"
                && from == "task_id"
                && on_delete == "CASCADE"),
            "缺少任务级联外键: {keys:?}"
        );
        assert!(
            keys.iter()
                .any(|(table, from, on_delete)| table == "detection_models"
                    && from == "model_id"
                    && on_delete == "RESTRICT"),
            "缺少模型 RESTRICT 外键: {keys:?}"
        );
        let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
            .fetch_one(&pool)
            .await
            .expect("外键检查");
        assert_eq!(violations, 0);
        assert!(index_exists(&pool, "ix_task_models_task_id").await);
        assert!(index_exists(&pool, "ix_task_models_model_id").await);
        assert!(index_exists(&pool, "ix_detection_models_user_id").await);
    }

    #[tokio::test]
    async fn v9_model_delete_restricted_and_task_delete_cascades() {
        let (_dir, pool) = v8_pool_with_models_and_junction().await;
        run_migrations(&pool).await.expect("升级到 v9");

        let err = sqlx::query("DELETE FROM detection_models WHERE id = 'm1'")
            .execute(&pool)
            .await;
        assert!(err.is_err(), "仍被 task_models 引用的模型不得删除");

        sqlx::query("DELETE FROM tasks WHERE id = 't1'")
            .execute(&pool)
            .await
            .expect("删除任务");
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_models")
            .fetch_one(&pool)
            .await
            .expect("统计绑定");
        assert_eq!(left, 0, "删除任务必须级联清理绑定");

        sqlx::query("DELETE FROM detection_models WHERE id = 'm1'")
            .execute(&pool)
            .await
            .expect("解除绑定后模型可删除");
    }

    #[tokio::test]
    async fn v9_rollback_and_reapply() {
        let (_dir, pool) = v8_pool_with_models_and_junction().await;
        run_migrations(&pool).await.expect("升级到 v9");

        let status = migrate_down_to(&pool, 8).await.expect("回滚 v9");
        assert_eq!(status.current_version, 8);
        let (rolled_back,): (String,) =
            sqlx::query_as("SELECT created_at FROM detection_models WHERE id = 'm1'")
                .fetch_one(&pool)
                .await
                .expect("读取回滚时间");
        assert_eq!(rolled_back, "2026-01-01 08:00:00.000");
        assert!(
            foreign_key_list(&pool, "task_models").await.is_empty(),
            "回滚后不得保留外键"
        );

        let status = run_migrations(&pool).await.expect("重新应用 v9");
        assert_eq!(status.current_version, LATEST_VERSION);
        let (again,): (i64,) =
            sqlx::query_as("SELECT created_at FROM detection_models WHERE id = 'm1'")
                .fetch_one(&pool)
                .await
                .expect("读取重新转换时间");
        assert_eq!(again, 1_767_225_600_000);
        let keys = foreign_key_list(&pool, "task_models").await;
        assert_eq!(keys.len(), 2, "重新应用后两端外键恢复: {keys:?}");
    }
}
