//! 便携版端口实现的行为测试（P-C01）。
//!
//! 覆盖 `Repository<TaskEntity>`、`BlobStore` 与 `ModelCatalog` 三个端口：
//! 仓储的增删查与可见性过滤、本地对象存储的往返/分片/越界拒绝、
//! 模型目录的注册校验与版本/许可证/灰度查询。

use fg_contracts::events::HealthStatus;
use fg_contracts::ports::blob_store::{BlobStore, BlobStoreError};
use fg_contracts::ports::model_catalog::{
    CatalogError, HealthProbe, HealthProbeKind, InputSchema, LicenseInfo, ModelCatalog,
    ModelMetadata, OutputSchema, ResourceProfile,
};
use fg_contracts::ports::repository::{ListFilter, Repository, ViewerContext};
use fg_domain::provenance::BackendKind;
use fg_domain::result::OutputKind;
use fg_store::db::init_pool;
use fg_store::ports::{LocalBlobStore, SqliteModelCatalog, SqliteTaskRepository, TaskEntity};
use fg_store::repo::UserRepository;
use tempfile::TempDir;

const NOW: &str = "2026-01-01 08:00:00";

async fn temp_pool() -> (TempDir, fg_store::DbPool) {
    let dir = tempfile::tempdir().expect("创建临时目录");
    let pool = init_pool(&dir.path().join("store.db"))
        .await
        .expect("初始化数据库");
    (dir, pool)
}

async fn seed_users(pool: &fg_store::DbPool) {
    let users = UserRepository::new(pool.clone());
    users.insert("u1", "alice", "hash", NOW).await.unwrap();
    users.insert("u2", "bob", "hash", NOW).await.unwrap();
}

fn task(id: &str, user_id: &str, name: &str) -> TaskEntity {
    TaskEntity {
        id: id.to_string(),
        user_id: user_id.to_string(),
        org_id: None,
        name: name.to_string(),
        status: "pending".to_string(),
        task_type: "stream".to_string(),
    }
}

fn viewer(user_id: &str, is_admin: bool) -> ViewerContext {
    ViewerContext {
        user_id: user_id.to_string(),
        org_id: None,
        is_admin,
    }
}

#[tokio::test]
async fn task_repository_crud_and_visibility() {
    let (_dir, pool) = temp_pool().await;
    seed_users(&pool).await;
    let repo = SqliteTaskRepository::new(pool);

    repo.insert(&task("t1", "u1", "alpha")).await.unwrap();
    repo.insert(&task("t2", "u2", "beta")).await.unwrap();

    assert_eq!(repo.get("t1").await.unwrap().unwrap().name, "alpha");
    assert!(repo.get("missing").await.unwrap().is_none());

    let mut updated = task("t1", "u1", "alpha-renamed");
    updated.status = "running".to_string();
    repo.update(&updated).await.unwrap();
    let loaded = repo.get("t1").await.unwrap().unwrap();
    assert_eq!(loaded.name, "alpha-renamed");
    assert_eq!(loaded.status, "running");

    // 管理员可见全部。
    let admin = viewer("admin", true);
    assert_eq!(
        repo.list_visible(&admin, &ListFilter::default())
            .await
            .unwrap()
            .len(),
        2
    );

    // 普通用户只看自己的任务。
    let alice = viewer("u1", false);
    let visible = repo
        .list_visible(&alice, &ListFilter::default())
        .await
        .unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, "t1");

    // 显式属主过滤在可见性之上再收窄。
    let owner_filter = ListFilter {
        owner_user_id: Some("u2".to_string()),
        ..Default::default()
    };
    let filtered = repo.list_visible(&admin, &owner_filter).await.unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "t2");

    // 任务表没有组织列，显式组织过滤必须返回空而不是全量。
    let org_filter = ListFilter {
        org_id: Some("org-1".to_string()),
        ..Default::default()
    };
    assert!(repo
        .list_visible(&admin, &org_filter)
        .await
        .unwrap()
        .is_empty());

    // 分页。
    let paged = ListFilter {
        limit: Some(1),
        offset: 1,
        ..Default::default()
    };
    assert_eq!(repo.list_visible(&admin, &paged).await.unwrap().len(), 1);

    assert!(repo.delete("t1").await.unwrap());
    assert!(repo.get("t1").await.unwrap().is_none());
    assert!(!repo.delete("t1").await.unwrap());
}

#[tokio::test]
async fn task_repository_transaction_commit_and_rollback() {
    let (_dir, pool) = temp_pool().await;
    seed_users(&pool).await;
    let repo = SqliteTaskRepository::new(pool);

    let mut tx = repo.begin().await.unwrap();
    tx.insert(task("t3", "u1", "gamma")).await.unwrap();
    // commit 前不可见。
    assert!(repo.get("t3").await.unwrap().is_none());
    tx.commit().await.unwrap();
    assert!(repo.get("t3").await.unwrap().is_some());

    let mut tx = repo.begin().await.unwrap();
    tx.insert(task("t4", "u1", "delta")).await.unwrap();
    tx.rollback().await.unwrap();
    assert!(repo.get("t4").await.unwrap().is_none());
}

fn blob_store() -> (TempDir, TempDir, LocalBlobStore) {
    let results = tempfile::tempdir().expect("结果目录");
    let video = tempfile::tempdir().expect("录像目录");
    let store = LocalBlobStore::new(results.path().to_path_buf(), video.path().to_path_buf());
    (results, video, store)
}

