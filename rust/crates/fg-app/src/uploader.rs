//! 对象存储回传（M2-04）：把本地录像分片与结果文件上传到 S3/MinIO。
//!
//! 设计取舍：
//! - 上传器用同步 trait 表达：调用方是存储保洁的 `spawn_blocking` 线程，
//!   S3 实现在调用线程内创建一次性 `current_thread` 运行时，不跨线程持有
//!   `Runtime`（避免在异步上下文里 Drop 运行时导致 panic）。
//! - key 与既有 URL 契约完全一致：`storage/{task}/{file}`、
//!   `results/{user}/{task}/{file}`，与 [`crate::state::BlobBackend::url_for`]
//!   的预签名 key 一一对应。
//! - 只上传“已关闭”的分片：仍被当前 m3u8 引用的跳过；运行中任务额外跳过最新
//!   N 个（默认 2），避免上传正在写入的文件。已停止任务的全部分片都已关闭。
//! - Move 模式仅在任务已停止、且分片未被引用时删除本地文件；删除失败只告警，
//!   不让一次清理失败拖垮整轮回传。
//! - 证据清单只上传原文件，绝不修改内容：改内容会破坏哈希链。

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::engine::EVIDENCE_MANIFEST_FILE;
use crate::state::BlobBackend;
use fg_media::evidence::sha256_file;

/// 上传失败原因。
#[derive(Debug)]
pub enum UploadError {
    /// 本地读取失败（源文件被删/无权限）。
    Io(String),
    /// 远端后端错误（网络、鉴权、桶不存在等）。
    Backend(String),
}

impl fmt::Display for UploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(f, "本地文件读取失败：{message}"),
            Self::Backend(message) => write!(f, "对象存储后端错误：{message}"),
        }
    }
}

impl std::error::Error for UploadError {}

/// 回传后端：按键上传文件、按前缀列举已存在对象。
///
/// 同步接口是为了在 `spawn_blocking` 里直接调用；测试用 fake 注入。
pub trait BlobUploader: Send + Sync {
    fn put_file(&self, key: &str, path: &Path) -> Result<(), UploadError>;
    fn list_keys(&self, prefix: &str) -> Result<Vec<String>, UploadError>;
}

/// 回传模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadMode {
    /// 关闭（默认）；便携版本地路径行为零变化。
    Off,
    /// 上传后保留本地文件。
    Copy,
    /// 上传后删除已停止任务的本地分片/结果文件。
    Move,
}

impl UploadMode {
    /// 解析 `FIREGUARD_BLOB_UPLOAD_MODE`；未知值按关闭处理（安全默认）。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "copy" => Self::Copy,
            "move" => Self::Move,
            _ => Self::Off,
        }
    }

    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

/// 回传范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadInclude {
    /// 只回传录像分片与证据清单。
    Segments,
    /// 分片 + 结果文件（`FIREGUARD_BLOB_UPLOAD_RESULTS` 默认 1）。
    SegmentsAndResults,
}

/// 回传策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadPolicy {
    pub mode: UploadMode,
    pub include: UploadInclude,
    /// 单轮最多尝试上传的文件数（不含“已存在跳过”）；`0` 表示不限。
    pub max_files_per_round: usize,
    /// 单轮最多上传的总字节数；`0` 表示不限。
    pub max_bytes_per_round: u64,
    /// 单文件上传尝试次数（指数退避）。
    pub retries: u32,
    /// 运行中任务跳过的最新分片数。
    pub tail_guard: usize,
}

impl Default for UploadPolicy {
    fn default() -> Self {
        Self {
            mode: UploadMode::Off,
            include: UploadInclude::SegmentsAndResults,
            max_files_per_round: 512,
            max_bytes_per_round: 1024 * 1024 * 1024,
            retries: 3,
            tail_guard: 2,
        }
    }
}

