//! 录像证据哈希链（M2-04）：分片清单、完整性校验、生命周期决策与审计导出。
//!
//! 设计取舍：
//! - 清单只记录“文件 + 摘要 + 大小 + 媒体时间”，不保存绝对路径：便携版数据目录
//!   可以整体迁移，校验时由调用方用 `resolve_path` 把清单里的相对文件名映射到
//!   当前落盘位置。
//! - 链根由**相邻顺序**决定（`prev_hash + 各字段` 迭代 SHA-256），因此分片重排、
//!   单条字段被改或文件被替换都会改变链根；篡改无法只改一段而让链保持自洽。
//! - 生命周期决策是纯函数，只输出“保留/删除”名单，不执行删除；调用方负责在
//!   确认没有播放列表引用后再落盘删除。

use std::collections::HashSet;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 分块读取大小：大文件不整读，避免校验 4GB 录像时把内存打满。
const CHUNK_SIZE: usize = 64 * 1024;

/// 链的起点。用 64 个 `0` 与十六进制摘要等长，方便日志里直接对比。
const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// 一个证据分片。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceSegment {
    /// 分片文件名（相对证据目录），如 `stream_rgb100.ts`。
    pub file: String,
    /// 文件内容的 SHA-256，十六进制小写。
    pub sha256: String,
    pub size_bytes: u64,
    /// 分片在本次会话媒体时间轴上的起点（毫秒）。
    pub start_pts_ms: i64,
    /// 分片在本次会话媒体时间轴上的终点（毫秒）。
    pub end_pts_ms: i64,
}

/// 证据清单：一次任务会话的完整分片集合与链根。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceManifest {
    pub task_id: String,
    pub session_id: String,
    /// 清单生成时刻（UTC epoch 毫秒）。
    pub generated_at_ms: i64,
    /// 已按 `start_pts_ms` 升序排列，链根按此顺序计算。
    pub segments: Vec<EvidenceSegment>,
    pub chain_root: String,
}

/// 生命周期策略。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EvidencePolicy {
    /// 保留时长（小时）；`<= 0` 表示不按时间清理。
    pub retention_hours: f64,
    /// 分片总字节上限；`0` 表示不按容量清理。
    pub max_total_bytes: u64,
}

/// 生命周期决策：只给出名单与原因，不执行文件删除。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleAction {
    /// 建议保留的分片（按文件名升序）。
    pub keep: Vec<String>,
    /// 建议删除的分片（按 `modified_at_ms` 升序，同时间按文件名升序）。
    pub delete: Vec<String>,
    /// 决策依据摘要，便于审计与排查。
    pub reason: String,
}

/// 生命周期决策的输入：分片文件与它的落盘修改时间。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentStat {
    pub file: String,
    pub size_bytes: u64,
    pub modified_at_ms: i64,
}

/// 清单校验失败原因。
///
/// 缺失与篡改都带具体分片下标，便于定位是哪一个 `.ts` 出问题。
#[derive(Debug)]
pub enum EvidenceError {
    Io {
        file: String,
        source: io::Error,
    },
    Missing {
        index: usize,
        file: String,
    },
    HashMismatch {
        index: usize,
        file: String,
        expected: String,
        actual: String,
    },
    SizeMismatch {
        index: usize,
        file: String,
        expected: u64,
        actual: u64,
    },
    ChainMismatch {
        expected: String,
        actual: String,
    },
}

impl fmt::Display for EvidenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { file, source } => write!(f, "读取证据分片失败（{file}）：{source}"),
            Self::Missing { index, file } => {
                write!(f, "证据分片缺失（第 {index} 段：{file}）")
            }
            Self::HashMismatch {
                index,
                file,
                expected,
                actual,
            } => write!(
                f,
                "证据分片摘要不匹配（第 {index} 段：{file}，期望 {expected}，实际 {actual}）"
            ),
            Self::SizeMismatch {
                index,
                file,
                expected,
                actual,
            } => write!(
                f,
                "证据分片大小不匹配（第 {index} 段：{file}，期望 {expected}，实际 {actual}）"
            ),
            Self::ChainMismatch { expected, actual } => {
                write!(f, "证据链根不匹配（期望 {expected}，实际 {actual}）")
            }
        }
    }
}

