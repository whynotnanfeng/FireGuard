//! MediaMTX 生命周期管理：进程启动、路径动态注册、就绪探测与停止。
//!
//! 只做“编排”，协议栈完全复用 MediaMTX；Rust 侧不解析 RTSP/HLS 数据包。
//!
//! 安全边界（便携版默认单机）：所有监听地址只绑 loopback，API 使用随机凭据的
//! internal 鉴权，且不配置 `paths.all.source: publisher` 兜底——只允许经 API
//! 动态注册的路径，防止任意人向本地实例推流或把实例当开放中继。

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use rand::Rng;
use serde_json::json;

use crate::config::Config;

/// MediaMTX API 凭据。只在自建实例时生成并保存在内存，不落盘、不写日志。
struct ApiCredentials {
    username: String,
    password: String,
}

impl ApiCredentials {
    fn generate() -> Self {
        // 只用字母数字：避免 URL userinfo / YAML 引号转义问题。
        const CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut rng = rand::thread_rng();
        let mut pick = |len: usize| -> String {
            (0..len)
                .map(|_| CHARSET[rng.gen_range(0..CHARSET.len())] as char)
                .collect()
        };
        Self {
            username: format!("fg_{}", pick(10)),
            password: pick(28),
        }
    }
}

// 手写 Debug 并把口令脱敏：结构体一旦被打进日志（含 `{:?}` 调试输出）也不会泄漏。
impl std::fmt::Debug for ApiCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiCredentials")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// 生成配置时用到的端口，单独提取以便对配置文件做纯函数测试。
#[derive(Debug, Clone, Copy)]
struct MtxPorts {
    rtsp: u16,
    api: u16,
    hls: u16,
    webrtc: u16,
    webrtc_udp: u16,
}

pub struct MediaServer {
    cfg: Arc<Config>,
    child: Mutex<Option<Child>>,
    client: reqwest::Client,
    leased: Mutex<bool>,
    credentials: Mutex<Option<ApiCredentials>>,
}

impl MediaServer {
    pub fn new(cfg: Config) -> Arc<Self> {
        Arc::new(Self {
            cfg: Arc::new(cfg),
            child: Mutex::new(None),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap_or_default(),
            leased: Mutex::new(false),
            credentials: Mutex::new(None),
        })
    }

    /// MediaMTX API 基地址。自建实例的凭据会以 userinfo 形式带上。
    ///
    /// fg-server 的 WebRTC 信令代理只能拿到这个字符串（无法额外传 header），
    /// 而 MediaMTX 的 `/api/webrtc` 需要 `api` 权限。reqwest 会把 URL userinfo
    /// 转成 Basic Auth 并从 URL 中剥离（见 reqwest `extract_authority`），
    /// 因此这里是既有代理在不改动 fg-server 的前提下继续可用的唯一兼容做法。
    pub fn api_url(&self) -> String {
        match self.credentials.lock().as_ref() {
            Some(cred) => format!(
                "http://{}:{}@127.0.0.1:{}",
                cred.username, cred.password, self.cfg.mediamtx_api_port
            ),
            None => self.api_base(),
        }
    }

    /// 不含凭据的 API 基地址，仅用于内部请求（凭据通过 header 传，避免出现在错误日志里）。
    fn api_base(&self) -> String {
        self.cfg.mediamtx_api_url()
    }

    pub fn rtsp_base(&self) -> String {
        format!("rtsp://127.0.0.1:{}/", self.cfg.mediamtx_rtsp_port)
    }

    pub fn is_ready(&self) -> bool {
        port_open(self.cfg.mediamtx_api_port, 200)
    }

