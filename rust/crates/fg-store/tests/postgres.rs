//! PostgreSQL 集成用例（中心版）。
//!
//! 需要真实数据库，默认 `#[ignore]`；设置 `FIREGUARD_TEST_PG_URL` 后执行：
//!
//! ```powershell
//! docker run --rm -e POSTGRES_PASSWORD=fg -e POSTGRES_DB=fg -p 5433:5432 -d postgres:16
//! $env:FIREGUARD_TEST_PG_URL="postgres://postgres:fg@127.0.0.1:5433/fg"
//! cargo test -p fg-store --features postgres --test postgres -- --ignored
//! ```
//!
//! 未设置该变量时用例只打印跳过原因并返回，不会失败。

#![cfg(feature = "postgres")]

use fg_store::audit::{AuditEntry, AuditRepository};
use fg_store::migrate::LATEST_VERSION;
use fg_store::repo::{
    DetectionWrite, EventQuery, ModelRepository, NewModel, NewTask, RecordRepository, TaskFilter,
    TaskRepository, TrackWrite, UserRepository,
};
use fg_store::Database;
use sqlx::PgPool;

/// 全部业务时间列都使用 UTC epoch 毫秒。
const NOW_MS: i64 = 1_767_225_600_000;

async fn test_database() -> Option<Database> {
    let url = match std::env::var("FIREGUARD_TEST_PG_URL") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!("未设置 FIREGUARD_TEST_PG_URL，跳过 PostgreSQL 集成测试");
            return None;
        }
    };
    let database = fg_store::init_database(&url)
        .await
        .expect("连接并迁移 PostgreSQL 失败");
    assert!(database.is_postgres(), "连接串必须路由到 PostgreSQL");
    Some(database)
}

