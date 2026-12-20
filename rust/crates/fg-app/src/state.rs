//! 应用共享状态。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::bus::NotificationBus;
use fg_contracts::config::Config;
#[cfg(feature = "object-store")]
use fg_contracts::ports::BlobStore;
use fg_media::mediamtx::MediaServer;
use fg_platform::profile::Profile;
use fg_store::Database;

use crate::engine::Engine;

/// 媒体资源种类：决定本地路径前缀与对象存储的 key 前缀。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobKind {
    /// HLS 分片/播放列表：`/storage/{task}/{file}`。
    Storage,
    /// 结果文件（图片/视频/标注）：`/results/{user}/{task}/{file}`。
    Results,
}

/// 对象存储后端。
///
/// 便携版使用本地文件系统；中心版可切到 S3/MinIO（feature `object-store`）。
///
/// **本轮边界**：只做读取/URL 注入。上传与结果写盘仍走本地目录，对象回传由
/// M2-04 接入；因此 S3 模式下的预签名 URL 只有在对象已同步到桶里后才可访问。
pub enum BlobBackend {
    // 本地目录在 M2-04 对象回传前只用于装配，URL 生成本身不需要路径对象。
    #[allow(dead_code)]
    Local {
        results_dir: PathBuf,
        video_dir: PathBuf,
    },
    #[cfg(feature = "object-store")]
    S3(Arc<fg_infra::object_store::S3BlobStore>),
}

impl BlobBackend {
    /// 构造本地后端。
    pub fn local(results_dir: impl Into<PathBuf>, video_dir: impl Into<PathBuf>) -> Self {
        Self::Local {
            results_dir: results_dir.into(),
            video_dir: video_dir.into(),
        }
    }

    /// 按 `FIREGUARD_BLOB_BACKEND`（默认 `local`）装配。
    ///
    /// `s3` 时复用 `fg-infra` 的 `FIREGUARD_S3_*` 配置；缺失或不支持时回退本地并告警。
    pub fn from_env(cfg: &Config) -> Self {
        let name = std::env::var("FIREGUARD_BLOB_BACKEND").unwrap_or_else(|_| "local".to_string());
        Self::select(
            &name,
            cfg.results_dir.clone(),
            cfg.video_storage_dir.clone(),
        )
    }

    /// 按名称装配（便于测试，不读环境变量）。
    pub fn select(name: &str, results_dir: PathBuf, video_dir: PathBuf) -> Self {
        if matches!(name.trim().to_ascii_lowercase().as_str(), "s3" | "minio") {
            #[cfg(feature = "object-store")]
            {
                return match fg_infra::object_store::S3Config::from_env() {
                    Ok(config) => {
                        Self::S3(Arc::new(fg_infra::object_store::S3BlobStore::new(config)))
                    }
                    Err(err) => {
                        tracing::warn!("[Blob] S3 配置不完整（{err}），回退本地文件系统");
                        Self::local(results_dir, video_dir)
                    }
                };
            }
            #[cfg(not(feature = "object-store"))]
            {
                tracing::warn!(
                    "[Blob] FIREGUARD_BLOB_BACKEND=s3 但未启用 object-store feature，回退本地"
                );
            }
        }
        Self::local(results_dir, video_dir)
    }

    /// 是否本地后端（`/storage`、`/results` 是否需要本地 ServeDir）。
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    /// 生成媒体访问 URL。
    ///
    /// Local：返回现有相对路径；S3：返回预签名直连 URL（有效期可配置，默认 10 分钟），
    /// 预签名失败时回退本地路径并告警。
    pub async fn url_for(
        &self,
        kind: BlobKind,
        user_id: &str,
        task_id: &str,
        file: &str,
    ) -> String {
        match self {
            Self::Local { .. } => self.local_url(kind, user_id, task_id, file),
            #[cfg(feature = "object-store")]
            Self::S3(store) => {
                let key = object_key(kind, user_id, task_id, file);
                match store.presign_get(&key, presign_ttl_secs()).await {
                    Ok(url) => url.url,
                    Err(err) => {
                        tracing::warn!("[Blob] 预签名失败（{key}）: {err}，回退本地路径");
                        self.local_url(kind, user_id, task_id, file)
                    }
                }
            }
        }
    }

    fn local_url(&self, kind: BlobKind, user_id: &str, task_id: &str, file: &str) -> String {
        match kind {
            BlobKind::Storage => format!("/storage/{task_id}/{file}"),
            BlobKind::Results => format!("/results/{user_id}/{task_id}/{file}"),
        }
    }
}

/// 对象键：与本地路径一一对应，便于 M2-04 直接按同一布局同步。
#[cfg(feature = "object-store")]
fn object_key(kind: BlobKind, user_id: &str, task_id: &str, file: &str) -> String {
    match kind {
        BlobKind::Storage => format!("storage/{task_id}/{file}"),
        BlobKind::Results => format!("results/{user_id}/{task_id}/{file}"),
    }
}

/// 预签名有效期（秒），默认 10 分钟。
#[cfg(feature = "object-store")]
fn presign_ttl_secs() -> u64 {
    presign_ttl_from(
        std::env::var("FIREGUARD_BLOB_PRESIGN_TTL_SECS")
            .ok()
            .as_deref(),
    )
}

