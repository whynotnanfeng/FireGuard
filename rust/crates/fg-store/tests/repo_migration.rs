//! 存储层集成用例：迁移自 `docs/reference/test-scenarios-migration.md` 的启动恢复语义
//! （`test_full_system_flow.py` / 任务状态机相关规则的存储侧）。
//!
//! fg-store 已有 15 个 src 单测覆盖仓储 CRUD 与迁移幂等；这里只补两类**单测未覆盖**
//! 的集成行为：
//! 1. 真实文件库的引导：`init_pool` 打开 WAL 并落到最新 schema，重复打开同一文件仍稳定。
//! 2. `db::reconcile_stale_tasks`：上次异常退出遗留的 `paused` / `running` 任务必须被
//!    复位（paused→pending，running→failed）并累加已运行时长。
//!
//! 未覆盖（属 fg-app/fg-server）：服务启动时状态汇总、任务删除时的文件清理。

use sqlx::SqlitePool;
use tempfile::TempDir;

use fg_store::db::{init_pool, reconcile_stale_tasks};
use fg_store::migrate::{current_status, LATEST_VERSION};
use fg_store::repo::{ModelRepository, NewModel, NewTask, TaskRepository, UserRepository};

const NOW: &str = "2026-01-01 08:00:00";

fn temp_db_path() -> (TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("创建临时目录");
    let path = dir.path().join("store.db");
    (dir, path)
}

async fn seed_owner_and_model(pool: &SqlitePool) {
    UserRepository::new(pool.clone())
        .insert("u1", "alice", "hash", NOW)
        .await
        .expect("创建用户");
    ModelRepository::new(pool.clone())
        .insert_model(&NewModel {
            id: "m1",
            user_id: "u1",
            name: "m1",
            input_types: "rgb",
            file_path: "models/fire.onnx",
            description: "",
            label_config: None,
            class_names: "[\"fire\"]",
            created_at: NOW,
        })
        .await
        .expect("创建模型");
}

async fn seed_task(pool: &SqlitePool, task_id: &str) {
    TaskRepository::new(pool.clone())
        .insert_task(&NewTask {
            id: task_id,
            user_id: "u1",
            name: task_id,
            task_type: "stream",
            input_types: "rgb",
            source_type: "rtsp",
            description: "",
            detection_config: "{}",
            use_gpu: 0,
            org_id: "",
            tenant_id: "",
            created_at: NOW,
        })
        .await
        .expect("创建任务");
}

#[tokio::test]
async fn init_pool_bootstraps_wal_and_is_stable_across_reopen() {
    let (_dir, path) = temp_db_path();
    let pool = init_pool(&path).await.expect("首次初始化数据库");

    let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&pool)
        .await
        .expect("读取 journal_mode");
    assert_eq!(journal.to_lowercase(), "wal", "生产库必须使用 WAL");

    let status = current_status(&pool).await.expect("读取 schema 版本");
    assert_eq!(status.current_version, LATEST_VERSION);
    pool.close().await;

    // 同一文件再次打开（模拟重启）不得重复建表或报错。
    let reopened = init_pool(&path).await.expect("重启后再次初始化");
    let status = current_status(&reopened).await.expect("读取 schema 版本");
    assert_eq!(status.current_version, LATEST_VERSION);
    assert_eq!(
        status.applied.len(),
        LATEST_VERSION as usize,
        "迁移记录不得重复"
    );
}

#[tokio::test]
async fn reconcile_stale_tasks_requeues_paused_and_fails_crashed() {
    let (_dir, path) = temp_db_path();
    let pool = init_pool(&path).await.expect("初始化数据库");
    seed_owner_and_model(&pool).await;
    seed_task(&pool, "paused-task").await;
    seed_task(&pool, "crashed-task").await;

    // 模拟上次异常退出：一个旧版 paused，一个 running 且带会话开始时间。
    sqlx::query("UPDATE tasks SET status = 'paused' WHERE id = 'paused-task'")
        .execute(&pool)
        .await
        .expect("写入 paused 状态");
    sqlx::query(
        "UPDATE tasks SET status = 'running', session_start_time = '2026-12-01 00:00:00' \
         WHERE id = 'crashed-task'",
    )
    .execute(&pool)
    .await
    .expect("写入 running 状态");

    let repo = TaskRepository::new(pool.clone());
    let fixed = reconcile_stale_tasks(&pool).await.expect("启动恢复");
    assert_eq!(fixed, 2, "paused 与 running 都应被修正");

    let (paused_status, paused_running, paused_started) = repo
        .status_meta("paused-task")
        .await
        .expect("查询任务")
        .expect("任务存在");
    assert_eq!(paused_status, "pending", "paused 回退为 pending 且保留历史");
    assert_eq!(paused_running, 0.0);
    assert!(paused_started.is_none());

    let (crashed_status, crashed_running, crashed_started) = repo
        .status_meta("crashed-task")
        .await
        .expect("查询任务")
        .expect("任务存在");
    assert_eq!(crashed_status, "failed", "崩溃遗留的 running 必须标记失败");
    assert!(crashed_running > 0.0, "已运行时长必须累加进累计值");
    assert!(crashed_started.is_none());
    let error = repo
        .find("crashed-task")
        .await
        .expect("查询任务")
        .expect("任务存在")
        .error_msg;
    assert!(!error.is_empty(), "失败任务必须带原因，前端才能提示");
}