impl std::error::Error for EvidenceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use fmt::Write as _;
        // 写入 String 不会失败。
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 分块计算文件 SHA-256（64KB 一块），返回十六进制小写摘要。
pub fn sha256_file(path: impl AsRef<Path>) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_SIZE];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// 单段链节：`prev | file | sha256 | size | start | end` 的 SHA-256。
fn chain_link(prev: &str, segment: &EvidenceSegment) -> String {
    let material = format!(
        "{prev}|{}|{}|{}|{}|{}",
        segment.file, segment.sha256, segment.size_bytes, segment.start_pts_ms, segment.end_pts_ms
    );
    hex(&Sha256::digest(material.as_bytes()))
}

fn compute_chain_root(segments: &[EvidenceSegment]) -> String {
    let mut prev = GENESIS_HASH.to_string();
    for segment in segments {
        prev = chain_link(&prev, segment);
    }
    prev
}

/// 按媒体时间排序后构建清单，并计算链根。
///
/// 排序是链可复现的前提：同一批分片无论采集侧以什么顺序上报，链根都必须一致。
pub fn build_manifest(
    task_id: &str,
    session_id: &str,
    now_ms: i64,
    mut segments: Vec<EvidenceSegment>,
) -> EvidenceManifest {
    segments.sort_by(|left, right| {
        left.start_pts_ms
            .cmp(&right.start_pts_ms)
            .then_with(|| left.file.cmp(&right.file))
    });
    let chain_root = compute_chain_root(&segments);
    EvidenceManifest {
        task_id: task_id.to_string(),
        session_id: session_id.to_string(),
        generated_at_ms: now_ms,
        segments,
        chain_root,
    }
}

/// 校验清单：逐段重算文件摘要与大小，再按清单顺序重算链根。
///
/// `resolve_path` 负责把清单里的相对文件名映射到当前落盘位置（便携版数据目录
/// 可能被整体移动）。缺失或内容被篡改时返回带下标的具体错误。
pub fn verify_manifest<F>(manifest: &EvidenceManifest, resolve_path: F) -> Result<(), EvidenceError>
where
    F: Fn(&str) -> PathBuf,
{
    for (index, segment) in manifest.segments.iter().enumerate() {
        let path = resolve_path(&segment.file);
        let meta = std::fs::metadata(&path).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                EvidenceError::Missing {
                    index,
                    file: segment.file.clone(),
                }
            } else {
                EvidenceError::Io {
                    file: segment.file.clone(),
                    source,
                }
            }
        })?;
        if meta.len() != segment.size_bytes {
            return Err(EvidenceError::SizeMismatch {
                index,
                file: segment.file.clone(),
                expected: segment.size_bytes,
                actual: meta.len(),
            });
        }
        let actual = sha256_file(&path).map_err(|source| EvidenceError::Io {
            file: segment.file.clone(),
            source,
        })?;
        if actual != segment.sha256 {
            return Err(EvidenceError::HashMismatch {
                index,
                file: segment.file.clone(),
                expected: segment.sha256.clone(),
                actual,
            });
        }
    }

    let actual_root = compute_chain_root(&manifest.segments);
    if actual_root != manifest.chain_root {
        return Err(EvidenceError::ChainMismatch {
            expected: manifest.chain_root.clone(),
            actual: actual_root,
        });
    }
    Ok(())
}

/// 判断分片是否仍被播放列表引用。
///
/// 播放列表里的引用可能是裸文件名，也可能带 `/storage/<task>/` 前缀；按整串或
/// 最后一段路径名匹配，避免因前缀不同把正在播放的分片误删。
fn is_active(file: &str, active_refs: &[String]) -> bool {
    let short = Path::new(file)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(file);
    active_refs.iter().any(|reference| {
        if reference == file {
            return true;
        }
        Path::new(reference)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == short)
    })
}

