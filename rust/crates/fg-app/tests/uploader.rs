//! M2-04：对象存储回传（分片关闭判定、Copy/Move、重试、上限、审计）的回归测试。
//!
//! 全部用临时目录 + 可注入的 fake 上传器；不连接任何真实 S3/MinIO。

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use fg_app::uploader::{
    record_upload_audit, upload_closed_segments, upload_results, BlobUploader, UploadError,
    UploadInclude, UploadMode, UploadPolicy, UploadReport, UploadTask,
};
use tempfile::TempDir;

/// 记录调用顺序、可预置“远端已有 key”、可注入前 N 次失败的假上传器。
#[derive(Default)]
struct FakeUploader {
    existing: Mutex<HashSet<String>>,
    puts: Mutex<Vec<String>>,
    attempts: AtomicUsize,
    fail_first: usize,
}

impl FakeUploader {
    fn new() -> Self {
        Self::default()
    }

    fn with_existing(keys: &[&str]) -> Self {
        let fake = Self::new();
        fake.existing
            .lock()
            .expect("锁")
            .extend(keys.iter().map(|key| key.to_string()));
        fake
    }

    fn failing(times: usize) -> Self {
        Self {
            fail_first: times,
            ..Self::default()
        }
    }

    fn keys(&self) -> Vec<String> {
        self.puts.lock().expect("锁").clone()
    }
}

impl BlobUploader for FakeUploader {
    fn put_file(&self, key: &str, _path: &Path) -> Result<(), UploadError> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        if attempt <= self.fail_first {
            return Err(UploadError::Backend(format!("注入失败 #{attempt}")));
        }
        self.puts.lock().expect("锁").push(key.to_string());
        self.existing.lock().expect("锁").insert(key.to_string());
        Ok(())
    }

    fn list_keys(&self, prefix: &str) -> Result<Vec<String>, UploadError> {
        Ok(self
            .existing
            .lock()
            .expect("锁")
            .iter()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect())
    }
}

fn policy(mode: UploadMode, include: UploadInclude) -> UploadPolicy {
    UploadPolicy {
        mode,
        include,
        ..Default::default()
    }
}

/// 依次写入分片并留出间隔，保证修改时间递增（排序依据）。
fn write_segments(dir: &Path, files: &[(&str, &[u8])]) {
    for (name, bytes) in files {
        std::fs::write(dir.join(name), bytes).expect("写入分片");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write_playlist(dir: &Path, channel: &str, names: &[&str]) {
    let mut content = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    for name in names {
        content.push_str("#EXTINF:1.000,\n");
        content.push_str(name);
        content.push('\n');
    }
    std::fs::write(dir.join(format!("stream_{channel}.m3u8")), content).expect("写入播放列表");
}

#[test]
fn key_prefix_matches_storage_and_results_url_contract() {
    let segments = UploadTask::segments("t1", std::path::PathBuf::from("/tmp/videos"), false);
    assert_eq!(segments.remote_prefix, "storage/t1");
    assert_eq!(segments.key_for("s1.ts"), "storage/t1/s1.ts");

    let results = UploadTask::results("u1", "t1", std::path::PathBuf::from("/tmp/results"));
    assert_eq!(results.remote_prefix, "results/u1/t1");
    assert_eq!(results.key_for("a.jpg"), "results/u1/t1/a.jpg");
}

#[test]
fn running_task_uploads_only_closed_unreferenced_segments() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(
        dir.path(),
        &[
            ("a.ts", b"a"),
            ("b.ts", b"b"),
            ("c.ts", b"c"),
            ("d.ts", b"d"),
            ("e.ts", b"e"),
            ("f.ts", b"f"),
        ],
    );
    // c.ts 仍在播放列表里：即使不在“最新 2 个”范围内也必须跳过。
    write_playlist(dir.path(), "annotated", &["c.ts"]);

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), true);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::Segments),
        &task,
        &[],
    );

    // 最新 2 个（e/f）被 tail guard 排除；c 被播放列表排除。
    assert_eq!(
        uploader.keys(),
        vec!["storage/t1/a.ts", "storage/t1/b.ts", "storage/t1/d.ts"]
    );
    assert_eq!(report.uploaded, 3);
    assert_eq!(report.failed, 0);
}

#[test]
fn stopped_task_uploads_segments_still_listed_in_playlist() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a"), ("b.ts", b"b")]);
    // FFmpeg 已经退出：播放列表是最终快照，不能据此判定“还在写”。
    write_playlist(dir.path(), "annotated", &["a.ts", "b.ts"]);

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::Segments),
        &task,
        &[],
    );

    assert_eq!(
        uploader.keys(),
        vec!["storage/t1/a.ts", "storage/t1/b.ts"],
        "停止后最终 HLS 窗口也必须回传"
    );
    assert_eq!(report.uploaded, 2);
}

#[test]
fn active_refs_are_protected_from_upload_side_effects() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a"), ("b.ts", b"b")]);

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::Segments),
        &task,
        &["storage/t1/b.ts".to_string()],
    );

    assert_eq!(uploader.keys(), vec!["storage/t1/a.ts"]);
    assert_eq!(report.uploaded, 1);
}