impl UploadPolicy {
    /// 显式关闭（便携版与未启用 feature 时的统一返回值）。
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        self.mode.is_enabled()
    }

    /// 从环境变量读取策略。
    ///
    /// 只有 `FIREGUARD_BLOB_BACKEND=s3|minio` 且构建启用了 `object-store` 时才生效；
    /// 否则回落到关闭并打印原因，便携版行为完全不变。
    pub fn from_env() -> Self {
        let mode = UploadMode::parse(
            std::env::var("FIREGUARD_BLOB_UPLOAD_MODE")
                .unwrap_or_default()
                .as_str(),
        );
        let include = match std::env::var("FIREGUARD_BLOB_UPLOAD_RESULTS") {
            Ok(value) if value.trim() == "0" => UploadInclude::Segments,
            _ => UploadInclude::SegmentsAndResults,
        };
        let mut policy = Self {
            mode,
            include,
            max_files_per_round: env_usize("FIREGUARD_BLOB_UPLOAD_MAX_FILES", 512),
            max_bytes_per_round: env_u64("FIREGUARD_BLOB_UPLOAD_MAX_BYTES", 1024 * 1024 * 1024),
            ..Self::default()
        };
        if !mode.is_enabled() {
            return policy;
        }

        let backend =
            std::env::var("FIREGUARD_BLOB_BACKEND").unwrap_or_else(|_| "local".to_string());
        let is_s3 = matches!(backend.trim().to_ascii_lowercase().as_str(), "s3" | "minio");
        if !is_s3 {
            tracing::warn!(
                "[Blob] 已配置回传模式，但 FIREGUARD_BLOB_BACKEND={backend} 不是 s3/minio，回传关闭"
            );
            policy.mode = UploadMode::Off;
            return policy;
        }
        if !cfg!(feature = "object-store") {
            tracing::warn!("[Blob] 对象回传需要 object-store feature，当前构建未启用，回传关闭");
            policy.mode = UploadMode::Off;
        }
        policy
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

/// 一次回传任务的描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadTask {
    pub task_id: String,
    pub user_id: String,
    pub local_dir: PathBuf,
    /// 远端 key 前缀，如 `storage/{task}` 或 `results/{user}/{task}`。
    pub remote_prefix: String,
    /// 任务是否仍在运行：运行中只回传已关闭且不被引用的旧分片，并跳过最新 N 个；
    /// 结果文件只在任务停止后回传。
    pub running: bool,
}

impl UploadTask {
    /// 录像分片目录（`video_storage_dir/{task}`）。
    pub fn segments(
        task_id: impl Into<String>,
        local_dir: impl Into<PathBuf>,
        running: bool,
    ) -> Self {
        let task_id = task_id.into();
        Self {
            remote_prefix: format!("storage/{task_id}"),
            task_id,
            user_id: String::new(),
            local_dir: local_dir.into(),
            running,
        }
    }

    /// 结果目录（`results_dir/{user}/{task}`）。
    pub fn results(
        user_id: impl Into<String>,
        task_id: impl Into<String>,
        local_dir: impl Into<PathBuf>,
    ) -> Self {
        let user_id = user_id.into();
        let task_id = task_id.into();
        Self {
            remote_prefix: format!("results/{user_id}/{task_id}"),
            task_id,
            user_id,
            local_dir: local_dir.into(),
            running: false,
        }
    }

    /// 对象 key：与 [`crate::state::BlobBackend::url_for`] 的预签名 key 一致。
    pub fn key_for(&self, file: &str) -> String {
        format!("{}/{}", self.remote_prefix.trim_end_matches('/'), file)
    }
}

/// 一轮回传的统计；`digests` 是本轮实际上传的 `key → sha256`（按 key 升序）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadReport {
    pub uploaded: usize,
    pub skipped: usize,
    pub failed: usize,
    /// 本轮成功上传的总字节数（不含跳过）。
    pub bytes: u64,
    pub errors: Vec<String>,
    pub digests: Vec<(String, String)>,
}

impl UploadReport {
    /// 是否有实际动作（有上传或失败）；只有跳过的轮次不写审计。
    pub fn has_activity(&self) -> bool {
        self.uploaded > 0 || self.failed > 0
    }
}

/// 一轮回传中单个任务的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadOutcome {
    pub task: UploadTask,
    pub report: UploadReport,
}

struct LocalFile {
    name: String,
    path: PathBuf,
    size: u64,
}

struct SegmentFile {
    local: LocalFile,
    modified_at_ms: i64,
}

