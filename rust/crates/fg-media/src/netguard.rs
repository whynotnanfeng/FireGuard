//! 出站地址白名单（SSRF 防护）。
//!
//! 摄像头、ONVIF 设备和任务源地址都来自不可信输入（用户填写或局域网广播响应）。
//! 如果不加限制，一个被控设备或恶意配置就能让后端去访问 `169.254.169.254`
//! 之类的云元数据服务，或扫描本机/内网端口。
//!
//! 策略与实现取舍：
//! - 私网（RFC1918 / IPv6 ULA）默认放行：摄像头本来就在内网，不能一刀切禁用。
//! - HTTP(S) 的 loopback、以及 link-local / unspecified / multicast / 保留段一律拒绝。
//! - RTSP/RTMP 媒体源可按策略放行 loopback（[`OutboundPolicy::allow_loopback_media`]）：
//!   桌面/边缘场景的模拟器与本地转流常驻 `127.0.0.1`，而 RTSP/RTMP 无法用于
//!   任意本地 Web 探测，风险远低于放行 HTTP(S) loopback。
//! - URL 带 userinfo（`http://user:pass@host/`）拒绝：凭据应走独立参数，
//!   否则既容易泄漏到日志，也会让"目标主机"与"认证主体"混淆。
//! - 域名做一次 DNS 解析并校验所有解析结果，拒绝解析到保留地址的域名。
//!   **覆盖范围限制**：这是请求发起前的一次性检查，无法阻止 DNS rebinding
//!   （解析结果在检查和实际连接之间变化）。高安全场景应固定为 IP 或使用
//!   带出口代理的网络隔离；`check_dns = false` 仅用于性能敏感的循环（如
//!   WS-Discovery 接收），此时只校验字面量 IP，调用方必须在真正发请求前
//!   再用默认策略校验一次。
//!
//! 本模块不依赖 fg-server 类型，`fg-server` 的任务源地址校验可以直接复用。

use std::fmt;
use std::net::{IpAddr, ToSocketAddrs};

use reqwest::Url;

/// 出站策略。默认只允许 http/https，私网放行，域名做 DNS 校验。
#[derive(Debug, Clone)]
pub struct OutboundPolicy {
    pub allow_http: bool,
    pub allow_https: bool,
    /// RTSP/RTMP 仅用于媒体源（任务地址、ONVIF 返回的取流地址）。
    pub allow_rtsp: bool,
    pub allow_rtmp: bool,
    /// 非空时主机名必须命中白名单（不区分大小写）。
    pub allowed_hosts: Option<Vec<String>>,
    /// 是否允许 RFC1918 / IPv6 ULA 等私网地址。摄像头场景必须为 true。
    pub allow_private_networks: bool,
    /// 是否允许 RTSP/RTMP 媒体源使用 loopback（HTTP/HTTPS 始终拒绝 loopback）。
    pub allow_loopback_media: bool,
    /// 是否对域名做 DNS 解析并校验解析结果。见模块文档的覆盖范围说明。
    pub check_dns: bool,
}

impl Default for OutboundPolicy {
    fn default() -> Self {
        Self {
            allow_http: true,
            allow_https: true,
            allow_rtsp: false,
            allow_rtmp: false,
            allowed_hosts: None,
            allow_private_networks: true,
            allow_loopback_media: false,
            check_dns: true,
        }
    }
}

impl OutboundPolicy {
    /// ONVIF / HTTP 类出站：只允许 http/https。
    pub fn web() -> Self {
        Self::default()
    }

    /// 媒体源出站：在 http/https 之外允许 rtsp/rtmp，并放行 RTSP/RTMP 的 loopback。
    pub fn media() -> Self {
        Self {
            allow_rtsp: true,
            allow_rtmp: true,
            allow_loopback_media: true,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundError {
    InvalidUrl(String),
    UnsupportedScheme(String),
    UserInfoNotAllowed,
    MissingHost,
    HostNotAllowed(String),
    BlockedAddress(IpAddr),
    DnsResolutionFailed(String),
}

impl fmt::Display for OutboundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(err) => write!(f, "URL 解析失败: {err}"),
            Self::UnsupportedScheme(scheme) => write!(f, "不允许的出站协议: {scheme}"),
            Self::UserInfoNotAllowed => write!(f, "URL 不允许携带用户名/口令"),
            Self::MissingHost => write!(f, "URL 缺少主机名"),
            Self::HostNotAllowed(host) => write!(f, "主机不在白名单内: {host}"),
            Self::BlockedAddress(ip) => write!(f, "目标地址属于禁止的保留网段: {ip}"),
            Self::DnsResolutionFailed(err) => write!(f, "域名解析失败: {err}"),
        }
    }
}

impl std::error::Error for OutboundError {}