#[test]
fn already_uploaded_keys_are_skipped() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a"), ("b.ts", b"b")]);

    let uploader = FakeUploader::with_existing(&["storage/t1/a.ts"]);
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::Segments),
        &task,
        &[],
    );

    assert_eq!(
        uploader.keys(),
        vec!["storage/t1/b.ts"],
        "同名 key 不应重传"
    );
    assert_eq!(report.uploaded, 1);
    assert_eq!(report.skipped, 1);
    // 跳过的不计算摘要，也不进入报告字节数。
    assert_eq!(report.digests.len(), 1);
    assert_eq!(report.bytes, 1);
}

#[test]
fn copy_mode_keeps_local_segments_and_reports_digests() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"alpha"), ("b.ts", b"beta")]);

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::Segments),
        &task,
        &[],
    );

    assert!(dir.path().join("a.ts").is_file());
    assert!(dir.path().join("b.ts").is_file());
    assert_eq!(report.uploaded, 2);
    assert_eq!(report.bytes, 9);
    let expected = fg_media::evidence::sha256_file(dir.path().join("b.ts")).expect("摘要");
    assert!(report
        .digests
        .iter()
        .any(|(key, digest)| key == "storage/t1/b.ts" && *digest == expected));
}

#[test]
fn move_mode_deletes_stopped_segments_but_keeps_manifest() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a"), ("b.ts", b"b")]);
    std::fs::write(
        dir.path().join("evidence_manifest.json"),
        br#"{"chain_root":"00"}"#,
    )
    .expect("写入清单");

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Move, UploadInclude::Segments),
        &task,
        &[],
    );

    assert!(
        !dir.path().join("a.ts").exists(),
        "Move 模式应删除已回传分片"
    );
    assert!(!dir.path().join("b.ts").exists());
    assert!(
        dir.path().join("evidence_manifest.json").is_file(),
        "证据清单必须保留在本地以支持导出/校验"
    );
    assert_eq!(report.uploaded, 3, "两个分片 + 证据清单");
}

#[test]
fn move_mode_never_deletes_files_of_running_task() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a"), ("b.ts", b"b")]);

    let mut running_policy = policy(UploadMode::Move, UploadInclude::Segments);
    running_policy.tail_guard = 0;

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), true);
    let report = upload_closed_segments(&uploader, &running_policy, &task, &[]);

    assert_eq!(report.uploaded, 2);
    assert!(
        dir.path().join("a.ts").is_file() && dir.path().join("b.ts").is_file(),
        "运行中任务的本地分片不能被 Move 删除"
    );
}

#[cfg(windows)]
#[test]
// 仅 Windows 生效；此处恢复可写就是 Windows 的语义，不存在“world writable”问题。
#[allow(clippy::permissions_set_readonly_false)]
fn move_mode_delete_failure_is_only_a_warning() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a")]);
    let path = dir.path().join("a.ts");
    let mut permissions = std::fs::metadata(&path).expect("元数据").permissions();
    // Windows 上只读文件无法删除，用来覆盖“删除失败只告警”分支。
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions).expect("设为只读");

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Move, UploadInclude::Segments),
        &task,
        &[],
    );

    assert_eq!(report.uploaded, 1);
    assert_eq!(report.failed, 0, "删除失败不能算上传失败");
    assert!(path.is_file(), "删除失败时必须保留本地文件");

    let mut permissions = std::fs::metadata(&path).expect("元数据").permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(&path, permissions).expect("恢复可写");
}

#[test]
fn failed_upload_retries_three_times_then_counts_failed() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a")]);

    let uploader = FakeUploader::failing(usize::MAX);
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::Segments),
        &task,
        &[],
    );

    assert_eq!(
        uploader.attempts.load(Ordering::SeqCst),
        3,
        "单文件最多 3 次"
    );
    assert_eq!(report.failed, 1);
    assert_eq!(report.uploaded, 0);
    assert_eq!(report.errors.len(), 1);
}

#[test]
fn transient_failures_are_retried_until_success() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a")]);

    let uploader = FakeUploader::failing(2);
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::Segments),
        &task,
        &[],
    );

    assert_eq!(uploader.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(report.uploaded, 1);
    assert_eq!(report.failed, 0);
}

#[test]
fn round_file_limit_is_enforced() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(
        dir.path(),
        &[
            ("a.ts", b"a"),
            ("b.ts", b"b"),
            ("c.ts", b"c"),
            ("d.ts", b"d"),
        ],
    );

    let mut limited = policy(UploadMode::Copy, UploadInclude::Segments);
    limited.max_files_per_round = 2;

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(&uploader, &limited, &task, &[]);

    assert_eq!(report.uploaded, 2, "单轮最多尝试 2 个文件");
    assert_eq!(uploader.keys().len(), 2);
}

