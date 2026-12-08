//! 跨形态一致性测试（M1-10）：同一任务生命周期在便携版 SQLite 与端口内存实现上
//! 得到相同的业务可观察结果。
//!
//! 观察口径：所有时间戳、自增顺序等装配细节不参与比较；任务按 id 排序，检测记录
//! 按 id 归一化后再排序，只比较业务字段（状态、属主、可见性、绑定模型、检测结果）。
//!
//! PostgreSQL 对比默认 `#[ignore]`，设置 `FIREGUARD_TEST_PG_URL` 并启用 `postgres`
//! feature 后执行：
//!
//! ```powershell
//! $env:FIREGUARD_TEST_PG_URL="postgres://postgres:fg@127.0.0.1:5433/fg"
//! cargo test -p fg-store --features postgres --test cross_form -- --ignored
//! ```

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use fg_contracts::ports::fakes::InMemoryRepository;
use fg_contracts::ports::repository::{ListFilter, Repository, ViewerContext};
use fg_store::db::init_pool;
use fg_store::ports::{SqliteTaskRepository, TaskEntity};
use fg_store::repo::{
    DetectionWrite, ModelRepository, NewModel, RecordRepository, TaskRepository, UserRepository,
};
use tempfile::TempDir;

/// 全部业务时间列都使用 UTC epoch 毫秒。
const NOW_MS: i64 = 1_767_225_600_000;

// ------------------------------------------------------------ 公共场景道具

fn task(id: &str, user_id: &str, name: &str, task_type: &str) -> TaskEntity {
    TaskEntity {
        id: id.to_string(),
        user_id: user_id.to_string(),
        org_id: None,
        name: name.to_string(),
        status: "pending".to_string(),
        task_type: task_type.to_string(),
    }
}

fn viewer(user_id: &str, is_admin: bool) -> ViewerContext {
    ViewerContext {
        user_id: user_id.to_string(),
        org_id: None,
        is_admin,
    }
}

fn ids(entities: &[TaskEntity]) -> Vec<String> {
    let mut out: Vec<String> = entities.iter().map(|entity| entity.id.clone()).collect();
    out.sort();
    out
}

fn describe(entity: &TaskEntity) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        entity.id, entity.user_id, entity.name, entity.status, entity.task_type
    )
}