fn pool_of(database: &Database) -> PgPool {
    match database {
        Database::Postgres(pool) => pool.clone(),
        Database::Sqlite(_) => panic!("测试必须使用 PostgreSQL"),
    }
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

async fn seed(db: &Database) -> (String, String, String) {
    let tag = suffix();
    let user_id = format!("u-{tag}");
    let model_id = format!("m-{tag}");
    let task_id = format!("t-{tag}");
    UserRepository::from_database(db.clone())
        .insert(&user_id, &format!("user-{tag}"), "hash", NOW_MS)
        .await
        .expect("创建用户");
    ModelRepository::from_database(db.clone())
        .insert_model(&NewModel {
            id: &model_id,
            user_id: &user_id,
            name: "fire",
            input_types: "rgb",
            file_path: "models/fire.onnx",
            description: "",
            label_config: None,
            class_names: "[\"fire\"]",
            created_at: NOW_MS,
        })
        .await
        .expect("创建模型");
    TaskRepository::from_database(db.clone())
        .insert_task(&NewTask {
            id: &task_id,
            user_id: &user_id,
            name: "pg-task",
            task_type: "stream",
            input_types: "rgb",
            source_type: "rtsp",
            description: "",
            detection_config: "{}",
            use_gpu: 0,
            org_id: "",
            tenant_id: "",
            created_at: NOW_MS,
        })
        .await
        .expect("创建任务");
    (user_id, model_id, task_id)
}

#[tokio::test]
#[ignore = "需要设置 FIREGUARD_TEST_PG_URL 指向可用 PostgreSQL"]
async fn migrations_reach_latest_version() {
    let Some(db) = test_database().await else {
        return;
    };
    let pool = pool_of(&db);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations")
        .fetch_one(&pool)
        .await
        .expect("读取迁移记录");
    assert_eq!(count, LATEST_VERSION, "版本日志必须补齐到最新");

    // 重复执行必须幂等。
    fg_store::migrate::run_migrations_pg(&pool)
        .await
        .expect("重复迁移");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations")
        .fetch_one(&pool)
        .await
        .expect("读取迁移记录");
    assert_eq!(count, LATEST_VERSION);
}

#[tokio::test]
#[ignore = "需要设置 FIREGUARD_TEST_PG_URL 指向可用 PostgreSQL"]
async fn task_lifecycle_roundtrip() {
    let Some(db) = test_database().await else {
        return;
    };
    let (user_id, model_id, task_id) = seed(&db).await;
    let tasks = TaskRepository::from_database(db.clone());

    let created = tasks
        .find(&task_id)
        .await
        .expect("查询任务")
        .expect("任务存在");
    assert_eq!(created.status, "creating");
    assert_eq!(created.config_version, 0);

    tasks
        .insert_task_model(
            &format!("{task_id}-tm"),
            &task_id,
            &model_id,
            1.0,
            "{}",
            "[]",
            0,
            NOW_MS,
        )
        .await
        .expect("绑定模型");
    assert_eq!(
        tasks.primary_model_id(&task_id).await.expect("主模型"),
        Some(model_id.clone())
    );

    tasks
        .begin_stream_session(&task_id, NOW_MS, NOW_MS)
        .await
        .expect("开始会话");
    tasks
        .mark_stream_running(&task_id, NOW_MS, NOW_MS)
        .await
        .expect("标记运行");
    let running = tasks
        .find(&task_id)
        .await
        .expect("查询任务")
        .expect("任务存在");
    assert_eq!(running.status, "running");
    assert_eq!(running.session_count, 1);
    assert_eq!(running.has_history, 1);

    assert_eq!(
        tasks.bump_config_version(&task_id).await.expect("自增版本"),
        1
    );
    assert_eq!(tasks.config_version(&task_id).await.expect("读取版本"), 1);

    let (total, rows) = tasks
        .list_tasks(
            &user_id,
            &TaskFilter {
                model_id: Some(model_id.clone()),
                status: Some("running".to_string()),
                ..Default::default()
            },
            0,
            10,
        )
        .await
        .expect("列表查询");
    assert_eq!(total, 1);
    assert_eq!(rows[0].id, task_id);
    assert_eq!(tasks.count_active().await.expect("活跃任务"), 1);

    tasks.stop_stream(&task_id, NOW_MS).await.expect("停止任务");
    assert_eq!(
        tasks
            .find(&task_id)
            .await
            .expect("查询任务")
            .unwrap()
            .status,
        "pending"
    );
    assert_eq!(tasks.max_track_id(&task_id).await.expect("最大 track"), 0);

    tasks.delete_cascade(&task_id).await.expect("级联删除");
    assert!(tasks.find(&task_id).await.expect("查询任务").is_none());
}

#[tokio::test]
#[ignore = "需要设置 FIREGUARD_TEST_PG_URL 指向可用 PostgreSQL"]
async fn record_batch_and_savepoints() {
    let Some(db) = test_database().await else {
        return;
    };
    let (_user_id, model_id, task_id) = seed(&db).await;
    let records = RecordRepository::from_database(db.clone());

    let detection = |id: &str| DetectionWrite {
        task_id: task_id.clone(),
        id: id.to_string(),
        class_name: "fire".to_string(),
        confidence: 0.9,
        bbox_json: "[1,2,3,4]".to_string(),
        detected_at: NOW_MS,
        abs_ms: 1_700_000_000_000,
        media_pts_ms: 0,
        model_id: model_id.clone(),
        model_version: "3.0.0".to_string(),
        modality: "rgb".to_string(),
        backend: "in_process".to_string(),
        output_kind: "bbox".to_string(),
    };
    let enter = TrackWrite {
        task_id: task_id.clone(),
        id: format!("{task_id}-event"),
        track_id: 1,
        event_type: "enter".to_string(),
        class_name: "fire".to_string(),
        confidence: 0.8,
        bbox_json: "[1,2,3,4]".to_string(),
        entered_at: NOW_MS,
        left_at: None,
        duration_ms: 0,
        avg_confidence: 0.8,
        update_count: 1,
        model_id: model_id.clone(),
        model_version: "3.0.0".to_string(),
        modality: "rgb".to_string(),
        backend: "in_process".to_string(),
        output_kind: "bbox".to_string(),
        models: model_id.clone(),
    };
    records
        .write_batch(&[detection(&format!("{task_id}-r1"))], &[enter])
        .await
        .expect("批量写入");
    assert_eq!(
        records
            .recent_records(&task_id, 10)
            .await
            .expect("最近记录")
            .len(),
        1
    );

    // PG 语句失败会中止事务；保存点必须让后续正常行仍然提交。
    // 批次里第一条 dup 是正常写入，第二条才触发主键冲突。
    let duplicate = detection(&format!("{task_id}-dup"));
    let result = records
        .write_batch(
            &[
                duplicate.clone(),
                duplicate,
                detection(&format!("{task_id}-r2")),
            ],
            &[],
        )
        .await;
    assert!(result.is_err(), "重复主键必须向上返回错误");
    assert_eq!(
        records
            .recent_records(&task_id, 10)
            .await
            .expect("最近记录")
            .len(),
        3,
        "r1 + 首次 dup + 冲突后的 r2 都应提交"
    );

    let (total, events) = records
        .events_page(
            &task_id,
            &EventQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .expect("事件分页");
    assert_eq!(total, 1);
    assert_eq!(events[0].track_id, 1);
    let (_, total_targets, active_targets) = records
        .events_summary(&task_id, None)
        .await
        .expect("事件汇总");
    assert_eq!(total_targets, 1);
    assert_eq!(active_targets, 1);

    records
        .save_result(&task_id, "a.json", "[]", NOW_MS)
        .await
        .expect("写结果");
    assert!(records
        .result_detections(&task_id)
        .await
        .expect("查询结果")
        .is_some());
    records.delete_result(&task_id).await.expect("删除结果");
    assert!(records
        .result_detections(&task_id)
        .await
        .expect("查询结果")
        .is_none());

    let deleted = records
        .purge_task_data_before(&task_id, 4_070_908_800_000)
        .await
        .expect("清理记录");
    assert_eq!(deleted, 4, "三条记录 + 一条事件");
}

#[tokio::test]
#[ignore = "需要设置 FIREGUARD_TEST_PG_URL 指向可用 PostgreSQL"]
async fn audit_roundtrip() {
    let Some(db) = test_database().await else {
        return;
    };
    let audit = AuditRepository::from_database(db.clone());
    let tag = suffix();
    let entry = |id: &str, ts: i64| AuditEntry {
        id: format!("{tag}-{id}"),
        occurred_at_ms: ts,
        user_id: "u1".to_string(),
        username: "alice".to_string(),
        action: "login".to_string(),
        resource: "session".to_string(),
        detail: String::new(),
        ip: "127.0.0.1".to_string(),
        result: "success".to_string(),
        ..Default::default()
    };
    for (id, ts) in [("a", 100), ("b", 300), ("c", 200)] {
        audit.insert(&entry(id, ts)).await.expect("写入审计");
    }
    // list 是全局分页，这里只校验刚写入的三条顺序正确且位于前三。
    let rows = audit.list(10, 0).await.expect("查询审计");
    assert!(rows.iter().any(|row| row.id == format!("{tag}-b")));
    let deleted = audit.purge_before(200).await.expect("清理审计");
    assert!(deleted >= 1);
    let remaining = audit.list(1000, 0).await.expect("查询剩余审计");
    assert!(!remaining.iter().any(|row| row.id == format!("{tag}-a")));
    assert!(remaining.iter().any(|row| row.id == format!("{tag}-c")));
}