/// 生成生命周期决策：先按保留时长清理，再按总量从最旧开始删。
///
/// 硬约束：被 `active_playlist_refs` 引用的分片**绝不删除**，即使已超期或超量；
/// 因此超量时可能删不到上限以下，此时返回的 `keep` 仍包含这些分片。
/// 输出顺序固定，相同输入永远得到相同结果。
pub fn plan_lifecycle(
    policy: &EvidencePolicy,
    now_ms: i64,
    segments: &[SegmentStat],
    active_playlist_refs: &[String],
) -> LifecycleAction {
    let mut ordered: Vec<&SegmentStat> = segments.iter().collect();
    ordered.sort_by(|left, right| {
        left.modified_at_ms
            .cmp(&right.modified_at_ms)
            .then_with(|| left.file.cmp(&right.file))
    });

    let mut deleted: HashSet<String> = HashSet::new();
    let mut retention_deleted = 0usize;

    if policy.retention_hours > 0.0 && policy.retention_hours.is_finite() {
        let retention_ms = (policy.retention_hours * 3_600_000.0) as i64;
        for segment in &ordered {
            if is_active(&segment.file, active_playlist_refs) {
                continue;
            }
            // 严格大于：恰好等于保留窗口的分片仍然保留，避免边界抖动。
            if now_ms.saturating_sub(segment.modified_at_ms) > retention_ms
                && deleted.insert(segment.file.clone())
            {
                retention_deleted += 1;
            }
        }
    }

    let mut total_bytes: u64 = ordered
        .iter()
        .filter(|segment| !deleted.contains(&segment.file))
        .fold(0u64, |sum, segment| sum.saturating_add(segment.size_bytes));
    let mut size_deleted = 0usize;

    if policy.max_total_bytes > 0 {
        // `ordered` 已按最旧优先排列，顺序扫描即可保证“从最旧删”。
        for segment in &ordered {
            if total_bytes <= policy.max_total_bytes {
                break;
            }
            if deleted.contains(&segment.file) {
                continue;
            }
            if is_active(&segment.file, active_playlist_refs) {
                continue;
            }
            deleted.insert(segment.file.clone());
            total_bytes = total_bytes.saturating_sub(segment.size_bytes);
            size_deleted += 1;
        }
    }

    let mut keep: Vec<String> = ordered
        .iter()
        .filter(|segment| !deleted.contains(&segment.file))
        .map(|segment| segment.file.clone())
        .collect();
    keep.sort();
    let mut delete: Vec<String> = ordered
        .iter()
        .filter(|segment| deleted.contains(&segment.file))
        .map(|segment| segment.file.clone())
        .collect();
    delete.sort_by(|left, right| {
        let left_stat = ordered.iter().find(|segment| &segment.file == left);
        let right_stat = ordered.iter().find(|segment| &segment.file == right);
        left_stat
            .map(|segment| segment.modified_at_ms)
            .cmp(&right_stat.map(|segment| segment.modified_at_ms))
            .then_with(|| left.cmp(right))
    });

    let reason = format!(
        "retention_deleted={retention_deleted}, size_deleted={size_deleted}, \
         remaining_bytes={total_bytes}, max_total_bytes={}, retention_hours={}",
        policy.max_total_bytes, policy.retention_hours
    );

    LifecycleAction {
        keep,
        delete,
        reason,
    }
}