#[test]
fn byte_budget_stops_round() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(
        dir.path(),
        &[("a.ts", b"0123456789"), ("b.ts", b"0123456789")],
    );

    let mut limited = policy(UploadMode::Copy, UploadInclude::Segments);
    limited.max_bytes_per_round = 10;

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(&uploader, &limited, &task, &[]);

    assert_eq!(report.uploaded, 1, "达到字节上限后停止本轮");
    assert_eq!(report.bytes, 10);
}

#[test]
fn results_upload_uses_results_prefix_and_includes_manifest() {
    let dir = TempDir::new().expect("临时目录");
    std::fs::write(dir.path().join("annotated_a.jpg"), b"image").expect("写入结果");
    std::fs::write(dir.path().join("evidence_manifest.json"), b"{}").expect("写入清单");

    let uploader = FakeUploader::new();
    let task = UploadTask::results("u1", "t1", dir.path());
    let report = upload_results(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::SegmentsAndResults),
        &task,
    );

    assert_eq!(
        uploader.keys(),
        vec![
            "results/u1/t1/annotated_a.jpg",
            "results/u1/t1/evidence_manifest.json"
        ]
    );
    assert_eq!(report.uploaded, 2);
}

#[test]
fn results_are_skipped_when_include_is_segments_only() {
    let dir = TempDir::new().expect("临时目录");
    std::fs::write(dir.path().join("annotated_a.jpg"), b"image").expect("写入结果");

    let uploader = FakeUploader::new();
    let task = UploadTask::results("u1", "t1", dir.path());
    let report = upload_results(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::Segments),
        &task,
    );

    assert!(uploader.keys().is_empty());
    assert_eq!(report, UploadReport::default());
}

#[test]
fn manifest_is_uploaded_even_when_key_exists() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a")]);
    std::fs::write(dir.path().join("evidence_manifest.json"), b"{}").expect("写入清单");

    let uploader =
        FakeUploader::with_existing(&["storage/t1/a.ts", "storage/t1/evidence_manifest.json"]);
    let task = UploadTask::segments("t1", dir.path(), false);
    let report = upload_closed_segments(
        &uploader,
        &policy(UploadMode::Copy, UploadInclude::Segments),
        &task,
        &[],
    );

    assert_eq!(
        uploader.keys(),
        vec!["storage/t1/evidence_manifest.json"],
        "清单会随停止/导出重生成，必须覆盖上传"
    );
    assert_eq!(report.uploaded, 1);
    assert_eq!(report.skipped, 1);
}

#[test]
fn off_mode_uploads_nothing() {
    let dir = TempDir::new().expect("临时目录");
    write_segments(dir.path(), &[("a.ts", b"a")]);

    let uploader = FakeUploader::new();
    let task = UploadTask::segments("t1", dir.path(), false);
    let disabled = UploadPolicy::disabled();
    assert!(!disabled.is_enabled());

    let report = upload_closed_segments(&uploader, &disabled, &task, &[]);
    assert_eq!(report, UploadReport::default());
    assert!(uploader.keys().is_empty());
    assert_eq!(uploader.attempts.load(Ordering::SeqCst), 0);
}

#[test]
fn upload_mode_parsing_is_safe_by_default() {
    assert_eq!(UploadMode::parse(" copy "), UploadMode::Copy);
    assert_eq!(UploadMode::parse("MOVE"), UploadMode::Move);
    assert_eq!(UploadMode::parse("off"), UploadMode::Off);
    assert_eq!(UploadMode::parse(""), UploadMode::Off);
    assert_eq!(UploadMode::parse("pause"), UploadMode::Off);
    assert!(!UploadMode::Off.is_enabled());
    assert!(UploadMode::Copy.is_enabled());
}

#[tokio::test]
async fn audit_entry_records_upload_counts() {
    let dir = TempDir::new().expect("临时目录");
    let pool = fg_store::db::init_pool(&dir.path().join("store.db"))
        .await
        .expect("初始化数据库");
    let report = UploadReport {
        uploaded: 2,
        skipped: 1,
        failed: 1,
        bytes: 4096,
        errors: vec!["storage/t1/c.ts：注入失败".to_string()],
        digests: Vec::new(),
    };

    record_upload_audit(
        fg_store::Database::Sqlite(pool.clone()),
        "t1",
        "u1",
        "storage/t1",
        &report,
    )
    .await
    .expect("写入审计");

    let rows = fg_store::audit::AuditRepository::new(pool)
        .list(10, 0)
        .await
        .expect("查询审计");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, "blob.upload");
    assert_eq!(rows[0].resource, "storage/t1");
    assert_eq!(rows[0].user_id, "u1");
    assert_eq!(rows[0].result, "failure");

    let detail: serde_json::Value = serde_json::from_str(&rows[0].detail).expect("解析 detail");
    assert_eq!(detail["task_id"], "t1");
    assert_eq!(detail["files"], 2);
    assert_eq!(detail["skipped"], 1);
    assert_eq!(detail["failed"], 1);
    assert_eq!(detail["bytes"], 4096);
}