    /// 确保 MediaMTX 可用：已存在则复用（租约模式），否则拉起自带实例。
    pub async fn ensure_started(&self) -> Result<()> {
        if self.is_ready() {
            // 自己已经拉起过：无需再判断租约，也不能覆盖内存里的 API 凭据。
            if self.child.lock().is_some() {
                return Ok(());
            }
            *self.leased.lock() = true;
            tracing::warn!(
                "[MediaMTX] 复用已在运行的实例 :{}；无法确认其监听地址、API 鉴权与 paths 白名单是否符合安全要求",
                self.cfg.mediamtx_api_port
            );
            return Ok(());
        }

        // 裸文件名（无目录分隔）走 PATH 解析：容器镜像通常把 mediamtx 装到
        // /usr/local/bin，此时不存在 ResourceDir 内的文件，is_file() 会误判为缺失。
        let is_bare = self
            .cfg
            .mediamtx_path
            .parent()
            .map(|parent| parent.as_os_str().is_empty())
            .unwrap_or(true);
        if !is_bare && !self.cfg.mediamtx_path.is_file() {
            anyhow::bail!("未找到 mediamtx: {}", self.cfg.mediamtx_path.display());
        }

        let credentials = ApiCredentials::generate();
        let config_path = self.write_config(&credentials)?;
        let log_path = self.cfg.logs_dir.join("mediamtx_internal.log");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .context("无法打开 MediaMTX 日志文件")?;
        let log_err = log.try_clone().context("无法复制日志句柄")?;

        let mut cmd = Command::new(&self.cfg.mediamtx_path);
        cmd.arg(&config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        fg_platform::process::hide_console(&mut cmd);

        let child = cmd
            .spawn()
            .with_context(|| format!("启动 MediaMTX 失败: {}", self.cfg.mediamtx_path.display()))?;
        tracing::info!("[MediaMTX] 已启动 pid={}", child.id());
        *self.child.lock() = Some(child);
        *self.leased.lock() = false;
        // 凭据在启动成功后才生效，避免启动失败时 api_url() 带上无法使用的账号。
        *self.credentials.lock() = Some(credentials);

        // 轮询 API 端口而不是固定 sleep，通常 200~400ms 就绪。
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.is_ready() {
                tracing::info!("[MediaMTX] API 就绪 :{}", self.cfg.mediamtx_api_port);
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!("MediaMTX 5 秒内未打开 API 端口")
    }

    fn write_config(&self, credentials: &ApiCredentials) -> Result<PathBuf> {
        let path = self.cfg.data_dir.join("mediamtx.generated.yaml");
        let ports = MtxPorts {
            rtsp: self.cfg.mediamtx_rtsp_port,
            api: self.cfg.mediamtx_api_port,
            hls: self.cfg.mediamtx_hls_port,
            webrtc: self.cfg.mediamtx_webrtc_port,
            webrtc_udp: self.cfg.mediamtx_webrtc_udp_port,
        };
        let content = render_config(ports, credentials);
        let mut file =
            std::fs::File::create(&path).with_context(|| format!("无法写入 {}", path.display()))?;
        file.write_all(content.as_bytes())?;
        Ok(path)
    }

    /// 注册拉流代理路径（用于 WebRTC 低延迟预览）。
    pub async fn register_proxy(
        &self,
        task_id: &str,
        source: &str,
        channel: usize,
    ) -> Result<String> {
        let suffix = if channel == 0 { "rgb" } else { "ir" };
        let name = format!("fg_{task_id}_{suffix}");
        let url = format!("{}/v3/config/paths/add/{}", self.api_base(), name);
        let body = json!({ "source": source, "sourceOnDemand": false });
        let resp = self
            .authorized(self.client.post(&url))
            .json(&body)
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => {
                tracing::info!("[MediaMTX] 代理已注册 {} <- {}", name, redact(source));
                Ok(format!("{}/{}", self.rtsp_base(), name))
            }
            Ok(r) => {
                let code = r.status();
                let text = r.text().await.unwrap_or_default();
                tracing::warn!("[MediaMTX] 注册代理失败 {}: {} {}", name, code, text);
                Ok(source.to_string())
            }
            Err(err) => {
                tracing::warn!("[MediaMTX] 注册代理异常 {}: {}", name, err);
                Ok(source.to_string())
            }
        }
    }

    pub async fn unregister_proxy(&self, task_id: &str, channel: usize) {
        let suffix = if channel == 0 { "rgb" } else { "ir" };
        let name = format!("fg_{task_id}_{suffix}");
        let url = format!("{}/v3/config/paths/delete/{}", self.api_base(), name);
        let _ = self.authorized(self.client.delete(&url)).send().await;
    }

    /// 租约模式（外部实例）没有凭据，只能不发认证头。
    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.credentials.lock().as_ref() {
            Some(cred) => request.basic_auth(&cred.username, Some(&cred.password)),
            None => request,
        }
    }

    pub fn shutdown(&self) {
        let mut guard = self.child.lock();
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
            tracing::info!("[MediaMTX] 已停止");
        }
        *self.leased.lock() = false;
        *self.credentials.lock() = None;
    }
}

/// 生成 MediaMTX v1.18.1 配置。纯函数，便于断言安全属性。
///
/// 不配置 `paths.all`：任何未经 `/v3/config/paths/add` 注册的路径都会被拒绝，
/// 避免实例变成开放中继（历史配置里的 `source: publisher` 兜底就是这个问题）。
fn render_config(ports: MtxPorts, credentials: &ApiCredentials) -> String {
    let mut out = String::new();
    out.push_str("logLevel: warn\n");
    out.push_str("rtspTransports: [tcp]\n");
    // 全部绑定 loopback：外部网卡无法访问 RTSP/HLS/WebRTC/API。
    out.push_str(&format!("rtspAddress: 127.0.0.1:{}\n", ports.rtsp));
    out.push_str("api: yes\n");
    out.push_str(&format!("apiAddress: 127.0.0.1:{}\n", ports.api));
    out.push_str("rtmp: no\n");
    out.push_str("srt: no\n");
    out.push_str(&format!("hlsAddress: 127.0.0.1:{}\n", ports.hls));
    out.push_str(&format!("webrtcAddress: 127.0.0.1:{}\n", ports.webrtc));
    // 不显式指定时 MediaMTX 固定占用 UDP 8189，同机第二个实例会启动失败。
    out.push_str(&format!(
        "webrtcLocalUDPAddress: 127.0.0.1:{}\n",
        ports.webrtc_udp
    ));
    out.push_str("authMethod: internal\n");
    out.push_str("authInternalUsers:\n");
    out.push_str(&format!("  - user: \"{}\"\n", credentials.username));
    out.push_str(&format!("    pass: \"{}\"\n", credentials.password));
    out.push_str("    ips: []\n");
    out.push_str("    permissions:\n");
    // 只给最小权限：API（动态注册路径）、publish/read（本机转发与预览）。
    for action in ["api", "publish", "read"] {
        out.push_str(&format!("      - action: {action}\n"));
        out.push_str("        path:\n");
    }
    out.push_str("paths: {}\n");
    out
}

