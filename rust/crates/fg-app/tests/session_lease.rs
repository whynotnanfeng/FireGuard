//! M2-05：会话归属 claim/release/resume 的 SQLite 回归测试。

use fg_store::db;
use fg_store::repo::{NewTask, RecordRepository, TaskRepository, TrackWrite, UserRepository};
use tempfile::TempDir;

const NOW: &str = "2026-01-01 00:00:00";

async fn setup() -> (TempDir, fg_store::DbPool, TaskRepository) {
    let dir = tempfile::tempdir().expect("临时目录");
    let pool = db::init_pool(&dir.path().join("session.db"))
        .await
        .expect("初始化数据库");
    UserRepository::new(pool.clone())
        .insert("u1", "alice", "hash", NOW)
        .await
        .expect("创建用户");
    let repo = TaskRepository::new(pool.clone());
    for id in ["t1", "t2"] {
        repo.insert_task(&NewTask {
            id,
            user_id: "u1",
            name: id,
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
    (dir, pool, repo)
}

#[tokio::test]
async fn claim_release_allows_other_owner_and_resume_keeps_track_ids() {
    let (_dir, pool, repo) = setup().await;

    assert!(repo
        .claim_session("t1", "portable-desktop-100", "s1")
        .await
        .expect("首次抢占"));
    // 其他进程持有期间不能双启。
    assert!(!repo
        .claim_session("t1", "portable-desktop-200", "s2")
        .await
        .expect("他人抢占"));

    repo.release_session("t1", "portable-desktop-100")
        .await
        .expect("释放会话");
    assert!(repo.session_owner("t1").await.expect("读取归属").is_none());

    // 续存：新会话重新抢占，session_id 更新。
    assert!(repo
        .claim_session("t1", "portable-desktop-200", "s2")
        .await
        .expect("重新抢占"));
    let row = repo.find("t1").await.expect("查询").expect("任务存在");
    assert_eq!(row.session_id, "s2");

    // 历史 track_id 续接：新一轮从 MAX(track_id)+1 开始。
    assert_eq!(repo.max_track_id("t1").await.expect("历史最大 ID"), 0);
    RecordRepository::new(pool)
        .write_batch(
            &[],
            &[TrackWrite {
                task_id: "t1".to_string(),
                id: "t1-7".to_string(),
                track_id: 7,
                event_type: "Enter".to_string(),
                class_name: "fire".to_string(),
                confidence: 0.9,
                bbox_json: "[0,0,1,1]".to_string(),
                entered_at: NOW.to_string(),
                ..Default::default()
            }],
        )
        .await
        .expect("写入历史事件");
    assert_eq!(repo.max_track_id("t1").await.expect("历史最大 ID"), 7);

    // 再次停止并续存，track_id 仍从历史最大值继续，不会回到 0。
    repo.release_session("t1", "portable-desktop-200")
        .await
        .expect("释放会话");
    assert!(repo
        .claim_session("t1", "portable-desktop-200", "s3")
        .await
        .expect("续存重入"));
    assert_eq!(repo.max_track_id("t1").await.expect("历史最大 ID"), 7);
    assert_eq!(
        repo.find("t1")
            .await
            .expect("查询")
            .expect("任务存在")
            .session_id,
        "s3"
    );
}

#[tokio::test]
async fn reconcile_clears_stale_owner_but_keeps_running_session() {
    let (_dir, _pool, repo) = setup().await;

    // 上一进程遗留的 pending 会话：可被清理接管。
    assert!(repo
        .claim_session("t1", "portable-desktop-1", "s1")
        .await
        .expect("抢占"));
    repo.stop_stream("t1", NOW).await.expect("置为 pending");
    let cleared = repo
        .reconcile_stale_sessions("portable-desktop-2")
        .await
        .expect("清理残留会话");
    assert_eq!(cleared, 1);
    assert!(repo.session_owner("t1").await.expect("读取归属").is_none());
    assert!(repo
        .claim_session("t1", "portable-desktop-2", "s2")
        .await
        .expect("清理后可接管"));
    repo.release_session("t1", "portable-desktop-2")
        .await
        .expect("释放接管会话");

    // 其他存活节点持有的 running 会话不能被本进程清掉。
    assert!(repo
        .claim_session("t2", "platform-worker-9", "s9")
        .await
        .expect("抢占运行任务"));
    repo.mark_stream_running("t2", NOW, NOW)
        .await
        .expect("置为 running");
    assert_eq!(
        repo.reconcile_stale_sessions("portable-desktop-2")
            .await
            .expect("清理残留会话"),
        0
    );
    assert_eq!(
        repo.session_owner("t2").await.expect("读取归属"),
        Some("platform-worker-9".to_string())
    );
}