/// 解析有效期：非法或 0 一律回落到默认 600 秒，避免签发立即失效的链接。
#[cfg(feature = "object-store")]
fn presign_ttl_from(raw: Option<&str>) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(600)
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "object-store")]
    #[test]
    fn presign_ttl_has_safe_default() {
        assert_eq!(super::presign_ttl_from(None), 600);
        assert_eq!(super::presign_ttl_from(Some("0")), 600);
        assert_eq!(super::presign_ttl_from(Some("abc")), 600);
        assert_eq!(super::presign_ttl_from(Some("120")), 120);
    }
}

/// 浏览器存活探测。
///
/// 桌面版双击启动后，用户关闭最后一个页面就希望服务一起退出；
/// 但服务不能凭"页面关闭"立刻自杀（刷新、多个标签、前进后退都会触发卸载）。
/// 所以用两级判定：
/// - 页面卸载时上报一次"leaving"，之后再无心跳 → 15 秒后退出（快速响应）
/// - 常规心跳 15 秒一次，超过 120 秒没有心跳 → 退出（浏览器被强杀/断电）
///
/// 只有便携桌面版启用"关浏览器即退出"；边缘版/平台版必须常驻（5.4），
/// 它们的 `should_exit()` 恒为 false。
pub struct Heartbeat {
    last: Mutex<Instant>,
    leaving: Mutex<Option<Instant>>,
    /// `--keep-alive`：常驻模式，完全不看心跳（服务/自启场景）。
    keep_alive: bool,
    profile: Profile,
    pub idle_timeout: Duration,
    pub leave_grace: Duration,
}

impl Heartbeat {
    /// 默认按便携桌面版语义构造（保留旧调用点）。
    pub fn new(keep_alive: bool, idle_timeout: Duration) -> Arc<Self> {
        Self::with_profile(Profile::default(), keep_alive, idle_timeout)
    }

    pub fn with_profile(profile: Profile, keep_alive: bool, idle_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            last: Mutex::new(Instant::now()),
            leaving: Mutex::new(None),
            keep_alive,
            profile,
            idle_timeout,
            leave_grace: Duration::from_secs(10),
        })
    }

    pub fn keep_alive(&self) -> bool {
        self.keep_alive
    }

    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// 收到心跳：刷新时间并取消"正在离开"标记（刷新页面会走到这里）。
    pub fn touch(&self) {
        *self.last.lock() = Instant::now();
        *self.leaving.lock() = None;
    }

    /// 页面卸载上报。
    pub fn mark_leaving(&self) {
        *self.leaving.lock() = Some(Instant::now());
    }

    pub fn should_exit(&self) -> bool {
        if self.keep_alive || !self.profile.idle_exit_enabled() {
            return false;
        }
        let idle = self.last.lock().elapsed();
        if idle > self.idle_timeout {
            return true;
        }
        matches!(*self.leaving.lock(), Some(at) if at.elapsed() > self.leave_grace && idle > self.leave_grace)
    }
}

/// 进程级退出信号：HTTP 管理接口（`POST /api/system/shutdown`）与空闲看门狗共用。
///
/// 放在进程静态里而不是 `AppState` 字段，避免新增字段迫使所有测试/入口同步改结构体字面量。
static SHUTDOWN_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SHUTDOWN_NOTIFY: std::sync::OnceLock<Arc<tokio::sync::Notify>> = std::sync::OnceLock::new();

fn shutdown_notify() -> Arc<tokio::sync::Notify> {
    SHUTDOWN_NOTIFY
        .get_or_init(|| Arc::new(tokio::sync::Notify::new()))
        .clone()
}

/// 请求服务优雅退出（停止任务、关闭 MediaMTX、释放端口）。
pub fn request_shutdown() {
    SHUTDOWN_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
    shutdown_notify().notify_waiters();
    // notify_waiters 不会给尚未开始等待的接收者留许可；补一次 notify_one 兜底。
    shutdown_notify().notify_one();
}

pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// 等待退出信号（可被多次/多任务等待；退出请求先到也会立即返回）。
pub async fn wait_for_shutdown() {
    loop {
        if shutdown_requested() {
            return;
        }
        let notify = shutdown_notify();
        let notified = notify.notified();
        if shutdown_requested() {
            return;
        }
        notified.await;
    }
}

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub pool: Database,
    pub bus: Arc<NotificationBus>,
    pub media: Arc<MediaServer>,
    pub engine: Arc<Engine>,
    pub started_at: Instant,
    pub heartbeat: Arc<Heartbeat>,
    /// 有任务在跑时为 true：此时即使浏览器关闭也不退出，避免中断检测/录像。
    pub busy: Arc<AtomicBool>,
}

impl AppState {
    pub fn set_busy(&self, busy: bool) {
        self.busy.store(busy, Ordering::Relaxed);
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }

    /// 对象存储后端。挂在 `Engine` 上随内核一起装配，避免新增 `AppState` 字段
    /// 迫使各入口（fireguardd / fg-platformd / 测试）同步改结构体字面量。
    pub fn blob(&self) -> &BlobBackend {
        self.engine.blob.as_ref()
    }
}