/// 在任意 `Repository<TaskEntity>` 实现上执行同一组生命周期操作。
///
/// 返回归一化后的观察结果；两次运行（SQLite / 内存）必须逐行相同。
async fn run_port_scenario(repo: &dyn Repository<TaskEntity>) -> Vec<String> {
    let mut out = Vec::new();

    repo.insert(&task("t1", "u1", "alpha", "stream"))
        .await
        .expect("创建 t1");
    repo.insert(&task("t2", "u2", "beta", "stream"))
        .await
        .expect("创建 t2");
    repo.insert(&task("t3", "u1", "gamma", "image"))
        .await
        .expect("创建 t3");

    out.push(format!(
        "get-t1={}",
        repo.get("t1")
            .await
            .expect("读取 t1")
            .expect("t1 存在")
            .name
    ));
    out.push(format!(
        "get-missing={:?}",
        repo.get("missing").await.expect("读取缺失")
    ));

    // 管理员可见全部；普通用户只看自己的任务。
    out.push(format!(
        "admin-list={:?}",
        ids(&repo
            .list_visible(&viewer("admin", true), &ListFilter::default())
            .await
            .expect("管理员列表"))
    ));
    out.push(format!(
        "alice-list={:?}",
        ids(&repo
            .list_visible(&viewer("u1", false), &ListFilter::default())
            .await
            .expect("属主列表"))
    ));

    // 显式属主过滤在可见性之上再收窄。
    let owner_filter = ListFilter {
        owner_user_id: Some("u2".to_string()),
        ..Default::default()
    };
    out.push(format!(
        "owner-filter={:?}",
        ids(&repo
            .list_visible(&viewer("admin", true), &owner_filter)
            .await
            .expect("属主过滤"))
    ));

    // 任务表没有组织列：显式组织过滤必须为空，而不是退化成全量。
    let org_filter = ListFilter {
        org_id: Some("org-1".to_string()),
        ..Default::default()
    };
    out.push(format!(
        "org-filter-count={}",
        repo.list_visible(&viewer("admin", true), &org_filter)
            .await
            .expect("组织过滤")
            .len()
    ));

    // 分页只比较条数：两种实现的排序键不同（created_at vs id），顺序不属业务契约。
    let paged = ListFilter {
        limit: Some(1),
        offset: 1,
        ..Default::default()
    };
    out.push(format!(
        "paged-count={}",
        repo.list_visible(&viewer("admin", true), &paged)
            .await
            .expect("分页")
            .len()
    ));

    // 状态流转：pending -> running，并同步改名。
    let mut updated = task("t1", "u1", "alpha-renamed", "stream");
    updated.status = "running".to_string();
    repo.update(&updated).await.expect("更新 t1");
    out.push(format!(
        "updated-t1={}",
        describe(&repo.get("t1").await.expect("读取 t1").expect("t1 存在"))
    ));

    // 删除语义：第一次 true，第二次 false。
    out.push(format!(
        "delete-t3={:?}",
        repo.delete("t3").await.expect("删除 t3")
    ));
    out.push(format!(
        "delete-t3-again={:?}",
        repo.delete("t3").await.expect("重复删除 t3")
    ));
    out.push(format!(
        "get-t3={:?}",
        repo.get("t3").await.expect("读取 t3").is_some()
    ));

    // 事务：commit 前不可见；rollback 不落盘。
    let mut tx = repo.begin().await.expect("开启事务");
    tx.insert(task("t4", "u1", "delta", "video"))
        .await
        .expect("事务写 t4");
    out.push(format!(
        "tx-before-commit={:?}",
        repo.get("t4").await.expect("读取 t4").is_some()
    ));
    tx.commit().await.expect("提交事务");
    out.push(format!(
        "tx-after-commit={:?}",
        repo.get("t4").await.expect("读取 t4").is_some()
    ));

    let mut tx = repo.begin().await.expect("开启事务");
    tx.insert(task("t5", "u1", "epsilon", "video"))
        .await
        .expect("事务写 t5");
    tx.rollback().await.expect("回滚事务");
    out.push(format!(
        "tx-rollback={:?}",
        repo.get("t5").await.expect("读取 t5").is_some()
    ));

    out.push(format!(
        "final-list={:?}",
        ids(&repo
            .list_visible(&viewer("admin", true), &ListFilter::default())
            .await
            .expect("最终列表"))
    ));

    out
}

// ------------------------------------------------ 仓储端口之外的生命周期动作

/// 检测记录种子；只保留业务字段，落库/内存实现各自负责其余列。
#[derive(Debug, Clone)]
struct DetectionSeed {
    id: String,
    class_name: String,
    confidence: f32,
    detected_at: i64,
    abs_ms: i64,
    media_pts_ms: i64,
}

fn detection(id: &str, class_name: &str, confidence: f32, media_pts_ms: i64) -> DetectionSeed {
    DetectionSeed {
        id: id.to_string(),
        class_name: class_name.to_string(),
        confidence,
        detected_at: NOW_MS,
        abs_ms: 1_700_000_000_000 + media_pts_ms,
        media_pts_ms,
    }
}

fn describe_detection(seed: &DetectionSeed) -> String {
    format!(
        "{}|{}|{:.3}|{}",
        seed.id, seed.class_name, seed.confidence, seed.media_pts_ms
    )
}

/// 端口未抽象、但两种装配都必须等价的动作：模型绑定、检测记录、级联删除。
#[async_trait]
trait FormExtras: Send + Sync {
    async fn bind_model(&self, task_id: &str, model_id: &str) -> Result<(), String>;
    async fn model_bindings(&self, task_id: &str) -> Result<Vec<String>, String>;
    async fn write_detections(&self, task_id: &str, rows: &[DetectionSeed]) -> Result<(), String>;
    async fn recent_detections(&self, task_id: &str, limit: i64) -> Result<Vec<String>, String>;
    async fn delete_task(&self, task_id: &str) -> Result<(), String>;
}

