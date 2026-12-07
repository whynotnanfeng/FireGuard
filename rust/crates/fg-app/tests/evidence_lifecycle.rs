//! M2-04：证据清单生成/校验与生命周期决策接线的回归测试。

use std::path::Path;

use fg_app::engine::{
    apply_lifecycle_action, collect_stream_evidence, plan_stopped_segments,
    write_file_evidence_manifest, write_stream_evidence_manifest, EVIDENCE_MANIFEST_FILE,
};
use fg_media::evidence::{verify_manifest, EvidencePolicy, SegmentStat};
use tempfile::TempDir;

fn write(dir: &Path, name: &str, bytes: &[u8]) {
    std::fs::write(dir.join(name), bytes).expect("写入测试文件");
}

fn playlist(dir: &Path, channel: &str, names: &[&str]) {
    let mut content = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    for name in names {
        content.push_str("#EXTINF:1.000,\n");
        content.push_str(name);
        content.push('\n');
    }
    write(dir, &format!("stream_{channel}.m3u8"), content.as_bytes());
}

#[test]
fn stream_manifest_hashes_segments_and_verifies() {
    let dir = TempDir::new().expect("临时目录");
    playlist(
        dir.path(),
        "annotated",
        &["stream_annotated1.ts", "stream_annotated2.ts"],
    );
    write(dir.path(), "stream_annotated1.ts", b"first");
    write(dir.path(), "stream_annotated2.ts", b"second");

    let manifest =
        write_stream_evidence_manifest(dir.path(), "task-1", "session-1").expect("生成清单");

    assert_eq!(manifest.task_id, "task-1");
    assert_eq!(manifest.session_id, "session-1");
    assert_eq!(manifest.segments.len(), 2);
    assert_eq!(manifest.chain_root.len(), 64);
    assert_eq!(manifest.segments[0].start_pts_ms, 0);
    assert_eq!(manifest.segments[0].end_pts_ms, 1_000);
    assert_eq!(manifest.segments[1].start_pts_ms, 1_000);
    assert_eq!(manifest.segments[1].end_pts_ms, 2_000);
    assert!(dir.path().join(EVIDENCE_MANIFEST_FILE).is_file());
    verify_manifest(&manifest, |file| dir.path().join(file)).expect("清单自检通过");
}

#[test]
fn stream_manifest_falls_back_to_raw_when_annotated_missing() {
    let dir = TempDir::new().expect("临时目录");
    playlist(dir.path(), "rgb", &["stream_rgb5.ts"]);
    write(dir.path(), "stream_rgb5.ts", b"raw");

    let segments = collect_stream_evidence(dir.path());
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].file, "stream_rgb5.ts");
}

#[test]
fn stream_manifest_skips_segments_already_cleaned() {
    let dir = TempDir::new().expect("临时目录");
    playlist(dir.path(), "annotated", &["gone.ts", "kept.ts"]);
    write(dir.path(), "kept.ts", b"kept");

    let segments = collect_stream_evidence(dir.path());
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].file, "kept.ts");
}

#[test]
fn file_manifest_covers_outputs_and_is_not_self_nested() {
    let dir = TempDir::new().expect("临时目录");
    write(dir.path(), "annotated_a.jpg", b"image");
    write(dir.path(), "detections_annotated_a.jpg.json", b"[]");

    let first = write_file_evidence_manifest(dir.path(), "task-2", "").expect("生成清单");
    assert_eq!(first.segments.len(), 2);
    assert!(first
        .segments
        .iter()
        .all(|segment| segment.start_pts_ms == 0));

    let second = write_file_evidence_manifest(dir.path(), "task-2", "").expect("重新生成清单");
    assert_eq!(second.segments.len(), 2, "清单文件本身不能进入清单");
    assert!(second
        .segments
        .iter()
        .all(|segment| segment.file != EVIDENCE_MANIFEST_FILE));
}

#[test]
fn lifecycle_plan_keeps_active_segments_and_only_deletes_listed_files() {
    let dir = TempDir::new().expect("临时目录");
    write(dir.path(), "old.ts", b"old");
    write(dir.path(), "active.ts", b"active");
    write(dir.path(), "fresh.ts", b"fresh");

    let now = 10 * 3_600_000i64;
    let stats = vec![
        SegmentStat {
            file: "old.ts".to_string(),
            size_bytes: 3,
            modified_at_ms: now - 2 * 3_600_000,
        },
        SegmentStat {
            file: "active.ts".to_string(),
            size_bytes: 6,
            modified_at_ms: now - 2 * 3_600_000,
        },
        SegmentStat {
            file: "fresh.ts".to_string(),
            size_bytes: 5,
            modified_at_ms: now - 60_000,
        },
    ];
    let policy = EvidencePolicy {
        retention_hours: 1.0,
        max_total_bytes: 0,
    };
    let action = plan_stopped_segments(&policy, now, &stats, &["active.ts".to_string()]);
    assert_eq!(action.delete, vec!["old.ts"]);

    let freed = apply_lifecycle_action(dir.path(), &action);
    assert_eq!(freed, 3);
    assert!(!dir.path().join("old.ts").exists());
    assert!(dir.path().join("active.ts").exists(), "活动引用绝不能删");
    assert!(dir.path().join("fresh.ts").exists());
}

#[test]
fn lifecycle_plan_deletes_oldest_first_when_over_quota() {
    let now = 10_000_000i64;
    let stats = vec![
        SegmentStat {
            file: "newest.ts".to_string(),
            size_bytes: 100,
            modified_at_ms: now - 1_000,
        },
        SegmentStat {
            file: "oldest.ts".to_string(),
            size_bytes: 100,
            modified_at_ms: now - 3_000,
        },
        SegmentStat {
            file: "middle.ts".to_string(),
            size_bytes: 100,
            modified_at_ms: now - 2_000,
        },
    ];
    let policy = EvidencePolicy {
        retention_hours: 0.0,
        max_total_bytes: 150,
    };
    let action = plan_stopped_segments(&policy, now, &stats, &[]);
    assert_eq!(action.delete, vec!["oldest.ts", "middle.ts"]);
    assert_eq!(action.keep, vec!["newest.ts"]);
}

#[test]
fn resumed_task_segments_are_not_deleted_without_expiry() {
    let dir = TempDir::new().expect("临时目录");
    write(dir.path(), "stream_annotated1.ts", b"resumed");
    let now = 10_000_000i64;
    let stats = vec![SegmentStat {
        file: "stream_annotated1.ts".to_string(),
        size_bytes: 7,
        modified_at_ms: now - 1_000,
    }];
    let policy = EvidencePolicy {
        retention_hours: 1.0,
        max_total_bytes: 0,
    };
    let action = plan_stopped_segments(&policy, now, &stats, &[]);
    assert!(action.delete.is_empty(), "未过期分片不应删除");
    apply_lifecycle_action(dir.path(), &action);
    assert!(dir.path().join("stream_annotated1.ts").exists());
}