/// 按策略与后端装配上传器；便携版本地后端或关闭回传时返回 `None`。
pub fn build_uploader(policy: &UploadPolicy, blob: &BlobBackend) -> Option<Arc<dyn BlobUploader>> {
    if !policy.is_enabled() {
        return None;
    }
    #[cfg(feature = "object-store")]
    if let BlobBackend::S3(store) = blob {
        return Some(Arc::new(S3Uploader::new(store.clone())));
    }
    #[cfg(not(feature = "object-store"))]
    let _ = blob;
    None
}

/// S3/MinIO 上传器：包装 `fg-infra` 的 `S3BlobStore`。
///
/// 每次调用创建一次性的 `current_thread` 运行时并立即 `block_on`，运行时不跨线程
/// 持有；调用方必须位于阻塞线程（引擎用 `spawn_blocking`）。
#[cfg(feature = "object-store")]
pub struct S3Uploader {
    store: Arc<fg_infra::object_store::S3BlobStore>,
}

#[cfg(feature = "object-store")]
impl S3Uploader {
    pub fn new(store: Arc<fg_infra::object_store::S3BlobStore>) -> Self {
        Self { store }
    }

    fn block_on<F: std::future::Future>(future: F) -> Result<F::Output, UploadError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| UploadError::Backend(format!("创建 S3 运行时失败：{err}")))?;
        Ok(runtime.block_on(future))
    }
}

#[cfg(feature = "object-store")]
impl BlobUploader for S3Uploader {
    fn put_file(&self, key: &str, path: &Path) -> Result<(), UploadError> {
        use fg_contracts::ports::BlobStore as _;

        let bytes =
            fs::read(path).map_err(|err| UploadError::Io(format!("{}：{err}", path.display())))?;
        Self::block_on(self.store.put(key, &bytes))?
            .map(|_| ())
            .map_err(|err| UploadError::Backend(err.to_string()))
    }

    fn list_keys(&self, prefix: &str) -> Result<Vec<String>, UploadError> {
        use fg_contracts::ports::BlobStore as _;

        Self::block_on(self.store.list(prefix))?
            .map(|items| items.into_iter().map(|item| item.key).collect())
            .map_err(|err| UploadError::Backend(err.to_string()))
    }
}

/// 上传录像目录里“已关闭”的分片。
///
/// `active_refs` 是额外的保护名单（如调用方正在播放的分片），命中即跳过。
/// 运行中任务只回传已不再被 m3u8 引用、且不在最新 N 个之内的分片（避免上传
/// 正在写入的文件）；**已停止任务的全部分片都视为已关闭**——FFmpeg 已经退出，
/// 播放列表不再变化，若仍按引用过滤，最终 HLS 窗口将永远无法回传。
pub fn upload_closed_segments(
    uploader: &dyn BlobUploader,
    policy: &UploadPolicy,
    task: &UploadTask,
    active_refs: &[String],
) -> UploadReport {
    let mut report = UploadReport::default();
    if !policy.is_enabled() {
        return report;
    }

    let dir = task.local_dir.as_path();
    let refs = if task.running {
        playlist_refs(dir)
    } else {
        HashSet::new()
    };
    let mut segments = collect_segments(dir);
    segments.sort_by(|left, right| {
        left.modified_at_ms
            .cmp(&right.modified_at_ms)
            .then_with(|| left.local.name.cmp(&right.local.name))
    });

    // 运行中任务的最新 N 个分片可能仍在写入，直接排除在“已关闭”之外。
    let closed = if task.running {
        segments.len().saturating_sub(policy.tail_guard)
    } else {
        segments.len()
    };

    let mut known: Option<HashSet<String>> = None;
    for segment in segments.iter().take(closed) {
        if refs.contains(&segment.local.name) || is_active_ref(&segment.local.name, active_refs) {
            continue;
        }
        if policy.max_files_per_round > 0
            && report.uploaded + report.failed >= policy.max_files_per_round
        {
            break;
        }
        if policy.max_bytes_per_round > 0 && report.bytes >= policy.max_bytes_per_round {
            break;
        }
        if known.is_none() {
            known = Some(list_existing(uploader, &task.remote_prefix));
        }
        upload_one(
            uploader,
            policy,
            task,
            &segment.local,
            false,
            known.as_mut().expect("已加载远端清单"),
            &mut report,
        );
    }

    // 证据清单只在任务停止后存在；每次覆盖，保证远端与本地最新内容一致。
    if !task.running {
        upload_manifest(uploader, policy, task, &mut report);
    }

    finalize(report, task)
}