/// 校验出站 URL。成功时返回解析后的 [`Url`]，调用方应直接使用返回的 URL
/// 发请求，避免"校验一份、请求另一份"。
pub fn validate_outbound_url(raw: &str, policy: &OutboundPolicy) -> Result<Url, OutboundError> {
    let url = Url::parse(raw).map_err(|err| OutboundError::InvalidUrl(err.to_string()))?;

    let scheme = url.scheme().to_ascii_lowercase();
    let allowed = match scheme.as_str() {
        "http" => policy.allow_http,
        "https" => policy.allow_https,
        "rtsp" => policy.allow_rtsp,
        "rtmp" => policy.allow_rtmp,
        _ => false,
    };
    if !allowed {
        return Err(OutboundError::UnsupportedScheme(scheme));
    }

    // userinfo 既可能是凭据泄漏，也会让后续按 host 做白名单时出现歧义。
    if !url.username().is_empty() || url.password().is_some() {
        return Err(OutboundError::UserInfoNotAllowed);
    }

    let is_media_scheme = scheme == "rtsp" || scheme == "rtmp";
    let host = url.host_str().ok_or(OutboundError::MissingHost)?;
    if let Some(list) = &policy.allowed_hosts {
        if !list.iter().any(|item| item.eq_ignore_ascii_case(host)) {
            return Err(OutboundError::HostNotAllowed(host.to_string()));
        }
    }

    // IPv6 字面量在 host_str 里带方括号，去掉后再解析。
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        check_ip(ip, policy, is_media_scheme)?;
    } else if policy.check_dns {
        let port = url.port().unwrap_or(match scheme.as_str() {
            "https" => 443,
            "rtsp" => 554,
            "rtmp" => 1935,
            _ => 80,
        });
        let addrs = (host, port)
            .to_socket_addrs()
            .map_err(|err| OutboundError::DnsResolutionFailed(err.to_string()))?;
        let mut resolved_any = false;
        for addr in addrs {
            resolved_any = true;
            check_ip(addr.ip(), policy, is_media_scheme)?;
        }
        if !resolved_any {
            return Err(OutboundError::DnsResolutionFailed("无解析结果".to_string()));
        }
    }

    Ok(url)
}

fn check_ip(
    ip: IpAddr,
    policy: &OutboundPolicy,
    is_media_scheme: bool,
) -> Result<(), OutboundError> {
    // IPv4-mapped IPv6（::ffff:127.0.0.1）按内层 IPv4 判断，否则会绕过 loopback 检查。
    if let IpAddr::V6(v6) = ip {
        if let Some(v4) = v6.to_ipv4_mapped() {
            return check_ip(IpAddr::V4(v4), policy, is_media_scheme);
        }
    }
    // 只对 RTSP/RTMP 放行 loopback：HTTP(S) 仍禁止，避免任务源被用于本地 Web 探测。
    if is_media_scheme && policy.allow_loopback_media && ip.is_loopback() {
        return Ok(());
    }
    if is_blocked(ip, policy.allow_private_networks) {
        Err(OutboundError::BlockedAddress(ip))
    } else {
        Ok(())
    }
}