#[tokio::test]
async fn local_blob_store_roundtrip_and_path_guard() {
    let (_results, _video, store) = blob_store();

    let meta = store.put("task-1/a.bin", b"hello").await.unwrap();
    assert_eq!(meta.size_bytes, 5);
    assert_eq!(meta.key, "task-1/a.bin");
    assert_eq!(store.get("task-1/a.bin").await.unwrap(), b"hello");

    let listed = store.list("task-1/").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key, "task-1/a.bin");

    // 越界/绝对路径必须拒绝。
    assert!(matches!(
        store.put("../escape.bin", b"x").await,
        Err(BlobStoreError::Backend(_))
    ));
    assert!(store.get("/etc/passwd").await.is_err());
    assert!(store.list("../").await.is_err());

    // 本地实现返回受鉴权保护的相对路径而不是签名 URL。
    let signed = store.presign_get("task-1/a.bin", 60).await.unwrap();
    assert_eq!(signed.url, "/storage/task-1/a.bin");
    assert!(signed.expires_at_ms > 0);

    // 删除幂等。
    store.delete("task-1/a.bin").await.unwrap();
    store.delete("task-1/a.bin").await.unwrap();
    assert!(matches!(
        store.get("task-1/a.bin").await,
        Err(BlobStoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn local_blob_store_multipart_merges_parts() {
    let (_results, _video, store) = blob_store();

    let upload = store.create_multipart("clips/x.mp4").await.unwrap();
    store
        .upload_part(&upload.upload_id, 1, b"abc")
        .await
        .unwrap();
    store
        .upload_part(&upload.upload_id, 2, b"def")
        .await
        .unwrap();
    let meta = store.complete_multipart(&upload.upload_id).await.unwrap();
    assert_eq!(meta.key, "clips/x.mp4");
    assert_eq!(meta.size_bytes, 6);
    assert_eq!(store.get("clips/x.mp4").await.unwrap(), b"abcdef");

    // 暂存目录不应出现在业务列举结果中。
    let listed = store.list("").await.unwrap();
    assert_eq!(listed.len(), 1);

    // 分片号不连续时必须拒绝。
    let broken = store.create_multipart("clips/y.mp4").await.unwrap();
    store
        .upload_part(&broken.upload_id, 2, b"zz")
        .await
        .unwrap();
    assert!(matches!(
        store.complete_multipart(&broken.upload_id).await,
        Err(BlobStoreError::InvalidPart(_))
    ));
    assert!(matches!(
        store.upload_part(&broken.upload_id, 0, b"zz").await,
        Err(BlobStoreError::InvalidPart(_))
    ));
}

fn metadata(version: &str, class_names: Vec<String>) -> ModelMetadata {
    ModelMetadata {
        model_id: "m1".to_string(),
        version: version.to_string(),
        output_kind: OutputKind::Bbox,
        input_schema: InputSchema {
            modalities: vec!["rgb".to_string()],
            width: Some(640),
            height: Some(640),
            channels: Some(3),
            sample_rate_hz: None,
            normalization: Some("scale_0_1".to_string()),
        },
        output_schema: OutputSchema {
            output_kind: OutputKind::Bbox,
            fields: vec!["boxes".to_string()],
        },
        class_names,
        label_config: Default::default(),
        license: LicenseInfo {
            spdx_id: "Apache-2.0".to_string(),
            source: "official-release".to_string(),
        },
        resource_profile: ResourceProfile {
            recommended_batch_size: 1,
            peak_gpu_memory_mb: None,
            typical_latency_ms: Some(30.0),
        },
        backend: BackendKind::InProcess,
        execution_provider: "cpu".to_string(),
        health_probe: HealthProbe {
            kind: HealthProbeKind::Passive,
            interval_ms: None,
            timeout_ms: None,
        },
    }
}

#[tokio::test]
async fn model_catalog_register_validate_and_metadata() {
    let (_dir, pool) = temp_pool().await;
    let catalog = SqliteModelCatalog::new(pool);

    let invalid = metadata("1.0.0", Vec::new());
    assert!(matches!(
        catalog.register(invalid).await,
        Err(CatalogError::InvalidMetadata(issues)) if !issues.is_empty()
    ));

    let registration = catalog
        .register(metadata("1.0.0", vec!["fire".to_string()]))
        .await
        .unwrap();
    assert_eq!(registration.model_id, "m1");

    assert!(matches!(
        catalog
            .register(metadata("1.0.0", vec!["fire".to_string()]))
            .await,
        Err(CatalogError::AlreadyExists(_))
    ));

    let report = catalog.validate("m1", "1.0.0").await.unwrap();
    assert!(report.ok);
    assert!(report.issues.is_empty());

    assert_eq!(catalog.list_versions("m1").await.unwrap(), vec!["1.0.0"]);

    let license = catalog.license("m1", "1.0.0").await.unwrap();
    assert_eq!(license.spdx_id, "Apache-2.0");

    assert_eq!(
        catalog.health("m1", "1.0.0").await.unwrap(),
        HealthStatus::Healthy
    );

    assert!(matches!(
        catalog.set_canary("m1", "1.0.0", 101).await,
        Err(CatalogError::InvalidMetadata(_))
    ));
    let canary = catalog.set_canary("m1", "1.0.0", 50).await.unwrap();
    assert_eq!(canary.percent, 50);

    assert!(matches!(
        catalog.validate("m1", "9.9.9").await,
        Err(CatalogError::NotFound(_))
    ));
}