async fn run_extended_scenario(
    repo: &dyn Repository<TaskEntity>,
    extras: &dyn FormExtras,
) -> Vec<String> {
    let mut out = Vec::new();

    repo.insert(&task("t1", "u1", "alpha", "stream"))
        .await
        .expect("创建 t1");

    extras.bind_model("t1", "m1").await.expect("绑定 m1");
    extras.bind_model("t1", "m2").await.expect("绑定 m2");
    out.push(format!(
        "bindings={:?}",
        extras.model_bindings("t1").await.expect("读取绑定")
    ));

    let rows = vec![
        detection("r1", "fire", 0.91, 0),
        detection("r2", "smoke", 0.73, 500),
        detection("r3", "fire", 0.88, 1_000),
    ];
    extras.write_detections("t1", &rows).await.expect("写检测");
    out.push(format!(
        "recent={:?}",
        extras.recent_detections("t1", 10).await.expect("读检测")
    ));
    // limit 生效时只返回最新一条；两种实现都按 detected_at 倒序，同时间戳时
    // 只比较条数与集合大小，不依赖排序。
    out.push(format!(
        "recent-limit-count={}",
        extras
            .recent_detections("t1", 1)
            .await
            .expect("读检测 limit")
            .len()
    ));

    extras.delete_task("t1").await.expect("删除 t1");
    out.push(format!(
        "after-delete={:?}",
        repo.get("t1").await.expect("读取 t1").is_some()
    ));

    out
}

// ------------------------------------------------------------ 便携版实现

struct SqliteExtras {
    pool: fg_store::DbPool,
}

#[async_trait]
impl FormExtras for SqliteExtras {
    async fn bind_model(&self, task_id: &str, model_id: &str) -> Result<(), String> {
        TaskRepository::new(self.pool.clone())
            .insert_task_model(
                &format!("{task_id}-{model_id}"),
                task_id,
                model_id,
                1.0,
                "{}",
                "[]",
                0,
                NOW_MS,
            )
            .await
            .map_err(|err| err.to_string())
    }

    async fn model_bindings(&self, task_id: &str) -> Result<Vec<String>, String> {
        let mut models: Vec<String> = TaskRepository::new(self.pool.clone())
            .task_models(task_id)
            .await
            .map_err(|err| err.to_string())?
            .into_iter()
            .map(|row| row.model_id)
            .collect();
        models.sort();
        Ok(models)
    }

    async fn write_detections(&self, task_id: &str, rows: &[DetectionSeed]) -> Result<(), String> {
        let writes: Vec<DetectionWrite> = rows
            .iter()
            .map(|seed| DetectionWrite {
                task_id: task_id.to_string(),
                id: seed.id.clone(),
                class_name: seed.class_name.clone(),
                confidence: seed.confidence,
                bbox_json: "[]".to_string(),
                detected_at: seed.detected_at,
                abs_ms: seed.abs_ms,
                media_pts_ms: seed.media_pts_ms,
                model_id: "m1".to_string(),
                model_version: "3.0.0".to_string(),
                modality: "rgb".to_string(),
                backend: "in_process".to_string(),
                output_kind: "bbox".to_string(),
            })
            .collect();
        RecordRepository::new(self.pool.clone())
            .write_batch(&writes, &[])
            .await
            .map_err(|err| err.to_string())
    }

    async fn recent_detections(&self, task_id: &str, limit: i64) -> Result<Vec<String>, String> {
        let mut rows: Vec<String> = RecordRepository::new(self.pool.clone())
            .recent_records(task_id, limit)
            .await
            .map_err(|err| err.to_string())?
            .into_iter()
            .map(|row| {
                format!(
                    "{}|{}|{:.3}|{}",
                    row.id,
                    row.class_name,
                    row.confidence,
                    row.media_pts_ms.unwrap_or_default()
                )
            })
            .collect();
        rows.sort();
        Ok(rows)
    }

    async fn delete_task(&self, task_id: &str) -> Result<(), String> {
        TaskRepository::new(self.pool.clone())
            .delete_cascade(task_id)
            .await
            .map_err(|err| err.to_string())
    }
}

