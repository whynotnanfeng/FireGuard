//! 数据库后端选择（M1-01/M1-05）。
//!
//! 覆盖 `FIREGUARD_DATABASE_URL` 的优先级、SQLite 默认路径，以及便携版二进制
//! 配置 PostgreSQL 时的明确启动错误。真正的 PostgreSQL 装配用例默认 `#[ignore]`，
//! 需要 `FIREGUARD_TEST_PG_URL` 指向可用实例。
//!
//! PostgreSQL 本地验证：
//!
//! ```powershell
//! docker run --rm -e POSTGRES_PASSWORD=fg -e POSTGRES_DB=fg -p 5433:5432 -d postgres:16
//! $env:FIREGUARD_TEST_PG_URL="postgres://postgres:fg@127.0.0.1:5433/fg"
//! cargo test -p fg-app --features postgres --test database_target -- --ignored
//! ```

use std::path::Path;
use std::sync::Mutex;

#[cfg(feature = "postgres")]
use fg_app::boot::open_database;
use fg_app::boot::{database_target, ensure_backend_supported};
use fg_contracts::config::Config;

/// 环境变量是进程级共享状态，并行用例必须串行修改。
static ENV_GATE: Mutex<()> = Mutex::new(());

struct EnvGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let old = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, old }
    }

    fn remove(key: &'static str) -> Self {
        let old = std::env::var(key).ok();
        std::env::remove_var(key);
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

/// 构造指向临时数据目录的配置；SQLite 默认库路径即 `{data_dir}/fire_detection.db`。
fn test_config(dir: &Path) -> Config {
    std::env::set_var(
        "FIREGUARD_DATA_DIR",
        dir.to_str().expect("临时目录必须是 UTF-8"),
    );
    let mut cfg = Config::load().expect("加载测试配置");
    cfg.db_path = dir.join("fire_detection.db");
    cfg
}

fn gate() -> std::sync::MutexGuard<'static, ()> {
    ENV_GATE.lock().unwrap_or_else(|err| err.into_inner())
}

#[test]
fn default_target_is_sqlite_under_data_dir() {
    let _gate = gate();
    let _env = EnvGuard::remove("FIREGUARD_DATABASE_URL");
    let dir = tempfile::tempdir().expect("创建临时目录");
    let cfg = test_config(dir.path());

    let target = database_target(&cfg);
    assert_eq!(
        target,
        format!("sqlite://{}", cfg.db_path.display()),
        "未配置环境变量时必须回落到数据目录下的 SQLite 文件"
    );
    assert!(ensure_backend_supported(&target).is_ok());
}

#[test]
fn postgres_env_url_takes_precedence() {
    let _gate = gate();
    let dir = tempfile::tempdir().expect("创建临时目录");
    let cfg = test_config(dir.path());
    let url = "postgres://u:p@127.0.0.1:5433/fg";
    let _env = EnvGuard::set("FIREGUARD_DATABASE_URL", url);

    assert_eq!(database_target(&cfg), url, "环境变量必须优先于默认 SQLite");
}

#[test]
fn sqlite_env_url_is_kept_verbatim() {
    let _gate = gate();
    let dir = tempfile::tempdir().expect("创建临时目录");
    let cfg = test_config(dir.path());
    let url = format!("sqlite://{}", dir.path().join("custom.db").display());
    let _env = EnvGuard::set("FIREGUARD_DATABASE_URL", &url);

    assert_eq!(database_target(&cfg), url);
}

#[test]
fn blank_env_url_falls_back_to_sqlite() {
    let _gate = gate();
    let dir = tempfile::tempdir().expect("创建临时目录");
    let cfg = test_config(dir.path());
    let _env = EnvGuard::set("FIREGUARD_DATABASE_URL", "   ");

    assert_eq!(
        database_target(&cfg),
        format!("sqlite://{}", cfg.db_path.display()),
        "空白环境变量视为未配置"
    );
}

#[cfg(not(feature = "postgres"))]
#[test]
fn portable_binary_rejects_postgres_target() {
    let err = ensure_backend_supported("postgres://u:p@127.0.0.1:5432/fg")
        .expect_err("便携版必须拒绝 PostgreSQL 连接串");
    let message = err.to_string();
    assert!(
        message.contains("中心版") && message.contains("postgres feature"),
        "错误必须说明改用中心版二进制，实际: {message}"
    );
    assert!(ensure_backend_supported("sqlite://data/fire_detection.db").is_ok());
}

#[cfg(feature = "postgres")]
#[test]
fn platform_binary_accepts_postgres_target() {
    assert!(ensure_backend_supported("postgres://u:p@127.0.0.1:5432/fg").is_ok());
    assert!(ensure_backend_supported("postgresql://u:p@127.0.0.1:5432/fg").is_ok());
}

/// 中心版装配：`open_database` 按 PG URL 建库并迁移，随后用统一仓储读写。
#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "需要设置 FIREGUARD_TEST_PG_URL 指向可用 PostgreSQL"]
// 环境变量是进程级状态；该用例被 ignore 时串行执行，持有锁跨 await 是刻意为之。
#[allow(clippy::await_holding_lock)]
async fn postgres_boot_assembly_creates_and_reads_task() {
    use fg_store::repo::{NewTask, TaskRepository, UserRepository};

    let _gate = gate();
    let url = match std::env::var("FIREGUARD_TEST_PG_URL") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!("未设置 FIREGUARD_TEST_PG_URL，跳过 PostgreSQL 装配测试");
            return;
        }
    };
    let dir = tempfile::tempdir().expect("创建临时目录");
    let cfg = test_config(dir.path());
    let url = url.trim().to_string();
    let _env = EnvGuard::set("FIREGUARD_DATABASE_URL", &url);

    let database = open_database(&cfg).await.expect("按 PG URL 装配数据库");
    assert!(database.is_postgres(), "必须路由到 PostgreSQL");

    let tag = format!("{}-{}", std::process::id(), fg_domain::time::now_epoch_ms());
    let user_id = format!("u-{tag}");
    let task_id = format!("t-{tag}");
    UserRepository::from_database(database.clone())
        .insert(
            &user_id,
            &format!("user-{tag}"),
            "hash",
            "2026-01-01 08:00:00",
        )
        .await
        .expect("创建用户");
    TaskRepository::from_database(database.clone())
        .insert_task(&NewTask {
            id: &task_id,
            user_id: &user_id,
            name: "pg-target-task",
            task_type: "stream",
            input_types: "rgb",
            source_type: "rtsp",
            description: "",
            detection_config: "{}",
            use_gpu: 0,
            org_id: "",
            tenant_id: "",
            created_at: "2026-01-01 08:00:00",
        })
        .await
        .expect("创建任务");
    let found = TaskRepository::from_database(database.clone())
        .find(&task_id)
        .await
        .expect("查询任务")
        .expect("任务必须存在");
    assert_eq!(found.user_id, user_id);

    database.close().await;
}