/// 上传任务结果目录（仅在任务完成/停止后由调用方触发）。
pub fn upload_results(
    uploader: &dyn BlobUploader,
    policy: &UploadPolicy,
    task: &UploadTask,
) -> UploadReport {
    let mut report = UploadReport::default();
    if !policy.is_enabled() || policy.include != UploadInclude::SegmentsAndResults || task.running {
        return report;
    }

    let files = collect_files(&task.local_dir);
    if files.is_empty() {
        return report;
    }

    let mut known = list_existing(uploader, &task.remote_prefix);
    for file in &files {
        if policy.max_files_per_round > 0
            && report.uploaded + report.failed >= policy.max_files_per_round
        {
            break;
        }
        if policy.max_bytes_per_round > 0 && report.bytes >= policy.max_bytes_per_round {
            break;
        }
        // 清单随停止/导出重生成，远端必须跟随最新内容。
        let overwrite = file.name == EVIDENCE_MANIFEST_FILE;
        upload_one(
            uploader,
            policy,
            task,
            file,
            overwrite,
            &mut known,
            &mut report,
        );
    }

    finalize(report, task)
}

/// 写入 `blob.upload` 审计；`detail` 含任务、文件数、跳过数、字节与失败数。
pub async fn record_upload_audit(
    pool: fg_store::Database,
    task_id: &str,
    user_id: &str,
    remote_prefix: &str,
    report: &UploadReport,
) -> Result<(), fg_store::DbError> {
    let detail = serde_json::json!({
        "task_id": task_id,
        "files": report.uploaded,
        "skipped": report.skipped,
        "failed": report.failed,
        "bytes": report.bytes,
    });
    let entry = fg_store::audit::AuditEntry {
        id: uuid::Uuid::new_v4().to_string(),
        occurred_at_ms: fg_domain::time::now_epoch_ms(),
        user_id: user_id.to_string(),
        username: String::new(),
        action: "blob.upload".to_string(),
        resource: remote_prefix.to_string(),
        detail: serde_json::to_string(&detail).unwrap_or_default(),
        ip: String::new(),
        result: if report.failed == 0 {
            "success"
        } else {
            "failure"
        }
        .to_string(),
        ..Default::default()
    };
    fg_store::audit::AuditRepository::from_database(pool)
        .insert(&entry)
        .await
}

fn upload_one(
    uploader: &dyn BlobUploader,
    policy: &UploadPolicy,
    task: &UploadTask,
    file: &LocalFile,
    overwrite: bool,
    known: &mut HashSet<String>,
    report: &mut UploadReport,
) {
    let key = task.key_for(&file.name);
    if !overwrite && known.contains(&key) {
        report.skipped += 1;
        return;
    }
    let sha256 = match sha256_file(&file.path) {
        Ok(digest) => digest,
        Err(err) => {
            report.failed += 1;
            report.errors.push(format!("{key}：{err}"));
            return;
        }
    };
    match put_with_retry(uploader, &key, &file.path, policy.retries) {
        Ok(()) => {
            report.uploaded += 1;
            report.bytes = report.bytes.saturating_add(file.size);
            report.digests.push((key.clone(), sha256));
            known.insert(key);
            // Move 只对已停止任务生效：运行中删除本地分片会让正在回看的页面 404。
            if policy.mode == UploadMode::Move
                && !task.running
                && file.name != EVIDENCE_MANIFEST_FILE
            {
                if let Err(err) = fs::remove_file(&file.path) {
                    tracing::warn!(
                        "[Blob] Move 模式删除本地文件失败 {}：{err}",
                        file.path.display()
                    );
                }
            }
        }
        Err(err) => {
            report.failed += 1;
            report.errors.push(format!("{key}：{err}"));
        }
    }
}