async fn sqlite_form() -> (TempDir, SqliteTaskRepository, SqliteExtras) {
    let dir = tempfile::tempdir().expect("创建临时目录");
    let pool = init_pool(&dir.path().join("store.db"))
        .await
        .expect("初始化数据库");

    // SQLite 有外键约束：任务/模型必须先有属主用户。
    let users = UserRepository::new(pool.clone());
    for (id, name) in [("u1", "alice"), ("u2", "bob")] {
        users
            .insert(id, name, "hash", NOW_MS)
            .await
            .expect("创建用户");
    }
    let models = ModelRepository::new(pool.clone());
    for id in ["m1", "m2"] {
        models
            .insert_model(&NewModel {
                id,
                user_id: "u1",
                name: id,
                input_types: "rgb",
                file_path: "models/fire.onnx",
                description: "",
                label_config: None,
                class_names: "[\"fire\"]",
                created_at: NOW_MS,
            })
            .await
            .expect("创建模型");
    }

    (
        dir,
        SqliteTaskRepository::new(pool.clone()),
        SqliteExtras { pool },
    )
}

// ------------------------------------------------------------ 内存实现

struct MemoryExtras {
    repo: Arc<InMemoryRepository<TaskEntity>>,
    bindings: Mutex<Vec<(String, String)>>,
    records: Mutex<Vec<(String, DetectionSeed)>>,
}

#[async_trait]
impl FormExtras for MemoryExtras {
    async fn bind_model(&self, task_id: &str, model_id: &str) -> Result<(), String> {
        self.bindings
            .lock()
            .expect("绑定表")
            .push((task_id.to_string(), model_id.to_string()));
        Ok(())
    }

    async fn model_bindings(&self, task_id: &str) -> Result<Vec<String>, String> {
        let mut models: Vec<String> = self
            .bindings
            .lock()
            .expect("绑定表")
            .iter()
            .filter(|(bound_task, _)| bound_task == task_id)
            .map(|(_, model)| model.clone())
            .collect();
        models.sort();
        Ok(models)
    }

    async fn write_detections(&self, task_id: &str, rows: &[DetectionSeed]) -> Result<(), String> {
        let mut records = self.records.lock().expect("记录表");
        for seed in rows {
            records.push((task_id.to_string(), seed.clone()));
        }
        Ok(())
    }

    async fn recent_detections(&self, task_id: &str, limit: i64) -> Result<Vec<String>, String> {
        let records = self.records.lock().expect("记录表");
        let mut selected: Vec<&DetectionSeed> = records
            .iter()
            .filter(|(bound_task, _)| bound_task == task_id)
            .map(|(_, seed)| seed)
            .collect();
        selected.sort_by(|left, right| {
            right
                .detected_at
                .cmp(&left.detected_at)
                .then_with(|| right.media_pts_ms.cmp(&left.media_pts_ms))
        });
        let mut out: Vec<String> = selected
            .into_iter()
            .take(limit.max(0) as usize)
            .map(describe_detection)
            .collect();
        out.sort();
        Ok(out)
    }