/// 导出审计摘要：任务/会话/段数/链根/总字节数，供审计日志与工单附件使用。
///
/// 不含分片明细，避免审计系统被大清单撑爆；需要明细时直接传清单文件。
pub fn export_audit_payload(manifest: &EvidenceManifest) -> serde_json::Value {
    let total_bytes: u64 = manifest
        .segments
        .iter()
        .fold(0u64, |sum, segment| sum.saturating_add(segment.size_bytes));
    serde_json::json!({
        "task_id": manifest.task_id,
        "session_id": manifest.session_id,
        "generated_at_ms": manifest.generated_at_ms,
        "segment_count": manifest.segments.len(),
        "total_bytes": total_bytes,
        "chain_root": manifest.chain_root,
        "first_pts_ms": manifest.segments.first().map(|segment| segment.start_pts_ms),
        "last_pts_ms": manifest.segments.last().map(|segment| segment.end_pts_ms),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn write_segment(
        dir: &Path,
        name: &str,
        bytes: &[u8],
        start_pts_ms: i64,
        end_pts_ms: i64,
    ) -> EvidenceSegment {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("写入测试分片");
        EvidenceSegment {
            file: name.to_string(),
            sha256: sha256_file(&path).expect("计算摘要"),
            size_bytes: bytes.len() as u64,
            start_pts_ms,
            end_pts_ms,
        }
    }

    fn resolver(dir: &Path) -> impl Fn(&str) -> PathBuf + '_ {
        move |file: &str| dir.join(file)
    }

    fn stat(file: &str, size_bytes: u64, modified_at_ms: i64) -> SegmentStat {
        SegmentStat {
            file: file.to_string(),
            size_bytes,
            modified_at_ms,
        }
    }

    #[test]
    fn sha256_is_stable_and_matches_known_vector() {
        let dir = TempDir::new().expect("临时目录");
        let path = dir.path().join("abc.bin");
        std::fs::write(&path, b"abc").expect("写文件");
        let first = sha256_file(&path).expect("摘要");
        let second = sha256_file(&path).expect("摘要");
        assert_eq!(first, ABC_SHA256);
        assert_eq!(first, second);
    }

    #[test]
    fn sha256_empty_file_matches_known_vector() {
        let dir = TempDir::new().expect("临时目录");
        let path = dir.path().join("empty.bin");
        std::fs::write(&path, b"").expect("写空文件");
        assert_eq!(sha256_file(&path).expect("摘要"), EMPTY_SHA256);
    }

    #[test]
    fn sha256_chunked_read_matches_whole_buffer() {
        let dir = TempDir::new().expect("临时目录");
        let path = dir.path().join("large.bin");
        // 大于一个分块，确保走多轮 read；内容按固定规则生成，避免随机不可复现。
        let payload: Vec<u8> = (0..200_000u32).map(|value| (value % 251) as u8).collect();
        std::fs::write(&path, &payload).expect("写大文件");

        let expected = hex(&Sha256::digest(&payload));
        assert_eq!(sha256_file(&path).expect("分块摘要"), expected);
    }

    #[test]
    fn build_manifest_sorts_segments_by_media_time() {
        let dir = TempDir::new().expect("临时目录");
        let later = write_segment(dir.path(), "b.ts", b"later", 2_000, 3_000);
        let earlier = write_segment(dir.path(), "a.ts", b"earlier", 0, 1_000);
        let manifest = build_manifest("task-1", "session-1", 5_000, vec![later, earlier]);
        let names: Vec<&str> = manifest
            .segments
            .iter()
            .map(|segment| segment.file.as_str())
            .collect();
        assert_eq!(names, vec!["a.ts", "b.ts"]);
        assert_eq!(manifest.chain_root.len(), 64);
    }

    #[test]
    fn manifest_chain_is_deterministic_and_field_sensitive() {
        let dir = TempDir::new().expect("临时目录");
        let first = write_segment(dir.path(), "a.ts", b"alpha", 0, 1_000);
        let second = write_segment(dir.path(), "b.ts", b"beta", 1_000, 2_000);

        let manifest = build_manifest(
            "task-1",
            "session-1",
            9_000,
            vec![first.clone(), second.clone()],
        );
        let rebuilt = build_manifest(
            "task-1",
            "session-1",
            9_000,
            vec![first.clone(), second.clone()],
        );
        assert_eq!(manifest.chain_root, rebuilt.chain_root);

        let mut tampered = second;
        tampered.start_pts_ms += 1;
        let changed = build_manifest("task-1", "session-1", 9_000, vec![first, tampered]);
        assert_ne!(manifest.chain_root, changed.chain_root);
    }

    #[test]
    fn verify_manifest_accepts_intact_files() {
        let dir = TempDir::new().expect("临时目录");
        let first = write_segment(dir.path(), "a.ts", b"alpha", 0, 1_000);
        let second = write_segment(dir.path(), "b.ts", b"beta", 1_000, 2_000);
        let manifest = build_manifest("task-1", "session-1", 9_000, vec![second, first]);
        assert!(verify_manifest(&manifest, resolver(dir.path())).is_ok());
    }

    #[test]
    fn verify_manifest_detects_tampered_content() {
        let dir = TempDir::new().expect("临时目录");
        let first = write_segment(dir.path(), "a.ts", b"alpha", 0, 1_000);
        let second = write_segment(dir.path(), "b.ts", b"beta", 1_000, 2_000);
        let manifest = build_manifest("task-1", "session-1", 9_000, vec![first, second]);
        // 内容被替换成等长但不同字节，大小检查通过、摘要检查必须失败。
        std::fs::write(dir.path().join("b.ts"), b"BETA").expect("篡改分片");
        match verify_manifest(&manifest, resolver(dir.path())) {
            Err(EvidenceError::HashMismatch { index, file, .. }) => {
                assert_eq!(index, 1);
                assert_eq!(file, "b.ts");
            }
            other => panic!("应检测到摘要不匹配，实际: {other:?}"),
        }
    }

    #[test]
    fn verify_manifest_detects_missing_file() {
        let dir = TempDir::new().expect("临时目录");
        let first = write_segment(dir.path(), "a.ts", b"alpha", 0, 1_000);
        let second = write_segment(dir.path(), "b.ts", b"beta", 1_000, 2_000);
        let manifest = build_manifest("task-1", "session-1", 9_000, vec![first, second]);
        std::fs::remove_file(dir.path().join("a.ts")).expect("删除分片");
        match verify_manifest(&manifest, resolver(dir.path())) {
            Err(EvidenceError::Missing { index, file }) => {
                assert_eq!(index, 0);
                assert_eq!(file, "a.ts");
            }
            other => panic!("应检测到分片缺失，实际: {other:?}"),
        }
    }

    #[test]
    fn verify_manifest_detects_size_field_tamper() {
        let dir = TempDir::new().expect("临时目录");
        let segment = write_segment(dir.path(), "a.ts", b"alpha", 0, 1_000);
        let mut manifest = build_manifest("task-1", "session-1", 9_000, vec![segment]);
        manifest.segments[0].size_bytes += 1;
        match verify_manifest(&manifest, resolver(dir.path())) {
            Err(EvidenceError::SizeMismatch { index, file, .. }) => {
                assert_eq!(index, 0);
                assert_eq!(file, "a.ts");
            }
            other => panic!("应检测到大小不匹配，实际: {other:?}"),
        }
    }

    #[test]
    fn verify_manifest_detects_chain_field_tamper() {
        let dir = TempDir::new().expect("临时目录");
        let segment = write_segment(dir.path(), "a.ts", b"alpha", 0, 1_000);
        let mut manifest = build_manifest("task-1", "session-1", 9_000, vec![segment]);
        // 文件本身与每段摘要都未变，只改媒体时间：摘要校验通过，链根必须失败。
        manifest.segments[0].end_pts_ms += 1;
        assert!(matches!(
            verify_manifest(&manifest, resolver(dir.path())),
            Err(EvidenceError::ChainMismatch { .. })
        ));
    }

    #[test]
    fn plan_lifecycle_deletes_expired_but_keeps_active() {
        let policy = EvidencePolicy {
            retention_hours: 1.0,
            max_total_bytes: 0,
        };
        let now = 10 * 3_600_000i64;
        let segments = vec![
            stat("old.ts", 100, now - 2 * 3_600_000),
            stat("active.ts", 100, now - 2 * 3_600_000),
            stat("fresh.ts", 100, now - 60_000),
        ];
        let action = plan_lifecycle(
            &policy,
            now,
            &segments,
            &["/storage/t/active.ts".to_string()],
        );
        assert_eq!(action.delete, vec!["old.ts"]);
        assert_eq!(action.keep, vec!["active.ts", "fresh.ts"]);
        assert!(action.reason.contains("retention_deleted=1"));
    }

    #[test]
    fn plan_lifecycle_enforces_total_size_from_oldest() {
        let policy = EvidencePolicy {
            retention_hours: 0.0,
            max_total_bytes: 250,
        };
        let now = 10_000_000i64;
        let segments = vec![
            stat("newest.ts", 100, now - 1_000),
            stat("oldest.ts", 100, now - 3_000),
            stat("middle.ts", 100, now - 2_000),
        ];
        let action = plan_lifecycle(&policy, now, &segments, &[]);
        // 总 300 > 250，删最旧一条后剩 200。
        assert_eq!(action.delete, vec!["oldest.ts"]);
        assert_eq!(action.keep, vec!["middle.ts", "newest.ts"]);
        assert!(action.reason.contains("size_deleted=1"));
    }

    #[test]
    fn plan_lifecycle_never_deletes_active_when_over_quota() {
        let policy = EvidencePolicy {
            retention_hours: 0.0,
            max_total_bytes: 10,
        };
        let now = 10_000_000i64;
        let segments = vec![
            stat("old.ts", 100, now - 3_000),
            stat("active.ts", 100, now - 2_000),
        ];
        // 只允许删 old.ts；active.ts 受保护，最终仍超配额。
        let action = plan_lifecycle(&policy, now, &segments, &["active.ts".to_string()]);
        assert_eq!(action.delete, vec!["old.ts"]);
        assert_eq!(action.keep, vec!["active.ts"]);
    }

    #[test]
    fn plan_lifecycle_combines_retention_and_size() {
        let policy = EvidencePolicy {
            retention_hours: 1.0,
            max_total_bytes: 150,
        };
        let now = 10 * 3_600_000i64;
        let segments = vec![
            stat("expired.ts", 100, now - 2 * 3_600_000),
            stat("old.ts", 100, now - 1_000),
            stat("mid.ts", 100, now - 500),
            stat("new.ts", 100, now - 100),
        ];
        // 先删超期 1 条（剩 300），再按最旧删 2 条才降到 100 <= 150。
        let action = plan_lifecycle(&policy, now, &segments, &[]);
        assert_eq!(
            action.delete,
            vec!["expired.ts", "old.ts", "mid.ts"],
            "删除顺序按修改时间从旧到新"
        );
        assert_eq!(action.keep, vec!["new.ts"]);
        assert!(action.reason.contains("retention_deleted=1"));
        assert!(action.reason.contains("size_deleted=2"));
    }

    #[test]
    fn plan_lifecycle_with_empty_input_is_noop() {
        let policy = EvidencePolicy {
            retention_hours: 1.0,
            max_total_bytes: 1,
        };
        let action = plan_lifecycle(&policy, 1_000, &[], &[]);
        assert!(action.keep.is_empty());
        assert!(action.delete.is_empty());
        assert!(action.reason.contains("retention_deleted=0"));
    }

    #[test]
    fn audit_payload_summarizes_manifest() {
        let dir = TempDir::new().expect("临时目录");
        let first = write_segment(dir.path(), "a.ts", b"alpha", 0, 1_000);
        let second = write_segment(dir.path(), "b.ts", b"beta", 1_000, 2_000);
        let manifest = build_manifest("task-1", "session-1", 9_000, vec![first, second]);
        let payload = export_audit_payload(&manifest);
        assert_eq!(payload["task_id"], "task-1");
        assert_eq!(payload["session_id"], "session-1");
        assert_eq!(payload["segment_count"], 2);
        assert_eq!(payload["total_bytes"], 9);
        assert_eq!(payload["chain_root"], manifest.chain_root);
        assert_eq!(payload["first_pts_ms"], 0);
        assert_eq!(payload["last_pts_ms"], 2_000);
    }

    #[test]
    fn empty_manifest_has_genesis_root_and_verifies() {
        let manifest = build_manifest("task-1", "session-1", 1_000, Vec::new());
        assert_eq!(manifest.chain_root, GENESIS_HASH);
        assert!(verify_manifest(&manifest, |file| PathBuf::from(file)).is_ok());
        assert_eq!(export_audit_payload(&manifest)["segment_count"], 0);
    }
}