fn upload_manifest(
    uploader: &dyn BlobUploader,
    policy: &UploadPolicy,
    task: &UploadTask,
    report: &mut UploadReport,
) {
    let path = task.local_dir.join(EVIDENCE_MANIFEST_FILE);
    let Ok(meta) = fs::metadata(&path) else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    let file = LocalFile {
        name: EVIDENCE_MANIFEST_FILE.to_string(),
        path,
        size: meta.len(),
    };
    let key = task.key_for(&file.name);
    let sha256 = match sha256_file(&file.path) {
        Ok(digest) => digest,
        Err(err) => {
            report.failed += 1;
            report.errors.push(format!("{key}：{err}"));
            return;
        }
    };
    match put_with_retry(uploader, &key, &file.path, policy.retries) {
        Ok(()) => {
            report.uploaded += 1;
            report.bytes = report.bytes.saturating_add(file.size);
            report.digests.push((key, sha256));
        }
        Err(err) => {
            report.failed += 1;
            report.errors.push(format!("{key}：{err}"));
        }
    }
}

fn put_with_retry(
    uploader: &dyn BlobUploader,
    key: &str,
    path: &Path,
    retries: u32,
) -> Result<(), UploadError> {
    let attempts = retries.max(1);
    let mut delay = Duration::from_millis(50);
    let mut last: Option<UploadError> = None;
    for attempt in 0..attempts {
        match uploader.put_file(key, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last = Some(err);
                if attempt + 1 < attempts {
                    std::thread::sleep(delay);
                    delay = delay.saturating_mul(2);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| UploadError::Backend("上传未执行".to_string())))
}

fn finalize(mut report: UploadReport, task: &UploadTask) -> UploadReport {
    report.digests.sort_by(|left, right| left.0.cmp(&right.0));
    if report.has_activity() {
        tracing::info!(
            "[Blob] 任务 {} 回传完成：上传 {} 个、跳过 {} 个、失败 {} 个，共 {:.2}MB",
            task.task_id,
            report.uploaded,
            report.skipped,
            report.failed,
            report.bytes as f64 / 1_048_576.0
        );
    }
    if report.failed > 0 {
        let preview: Vec<&str> = report.errors.iter().take(3).map(String::as_str).collect();
        tracing::warn!(
            "[Blob] 任务 {} 有 {} 个文件回传失败（前 3 条）：{}",
            task.task_id,
            report.failed,
            preview.join("; ")
        );
    }
    report
}

fn list_existing(uploader: &dyn BlobUploader, prefix: &str) -> HashSet<String> {
    let prefix = format!("{}/", prefix.trim_end_matches('/'));
    match uploader.list_keys(&prefix) {
        Ok(keys) => keys.into_iter().collect(),
        Err(err) => {
            // 列举失败按“全部未上传”处理：S3 put 幂等，覆盖上传不会产生脏数据。
            tracing::warn!("[Blob] 列举远端对象失败（{prefix}）：{err}，本轮按未上传处理");
            HashSet::new()
        }
    }
}

fn collect_segments(dir: &Path) -> Vec<SegmentFile> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut segments = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("ts") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        segments.push(SegmentFile {
            modified_at_ms: meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_millis() as i64)
                .unwrap_or(0),
            local: LocalFile {
                name: entry.file_name().to_string_lossy().to_string(),
                path,
                size: meta.len(),
            },
        });
    }
    segments
}

fn collect_files(dir: &Path) -> Vec<LocalFile> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        files.push(LocalFile {
            name: entry.file_name().to_string_lossy().to_string(),
            path: entry.path(),
            size: meta.len(),
        });
    }
    files.sort_by(|left, right| left.name.cmp(&right.name));
    files
}

/// 当前目录内所有 m3u8 引用的分片名（保留原始行与裸文件名两种写法）。
fn playlist_refs(dir: &Path) -> HashSet<String> {
    let mut refs = HashSet::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return refs;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("m3u8") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        for line in content.lines() {
            let line = line.trim();
            if !line.ends_with(".ts") {
                continue;
            }
            refs.insert(line.to_string());
            if let Some(name) = Path::new(line).file_name().and_then(|name| name.to_str()) {
                refs.insert(name.to_string());
            }
        }
    }
    refs
}

fn is_active_ref(name: &str, refs: &[String]) -> bool {
    refs.iter().any(|reference| {
        reference == name
            || Path::new(reference)
                .file_name()
                .and_then(|file| file.to_str())
                == Some(name)
    })
}