fn is_blocked(ip: IpAddr, allow_private: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
            {
                return true;
            }
            let octets = v4.octets();
            // 0.0.0.0/8 "本网络"
            if octets[0] == 0 {
                return true;
            }
            // 100.64.0.0/10 CGNAT：云厂商的元数据/内部服务常落在这里。
            if octets[0] == 100 && (64..=127).contains(&octets[1]) {
                return true;
            }
            // 192.0.0.0/24 IETF 协议分配
            if octets[0] == 192 && octets[1] == 0 && octets[2] == 0 {
                return true;
            }
            // 198.18.0.0/15 基准测试
            if octets[0] == 198 && (octets[1] == 18 || octets[1] == 19) {
                return true;
            }
            // 192.0.2.0/24、198.51.100.0/24、203.0.113.0/24 文档地址
            if v4.is_documentation() {
                return true;
            }
            // 240.0.0.0/4 保留（含 255.255.255.255 广播）
            if octets[0] >= 240 {
                return true;
            }
            if !allow_private && v4.is_private() {
                return true;
            }
            false
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            let segments = v6.segments();
            // fe80::/10 链路本地
            if (segments[0] & 0xffc0) == 0xfe80 {
                return true;
            }
            // 2001:db8::/32 文档地址
            if segments[0] == 0x2001 && segments[1] == 0x0db8 {
                return true;
            }
            // fc00::/7 唯一本地地址，属于私网
            if !allow_private && (segments[0] & 0xfe00) == 0xfc00 {
                return true;
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_loopback_and_link_local_metadata() {
        let policy = OutboundPolicy::web();
        assert_eq!(
            validate_outbound_url("http://127.0.0.1/onvif/device_service", &policy),
            Err(OutboundError::BlockedAddress("127.0.0.1".parse().unwrap()))
        );
        assert_eq!(
            validate_outbound_url("http://169.254.169.254/latest/meta-data/", &policy),
            Err(OutboundError::BlockedAddress(
                "169.254.169.254".parse().unwrap()
            ))
        );
        assert!(matches!(
            validate_outbound_url("http://[::1]/", &policy),
            Err(OutboundError::BlockedAddress(_))
        ));
    }

    #[test]
    fn rejects_non_http_schemes_and_userinfo() {
        let policy = OutboundPolicy::web();
        assert_eq!(
            validate_outbound_url("file:///etc/passwd", &policy),
            Err(OutboundError::UnsupportedScheme("file".to_string()))
        );
        assert_eq!(
            validate_outbound_url("rtsp://192.168.1.64:554/live", &policy),
            Err(OutboundError::UnsupportedScheme("rtsp".to_string()))
        );
        assert_eq!(
            validate_outbound_url("http://user:pass@192.168.1.10/onvif", &policy),
            Err(OutboundError::UserInfoNotAllowed)
        );
        assert_eq!(
            validate_outbound_url("http://user@192.168.1.10/onvif", &policy),
            Err(OutboundError::UserInfoNotAllowed)
        );
    }

    #[test]
    fn allows_private_lan_http_and_rtsp() {
        let url = validate_outbound_url(
            "http://192.168.1.10/onvif/device_service",
            &OutboundPolicy::web(),
        )
        .expect("内网摄像头地址应放行");
        assert_eq!(url.host_str(), Some("192.168.1.10"));

        let rtsp = validate_outbound_url(
            "rtsp://192.168.1.64:554/Streaming/Channels/101",
            &OutboundPolicy::media(),
        )
        .expect("RTSP 媒体源应放行");
        assert_eq!(rtsp.port(), Some(554));
    }

    #[test]
    fn media_policy_allows_loopback_rtsp_but_not_http() {
        let policy = OutboundPolicy::media();
        // 本机模拟器 / 本地转流：RTSP 与 RTMP 放行 loopback（含 localhost 与 IPv6）。
        assert!(validate_outbound_url("rtsp://127.0.0.1:8555/cam_1", &policy).is_ok());
        assert!(validate_outbound_url("rtmp://127.0.0.1:1935/live/test", &policy).is_ok());
        assert!(validate_outbound_url("rtsp://localhost:8555/cam_1", &policy).is_ok());
        assert!(validate_outbound_url("rtsp://[::1]:8555/cam_1", &policy).is_ok());

        // HTTP(S) 即使使用媒体策略也不得访问 loopback，避免任务源被用于本地 Web 探测。
        assert_eq!(
            validate_outbound_url("http://127.0.0.1:9997/config", &policy),
            Err(OutboundError::BlockedAddress("127.0.0.1".parse().unwrap()))
        );
        // link-local / 云元数据地址仍然拒绝。
        assert!(matches!(
            validate_outbound_url("rtsp://169.254.169.254/live", &policy),
            Err(OutboundError::BlockedAddress(_))
        ));
    }

    #[test]
    fn rejects_domains_resolving_to_blocked_addresses() {
        // localhost 一定解析到 loopback；域名解析检查必须拦住它。
        let err = validate_outbound_url("http://localhost:8080/", &OutboundPolicy::web())
            .expect_err("localhost 应被拒绝");
        assert!(matches!(err, OutboundError::BlockedAddress(_)), "{err:?}");
    }

    #[test]
    fn host_allowlist_is_enforced() {
        let policy = OutboundPolicy {
            allowed_hosts: Some(vec!["camera.local".to_string()]),
            check_dns: false,
            ..OutboundPolicy::web()
        };
        assert!(validate_outbound_url("http://camera.local/onvif", &policy).is_ok());
        assert_eq!(
            validate_outbound_url("http://192.168.1.10/onvif", &policy),
            Err(OutboundError::HostNotAllowed("192.168.1.10".to_string()))
        );
    }

    #[test]
    fn literal_only_policy_skips_dns_but_still_checks_literal_ips() {
        let policy = OutboundPolicy {
            check_dns: false,
            ..OutboundPolicy::web()
        };
        // 未做 DNS 时域名放行是已知覆盖范围（见模块文档）。
        assert!(validate_outbound_url("http://unresolved.example/", &policy).is_ok());
        assert!(matches!(
            validate_outbound_url("http://127.0.0.1/", &policy),
            Err(OutboundError::BlockedAddress(_))
        ));
    }

    #[test]
    fn private_networks_can_be_disabled() {
        let policy = OutboundPolicy {
            allow_private_networks: false,
            ..OutboundPolicy::web()
        };
        assert!(matches!(
            validate_outbound_url("http://192.168.1.10/", &policy),
            Err(OutboundError::BlockedAddress(_))
        ));
    }
}