pub fn port_open(port: u16, timeout_ms: u64) -> bool {
    let addr: SocketAddr = match format!("127.0.0.1:{port}").parse() {
        Ok(a) => a,
        Err(_) => return false,
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).is_ok()
}

/// 日志脱敏：摄像头 URL 里可能带账号密码。
fn redact(url: &str) -> String {
    if let Some(idx) = url.find("://") {
        let rest = &url[idx + 3..];
        if let Some(at) = rest.find('@') {
            return format!("{}://***@{}", &url[..idx], &rest[at + 1..]);
        }
    }
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_config() -> Config {
        Config {
            data_dir: PathBuf::from("."),
            logs_dir: PathBuf::from("."),
            stream_frame_width: 320,
            stream_frame_height: 180,
            capture_fps: 10.0,
            hls_segment_seconds: 1.0,
            stream_retention_hours: 1.0,
            hls_queue_frames: 4,
            ffmpeg_path: PathBuf::from("ffmpeg"),
            mediamtx_path: PathBuf::from("mediamtx"),
            mediamtx_rtsp_port: 8554,
            mediamtx_api_port: 9997,
            mediamtx_hls_port: 8888,
            mediamtx_webrtc_port: 8889,
            mediamtx_webrtc_udp_port: 8189,
        }
    }

    fn credentials() -> ApiCredentials {
        ApiCredentials {
            username: "fg_testuser".to_string(),
            password: "S3cretPassw0rd".to_string(),
        }
    }

    fn ports() -> MtxPorts {
        MtxPorts {
            rtsp: 8554,
            api: 9997,
            hls: 8888,
            webrtc: 8889,
            webrtc_udp: 8189,
        }
    }

    #[test]
    fn generated_config_binds_loopback_only() {
        let text = render_config(ports(), &credentials());
        for key in [
            "rtspAddress",
            "apiAddress",
            "hlsAddress",
            "webrtcAddress",
            "webrtcLocalUDPAddress",
        ] {
            let line = text
                .lines()
                .find(|line| line.trim_start().starts_with(key))
                .unwrap_or_else(|| panic!("缺少 {key}"));
            assert!(
                line.contains(": 127.0.0.1:"),
                "{key} 必须绑定 loopback: {line}"
            );
            assert!(!line.contains(": :"), "{key} 不允许全网卡写法: {line}");
        }
    }

    #[test]
    fn generated_config_has_no_publisher_fallback() {
        let text = render_config(ports(), &credentials());
        assert!(!text.contains("source: publisher"));
        assert!(!text.contains("all:"), "不能保留 paths.all 通配路径");
        assert!(text.contains("paths: {}"));
    }

    #[test]
    fn generated_config_enables_internal_auth_with_minimal_permissions() {
        let text = render_config(ports(), &credentials());
        assert!(text.contains("authMethod: internal"));
        assert!(text.contains("authInternalUsers:"));
        assert!(text.contains("user: \"fg_testuser\""));
        assert!(text.contains("pass: \"S3cretPassw0rd\""));
        // 只允许 api/publish/read，不额外授予 playback 等权限。
        let actions: Vec<&str> = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("- action: "))
            .collect();
        assert_eq!(actions, vec!["api", "publish", "read"]);
    }

    #[test]
    fn credentials_debug_redacts_password() {
        let text = format!("{:?}", credentials());
        assert!(text.contains("fg_testuser"));
        assert!(!text.contains("S3cretPassw0rd"));
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn api_url_carries_credentials_only_for_owned_instance() {
        let server = MediaServer::new(test_config());
        assert_eq!(server.api_url(), "http://127.0.0.1:9997");
        *server.credentials.lock() = Some(credentials());
        assert_eq!(
            server.api_url(),
            "http://fg_testuser:S3cretPassw0rd@127.0.0.1:9997"
        );
    }

    #[tokio::test]
    async fn missing_bare_binary_reports_spawn_failure() {
        let dir = std::env::temp_dir().join(format!("fg-mtx-missing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let mut cfg = test_config();
        cfg.data_dir = dir.clone();
        cfg.logs_dir = dir.clone();
        // 裸文件名意味着走 PATH；这里保证 PATH 中不存在该名字。
        cfg.mediamtx_path = std::path::PathBuf::from("fg-mediamtx-does-not-exist");
        cfg.mediamtx_api_port = 0;
        let server = MediaServer::new(cfg);

        let err = server
            .ensure_started()
            .await
            .expect_err("缺失二进制必须报错而不是静默降级");
        let message = format!("{err:#}");
        assert!(message.contains("启动 MediaMTX 失败"), "{message}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