    async fn delete_task(&self, task_id: &str) -> Result<(), String> {
        self.repo
            .delete(task_id)
            .await
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}

fn memory_form() -> (Arc<InMemoryRepository<TaskEntity>>, MemoryExtras) {
    let repo = Arc::new(InMemoryRepository::new());
    let extras = MemoryExtras {
        repo: Arc::clone(&repo),
        bindings: Mutex::new(Vec::new()),
        records: Mutex::new(Vec::new()),
    };
    (repo, extras)
}

// ------------------------------------------------------------ SQLite vs 内存

#[tokio::test]
async fn task_port_scenario_matches_between_sqlite_and_memory() {
    let (_dir, sqlite_repo, _sqlite_extras) = sqlite_form().await;
    let (memory_repo, _memory_extras) = memory_form();

    let portable = run_port_scenario(&sqlite_repo).await;
    let in_memory = run_port_scenario(memory_repo.as_ref()).await;
    assert_eq!(portable, in_memory, "任务端口场景在两种装配下必须一致");
}

#[tokio::test]
async fn extended_lifecycle_matches_between_sqlite_and_memory() {
    let (_dir, sqlite_repo, sqlite_extras) = sqlite_form().await;
    let (memory_repo, memory_extras) = memory_form();

    let portable = run_extended_scenario(&sqlite_repo, &sqlite_extras).await;
    let in_memory = run_extended_scenario(memory_repo.as_ref(), &memory_extras).await;
    assert_eq!(
        portable, in_memory,
        "模型绑定/检测记录/级联删除在两种装配下必须一致"
    );
}

// ------------------------------------------------ SQLite vs PostgreSQL（可选）

/// 双后端场景：用 `TaskRepository` / `RecordRepository` 的 `from_database` 入口，
/// 同一套 SQL 跑在 SQLite 与 PostgreSQL 上，比较归一化后的业务观察。
#[cfg(feature = "postgres")]
async fn run_backend_scenario(database: fg_store::Database, tag: &str) -> Vec<String> {
    let user_id = format!("u-{tag}");
    let model_id = format!("m-{tag}");
    let task_id = format!("t-{tag}");

    UserRepository::from_database(database.clone())
        .insert(&user_id, &format!("user-{tag}"), "hash", NOW_MS)
        .await
        .expect("创建用户");
    ModelRepository::from_database(database.clone())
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

    let tasks = TaskRepository::from_database(database.clone());
    tasks
        .insert_task(&fg_store::repo::NewTask {
            id: &task_id,
            user_id: &user_id,
            name: "cross-form",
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

    let mut out = Vec::new();
    let created = tasks
        .find(&task_id)
        .await
        .expect("查询任务")
        .expect("任务存在");
    out.push(format!("created-status={}", created.status));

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
    out.push(format!(
        "primary-model={:?}",
        tasks.primary_model_id(&task_id).await.expect("主模型")
    ));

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
    out.push(format!(
        "running={}|{}|{}",
        running.status, running.session_count, running.has_history
    ));

    let records = RecordRepository::from_database(database.clone());
    let write = |id: &str, pts: i64| DetectionWrite {
        task_id: task_id.clone(),
        id: id.to_string(),
        class_name: "fire".to_string(),
        confidence: 0.9,
        bbox_json: "[1,2,3,4]".to_string(),
        detected_at: NOW_MS,
        abs_ms: 1_700_000_000_000 + pts,
        media_pts_ms: pts,
        model_id: model_id.clone(),
        model_version: "3.0.0".to_string(),
        modality: "rgb".to_string(),
        backend: "in_process".to_string(),
        output_kind: "bbox".to_string(),
    };
    records
        .write_batch(&[write("r1", 0), write("r2", 500)], &[])
        .await
        .expect("写检测");
    let mut recent: Vec<String> = records
        .recent_records(&task_id, 10)
        .await
        .expect("读检测")
        .into_iter()
        .map(|row| format!("{}|{}|{:.3}", row.id, row.class_name, row.confidence))
        .collect();
    recent.sort();
    out.push(format!("recent={recent:?}"));

    let (total, rows) = tasks
        .list_tasks(&user_id, &Default::default(), 0, 10)
        .await
        .expect("列表查询");
    out.push(format!("list-total={total},rows={}", rows.len()));

    tasks.delete_cascade(&task_id).await.expect("级联删除");
    out.push(format!(
        "after-delete={:?}",
        tasks.find(&task_id).await.expect("查询任务").is_some()
    ));

    // 去掉每次运行唯一的 tag，让 SQLite / PG 的观察可以直接比较。
    out.into_iter()
        .map(|line| line.replace(tag, "TAG"))
        .collect()
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "需要设置 FIREGUARD_TEST_PG_URL 指向可用 PostgreSQL"]
async fn sqlite_and_postgres_agree_on_backend_scenario() {
    let url = match std::env::var("FIREGUARD_TEST_PG_URL") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!("未设置 FIREGUARD_TEST_PG_URL，跳过 PostgreSQL 跨形态对比");
            return;
        }
    };

    let dir = tempfile::tempdir().expect("创建临时目录");
    let sqlite = fg_store::init_database(&dir.path().join("cross.db").to_string_lossy())
        .await
        .expect("初始化 SQLite");
    let postgres = fg_store::init_database(&url)
        .await
        .expect("连接 PostgreSQL");

    let sqlite_tag = format!("s{}", uuid::Uuid::new_v4().simple());
    let pg_tag = format!("p{}", uuid::Uuid::new_v4().simple());
    let sqlite_view = run_backend_scenario(sqlite, &sqlite_tag).await;
    let pg_view = run_backend_scenario(postgres, &pg_tag).await;

    assert_eq!(
        sqlite_view, pg_view,
        "SQLite 与 PostgreSQL 的业务观察必须一致"
    );
}
