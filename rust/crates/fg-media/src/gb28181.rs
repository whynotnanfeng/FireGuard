//! GB28181（GB/T 28181-2016）协议核心：SIP 编解码、MANSCDP XML、设备注册与目录、
//! INVITE 会话状态机骨架与级联客户端骨架。
//!
//! # 覆盖范围
//! - SIP 消息（REGISTER / MESSAGE / INVITE / ACK / BYE / OPTIONS）的解析与构造，
//!   含 Via/From/To/Call-ID/CSeq/Contact/Max-Forwards/Content-Type 与响应构造。
//! - MANSCDP XML：Catalog 查询/响应、DeviceInfo 响应、Keepalive，手写最小解析器与转义。
//! - 设备注册校验（20 位设备 ID、域匹配、RFC2617 MD5 摘要）、在线状态、keepalive 刷新、
//!   超时离线、目录合并。
//! - INVITE → 100 Trying → 200 OK（SDP）→ ACK → BYE 的状态机骨架。
//! - 级联：向上级平台 REGISTER（带 Expires）、401 摘要重试、Catalog 应答、Keepalive 定时。
//!
//! # 明确不做的边界
//! - **不含 RTP/PS 媒体解包**：INVITE 只协商 SDP，收到 200 OK 后由调用方决定拉流方式。
//!   后续接入点：把 SDP 里的 `m=video` 端口与 `y=` SSRC 交给 MediaMTX/FFmpeg，
//!   复用现有 `fg-media` 的采集、标注与录像链路。
//! - **UDP SIP 服务已实现**（[`serve_udp`] / [`SipServer`]）：REGISTER / MESSAGE / INVITE /
//!   ACK / BYE / OPTIONS 的接收与应答闭环；级联侧仍由 [`CascadeClient::keepalive_loop`]
//!   借助调用方提供的发送闭包完成。
//! - **不含 TCP 传输**：`GB28181_TCP` 只为兼容配置保留，本版本固定走 UDP。
//! - **不含国密/证书**（SM2/SM3/SM4、TLS）：只实现 RFC2617 MD5 摘要的最小校验。
//! - XML 解析器只服务 MANSCDP 的扁平结构，不是通用 XML 实现；声明 GB2312/GBK 的中文
//!   文本按 UTF-8 尽力解码，非法字节会变成替换字符，但标签结构不受影响。

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rand::RngCore;
use tokio::net::UdpSocket;
use tokio::time::timeout;

const MANSCDP_CONTENT_TYPE: &str = "Application/MANSCDP+xml";
const SDP_CONTENT_TYPE: &str = "application/sdp";
const USER_AGENT: &str = "FireGuard-GB28181/3.0";
const DEFAULT_EXPIRES_SECS: u32 = 3600;

// ── 错误类型 ───────────────────────────────────────────────────────────────

/// GB28181 协议核心的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GbError {
    /// 起止行不是合法的 SIP 请求行/状态行。
    InvalidStartLine(String),
    /// 头部格式错误（缺冒号、折叠行孤立等）。
    MalformedHeader(String),
    /// 缺少必需头部。
    MissingHeader(String),
    /// Content-Length 声明与实际消息体长度不一致，或无法解析。
    InvalidContentLength(String),
    /// 设备 ID 不是 20 位数字。
    InvalidDeviceId(String),
    /// 设备域与本地域不匹配。
    DomainMismatch { expected: String, actual: String },
    /// 认证失败（缺 Authorization、摘要不匹配、nonce 失效等）。
    Unauthorized(String),
    /// 摘要算法不受支持（仅支持 MD5）。
    UnsupportedAlgorithm(String),
    /// 会话状态机非法转移。
    InvalidTransition {
        from: InviteState,
        event: &'static str,
    },
    /// MANSCDP XML 解析失败。
    Xml(String),
    /// 设备/级联客户端尚未注册。
    NotRegistered(String),
    /// 未配置级联上级平台。
    NoPlatform,
    /// 传输层未接入（本模块不实现 SIP 监听/发送）。
    Transport(String),
}

impl fmt::Display for GbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStartLine(line) => write!(f, "非法的 SIP 起始行: {line}"),
            Self::MalformedHeader(err) => write!(f, "SIP 头部格式错误: {err}"),
            Self::MissingHeader(name) => write!(f, "缺少必需的 SIP 头部: {name}"),
            Self::InvalidContentLength(err) => write!(f, "Content-Length 校验失败: {err}"),
            Self::InvalidDeviceId(id) => write!(f, "非法的 GB28181 设备 ID: {id}"),
            Self::DomainMismatch { expected, actual } => {
                write!(f, "设备域不匹配（期望 {expected}，实际 {actual}）")
            }
            Self::Unauthorized(err) => write!(f, "认证失败: {err}"),
            Self::UnsupportedAlgorithm(alg) => write!(f, "不支持的摘要算法: {alg}"),
            Self::InvalidTransition { from, event } => {
                write!(f, "会话状态非法转移：当前 {}，事件 {event}", from.as_str())
            }
            Self::Xml(err) => write!(f, "MANSCDP XML 解析失败: {err}"),
            Self::NotRegistered(id) => write!(f, "尚未注册: {id}"),
            Self::NoPlatform => write!(f, "未配置级联上级平台（GbConfig.platform_id 为空）"),
            Self::Transport(err) => write!(f, "SIP 传输层未接入: {err}"),
        }
    }
}

impl std::error::Error for GbError {}

// ── SIP 方法 ───────────────────────────────────────────────────────────────

/// SIP 请求方法。不认识的扩展方法归入 [`SipMethod::Unknown`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SipMethod {
    Register,
    Message,
    Invite,
    Ack,
    Bye,
    Options,
    Unknown,
}

impl SipMethod {
    /// 解析方法名（大小写不敏感）。
    pub fn parse(raw: &str) -> Self {
        let name = raw.trim();
        if name.eq_ignore_ascii_case("REGISTER") {
            Self::Register
        } else if name.eq_ignore_ascii_case("MESSAGE") {
            Self::Message
        } else if name.eq_ignore_ascii_case("INVITE") {
            Self::Invite
        } else if name.eq_ignore_ascii_case("ACK") {
            Self::Ack
        } else if name.eq_ignore_ascii_case("BYE") {
            Self::Bye
        } else if name.eq_ignore_ascii_case("OPTIONS") {
            Self::Options
        } else {
            Self::Unknown
        }
    }

    /// 标准大写方法名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Register => "REGISTER",
            Self::Message => "MESSAGE",
            Self::Invite => "INVITE",
            Self::Ack => "ACK",
            Self::Bye => "BYE",
            Self::Options => "OPTIONS",
            Self::Unknown => "UNKNOWN",
        }
    }
}

// ── SIP 消息 ───────────────────────────────────────────────────────────────

/// 一条 SIP 消息（请求或响应）。
///
/// 头部键保留首次出现的原始大小写；查找时大小写不敏感。同名头（如多个 Via/Contact）
/// 在解析时按 RFC 3261 用 `", "` 合并为一条，避免 BTreeMap 丢头。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipMessage {
    pub start_line: String,
    pub headers: BTreeMap<String, String>,
    /// 消息体按原始字节保留（可能是 SDP、MANSCDP XML 或 GBK 文本）。
    pub body: Vec<u8>,
}

impl SipMessage {
    /// 用起始行创建空消息。
    pub fn new(start_line: impl Into<String>) -> Self {
        Self {
            start_line: start_line.into(),
            headers: BTreeMap::new(),
            body: Vec::new(),
        }
    }

    /// 是否为请求（起始行不以 `SIP/2.0` 开头）。
    pub fn is_request(&self) -> bool {
        !self.start_line.starts_with("SIP/2.0")
    }

    /// 请求方法；响应返回 [`SipMethod::Unknown`]。
    pub fn method(&self) -> SipMethod {
        if self.is_request() {
            SipMethod::parse(self.method_name().unwrap_or(""))
        } else {
            SipMethod::Unknown
        }
    }

    /// 原始方法名（请求才有）。
    pub fn method_name(&self) -> Option<&str> {
        if self.is_request() {
            self.start_line.split_whitespace().next()
        } else {
            None
        }
    }

    /// 响应状态码（响应才有）。
    pub fn status_code(&self) -> Option<u16> {
        if self.is_request() {
            return None;
        }
        self.start_line.split_whitespace().nth(1)?.parse().ok()
    }

    /// 大小写不敏感地取头部值。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// 设置/覆盖头部（先按大小写不敏感删除旧值）。
    pub fn set_header(&mut self, name: impl AsRef<str>, value: impl Into<String>) {
        let name = name.as_ref();
        if let Some(existing) = self
            .headers
            .keys()
            .find(|key| key.eq_ignore_ascii_case(name))
            .cloned()
        {
            self.headers.remove(&existing);
        }
        self.headers.insert(name.to_string(), value.into());
    }

    /// 取 CSeq（序号 + 方法）。
    pub fn cseq(&self) -> Option<(u32, SipMethod)> {
        let value = self.header("CSeq")?;
        let mut parts = value.split_whitespace();
        let number = parts.next()?.parse().ok()?;
        Some((number, SipMethod::parse(parts.next().unwrap_or(""))))
    }

    /// Call-ID。
    pub fn call_id(&self) -> Option<&str> {
        self.header("Call-ID")
    }

    /// 序列化为字节流；`Content-Length` 按实际 `body` 长度重写。
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut head = String::new();
        head.push_str(&self.start_line);
        head.push_str("\r\n");
        for (name, value) in &self.headers {
            if name.eq_ignore_ascii_case("Content-Length") {
                continue;
            }
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        head.push_str("Content-Length: ");
        head.push_str(&self.body.len().to_string());
        head.push_str("\r\n\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }

    /// 构造 REGISTER 请求。
    ///
    /// `target_uri` 填 Request-URI（通常 `sip:{domain}`），To 使用本端身份。
    pub fn register(
        account: &SipAccount,
        target_uri: &str,
        call_id: &str,
        cseq: u32,
        expires_secs: u32,
    ) -> Self {
        let mut message = Self::base_request(
            account,
            "REGISTER",
            target_uri,
            &format!("<{}>", account.uri()),
            call_id,
            cseq,
        );
        message.set_header("Expires", expires_secs.to_string());
        message
    }

    /// 构造 MESSAGE 请求（MANSCDP XML 走这里）。
    pub fn message(
        account: &SipAccount,
        target_uri: &str,
        call_id: &str,
        cseq: u32,
        body: impl AsRef<[u8]>,
    ) -> Self {
        let mut message = Self::base_request(
            account,
            "MESSAGE",
            target_uri,
            &format!("<{target_uri}>"),
            call_id,
            cseq,
        );
        message.set_header("Content-Type", MANSCDP_CONTENT_TYPE);
        message.body = body.as_ref().to_vec();
        message
    }

    /// 构造 INVITE 请求，`sdp` 为应用/视频会话描述。
    pub fn invite(
        account: &SipAccount,
        target_uri: &str,
        call_id: &str,
        cseq: u32,
        sdp: &str,
    ) -> Self {
        let mut message = Self::base_request(
            account,
            "INVITE",
            target_uri,
            &format!("<{target_uri}>"),
            call_id,
            cseq,
        );
        message.set_header("Content-Type", SDP_CONTENT_TYPE);
        message.body = sdp.as_bytes().to_vec();
        message
    }

    /// 构造 ACK 请求。`to_tag` 来自 200 OK 的 To 头。
    pub fn ack(
        account: &SipAccount,
        target_uri: &str,
        call_id: &str,
        cseq: u32,
        to_tag: Option<&str>,
    ) -> Self {
        Self::base_request(
            account,
            "ACK",
            target_uri,
            &to_header(target_uri, to_tag),
            call_id,
            cseq,
        )
    }

    /// 构造 BYE 请求。
    pub fn bye(
        account: &SipAccount,
        target_uri: &str,
        call_id: &str,
        cseq: u32,
        to_tag: Option<&str>,
    ) -> Self {
        Self::base_request(
            account,
            "BYE",
            target_uri,
            &to_header(target_uri, to_tag),
            call_id,
            cseq,
        )
    }

    fn base_request(
        account: &SipAccount,
        method: &str,
        target_uri: &str,
        to_header_value: &str,
        call_id: &str,
        cseq: u32,
    ) -> Self {
        let mut message = Self::new(format!("{method} {target_uri} SIP/2.0"));
        let branch = format!("z9hG4bK{}", stable_tag(call_id, method));
        message.set_header(
            "Via",
            format!("SIP/2.0/UDP {};rport;branch={branch}", account.host_port()),
        );
        message.set_header(
            "From",
            format!("<{}>;tag={}", account.uri(), stable_tag(call_id, "from")),
        );
        message.set_header("To", to_header_value.to_string());
        message.set_header("Call-ID", call_id);
        message.set_header("CSeq", format!("{cseq} {method}"));
        message.set_header("Contact", account.contact());
        message.set_header("Max-Forwards", "70");
        message.set_header("User-Agent", USER_AGENT);
        message
    }
}

/// 本地 SIP 身份（设备 ID + 域 + 可达地址）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipAccount {
    pub sip_id: String,
    pub domain: String,
    pub ip: String,
    pub port: u16,
}

impl SipAccount {
    pub fn new(
        sip_id: impl Into<String>,
        domain: impl Into<String>,
        ip: impl Into<String>,
        port: u16,
    ) -> Self {
        Self {
            sip_id: sip_id.into(),
            domain: domain.into(),
            ip: ip.into(),
            port,
        }
    }

    /// `sip:{id}@{domain}`
    pub fn uri(&self) -> String {
        format!("sip:{}@{}", self.sip_id, self.domain)
    }

    /// `{ip}:{port}`
    pub fn host_port(&self) -> String {
        format!("{}:{}", self.ip, self.port)
    }

    /// `<sip:{id}@{ip}:{port}>`
    pub fn contact(&self) -> String {
        format!("<sip:{}@{}>", self.sip_id, self.host_port())
    }
}

/// 由请求构造响应：复制 Via/From/To/Call-ID/CSeq，To 缺 tag 时补一个。
///
/// 消息体非空时默认 `Content-Type: Application/MANSCDP+xml`，调用方可覆盖。
pub fn build_response(
    request: &SipMessage,
    status: u16,
    reason: &str,
    body: &[u8],
) -> Result<SipMessage, GbError> {
    if !request.is_request() {
        return Err(GbError::MalformedHeader(
            "不能对一条 SIP 响应再构造响应".into(),
        ));
    }
    let call_id = request
        .header("Call-ID")
        .ok_or_else(|| GbError::MissingHeader("Call-ID".into()))?
        .to_string();
    let cseq = request
        .header("CSeq")
        .ok_or_else(|| GbError::MissingHeader("CSeq".into()))?
        .to_string();
    let to = request
        .header("To")
        .ok_or_else(|| GbError::MissingHeader("To".into()))?
        .to_string();

    let mut response = SipMessage::new(format!("SIP/2.0 {status} {reason}"));
    if let Some(via) = request.header("Via") {
        response.set_header("Via", via.to_string());
    }
    if let Some(from) = request.header("From") {
        response.set_header("From", from.to_string());
    }
    if has_tag(&to) {
        response.set_header("To", to);
    } else {
        response.set_header("To", format!("{to};tag={}", stable_tag(&call_id, "to")));
    }
    response.set_header("Call-ID", call_id);
    response.set_header("CSeq", cseq);
    if !body.is_empty() {
        response.set_header("Content-Type", MANSCDP_CONTENT_TYPE);
    }
    response.body = body.to_vec();
    Ok(response)
}

/// 解析一条完整的 SIP 消息。要求 CRLF（容忍裸 LF）、头部折叠与 Content-Length 一致。
pub fn parse_sip(raw: &[u8]) -> Result<SipMessage, GbError> {
    let (head, body) = split_head_body(raw)?;
    let head = String::from_utf8_lossy(head);
    let mut lines = head
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let start_line = lines.next().unwrap_or("").trim().to_string();
    if start_line.is_empty() {
        return Err(GbError::InvalidStartLine("起始行为空".into()));
    }
    validate_start_line(&start_line)?;

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    let mut pending: Option<(String, String)> = None;
    for line in lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            let Some((_, value)) = pending.as_mut() else {
                return Err(GbError::MalformedHeader("折叠行缺少上一行".into()));
            };
            value.push(' ');
            value.push_str(line.trim());
            continue;
        }
        if let Some((name, value)) = pending.take() {
            insert_header(&mut headers, &name, value);
        }
        if line.trim().is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| GbError::MalformedHeader(format!("头部缺少冒号: {line}")))?;
        let name = name.trim();
        if name.is_empty() {
            return Err(GbError::MalformedHeader("头部名称为空".into()));
        }
        pending = Some((name.to_string(), value.trim().to_string()));
    }
    if let Some((name, value)) = pending {
        insert_header(&mut headers, &name, value);
    }

    let mut message = SipMessage {
        start_line,
        headers,
        body: body.to_vec(),
    };

    let declared =
        content_length(&message)?.ok_or_else(|| GbError::MissingHeader("Content-Length".into()))?;
    if declared != message.body.len() {
        return Err(GbError::InvalidContentLength(format!(
            "声明 {declared} 字节，实际 {} 字节",
            message.body.len()
        )));
    }
    validate_required_headers(&message)?;
    // 构造期不写 Content-Length，这里补齐，保证重新序列化后仍是自洽的。
    message.set_header("Content-Length", declared.to_string());
    Ok(message)
}

fn split_head_body(raw: &[u8]) -> Result<(&[u8], &[u8]), GbError> {
    if let Some(position) = find_bytes(raw, b"\r\n\r\n") {
        Ok((&raw[..position], &raw[position + 4..]))
    } else if let Some(position) = find_bytes(raw, b"\n\n") {
        Ok((&raw[..position], &raw[position + 2..]))
    } else {
        Err(GbError::MalformedHeader(
            "缺少头部与消息体之间的空行分隔".into(),
        ))
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn validate_start_line(line: &str) -> Result<(), GbError> {
    if let Some(rest) = line.strip_prefix("SIP/2.0 ") {
        let mut parts = rest.split_whitespace();
        let code = parts
            .next()
            .ok_or_else(|| GbError::InvalidStartLine(line.to_string()))?;
        if code.len() != 3
            || !code.bytes().all(|byte| byte.is_ascii_digit())
            || parts.next().is_none()
        {
            return Err(GbError::InvalidStartLine(line.to_string()));
        }
        return Ok(());
    }
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() != 3 || !parts[2].starts_with("SIP/2.0") {
        return Err(GbError::InvalidStartLine(line.to_string()));
    }
    Ok(())
}

fn validate_required_headers(message: &SipMessage) -> Result<(), GbError> {
    let required: &[&str] = if message.is_request() {
        &["Via", "From", "To", "Call-ID", "CSeq"]
    } else {
        &["Call-ID", "CSeq"]
    };
    for name in required {
        if message.header(name).is_none() {
            return Err(GbError::MissingHeader((*name).to_string()));
        }
    }
    Ok(())
}

fn insert_header(headers: &mut BTreeMap<String, String>, name: &str, value: String) {
    if let Some(position) = headers
        .keys()
        .position(|key| key.eq_ignore_ascii_case(name))
    {
        let key = headers
            .keys()
            .nth(position)
            .cloned()
            .unwrap_or_else(|| name.to_string());
        if let Some(slot) = headers.get_mut(&key) {
            slot.push_str(", ");
            slot.push_str(&value);
        }
    } else {
        headers.insert(name.to_string(), value);
    }
}

fn content_length(message: &SipMessage) -> Result<Option<usize>, GbError> {
    let Some(value) = message
        .header("Content-Length")
        .or_else(|| message.header("l"))
    else {
        return Ok(None);
    };
    let first = value.split(',').next().unwrap_or(value).trim();
    first
        .parse::<usize>()
        .map(Some)
        .map_err(|_| GbError::InvalidContentLength(format!("无法解析 Content-Length: {value}")))
}

fn has_tag(header: &str) -> bool {
    header.to_ascii_lowercase().contains(";tag=")
}

fn to_header(target_uri: &str, to_tag: Option<&str>) -> String {
    match to_tag {
        Some(tag) if !tag.is_empty() => format!("<{target_uri}>;tag={tag}"),
        _ => format!("<{target_uri}>"),
    }
}

/// 由种子派生稳定的 tag/branch 片段，便于同一 Call-ID 的请求保持一致性。
fn stable_tag(seed: &str, salt: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in format!("{seed}:{salt}").bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

// ── RFC2617 摘要（MD5）────────────────────────────────────────────────────

/// 摘要计算输入。
#[derive(Debug, Clone)]
pub struct DigestCredentials<'a> {
    pub method: &'a str,
    pub username: &'a str,
    pub realm: &'a str,
    pub nonce: &'a str,
    pub uri: &'a str,
    pub password: &'a str,
    pub algorithm: &'a str,
    pub qop: Option<&'a str>,
    pub nc: Option<&'a str>,
    pub cnonce: Option<&'a str>,
}

/// 计算 RFC2617 摘要（支持 MD5；qop=auth 时按带 nc/cnonce 的公式）。
pub fn digest_response(credentials: &DigestCredentials<'_>) -> Result<String, GbError> {
    if !credentials.algorithm.eq_ignore_ascii_case("MD5") {
        return Err(GbError::UnsupportedAlgorithm(
            credentials.algorithm.to_string(),
        ));
    }
    let ha1 = md5_hex(&format!(
        "{}:{}:{}",
        credentials.username, credentials.realm, credentials.password
    ));
    let ha2 = md5_hex(&format!("{}:{}", credentials.method, credentials.uri));
    let response = if let Some(qop) = credentials.qop {
        let nc = credentials
            .nc
            .ok_or_else(|| GbError::Unauthorized("qop 需要 nc".into()))?;
        let cnonce = credentials
            .cnonce
            .ok_or_else(|| GbError::Unauthorized("qop 需要 cnonce".into()))?;
        md5_hex(&format!(
            "{ha1}:{}:{nc}:{cnonce}:{qop}:{ha2}",
            credentials.nonce
        ))
    } else {
        md5_hex(&format!("{ha1}:{}:{ha2}", credentials.nonce))
    };
    Ok(response)
}

/// 解析 `WWW-Authenticate` 挑战并生成 `Authorization` 头。
pub fn digest_authorization(
    method: &str,
    uri: &str,
    username: &str,
    password: &str,
    challenge_header: &str,
) -> Result<String, GbError> {
    let params = parse_auth_params(challenge_header);
    let realm = params
        .get("realm")
        .ok_or_else(|| GbError::Unauthorized("认证挑战缺少 realm".into()))?;
    let nonce = params
        .get("nonce")
        .ok_or_else(|| GbError::Unauthorized("认证挑战缺少 nonce".into()))?;
    let algorithm = params.get("algorithm").map(String::as_str).unwrap_or("MD5");
    let qop = params.get("qop").map(String::as_str).filter(|value| {
        value
            .split(',')
            .any(|item| item.trim().eq_ignore_ascii_case("auth"))
    });
    let nc = qop.map(|_| "00000001".to_string());
    let cnonce = qop.map(|_| new_nonce());

    let credentials = DigestCredentials {
        method,
        username,
        realm,
        nonce,
        uri,
        password,
        algorithm,
        qop: qop.map(|_| "auth"),
        nc: nc.as_deref(),
        cnonce: cnonce.as_deref(),
    };
    let response = digest_response(&credentials)?;
    let mut header = format!(
        "Digest username=\"{username}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\", algorithm=MD5"
    );
    if qop.is_some() {
        header.push_str(&format!(
            ", qop=auth, nc={}, cnonce=\"{}\"",
            nc.as_deref().unwrap_or("00000001"),
            cnonce.as_deref().unwrap_or("")
        ));
    }
    Ok(header)
}

fn parse_auth_params(raw: &str) -> BTreeMap<String, String> {
    let trimmed = raw.trim();
    let body = strip_prefix_ci(trimmed, "digest ")
        .or_else(|| strip_prefix_ci(trimmed, "digest"))
        .unwrap_or(trimmed);
    let mut params = BTreeMap::new();
    for pair in split_auth_pairs(body) {
        if let Some((key, value)) = pair.split_once('=') {
            let key = key.trim().to_ascii_lowercase();
            if !key.is_empty() {
                params.insert(key, value.trim().trim_matches('"').to_string());
            }
        }
    }
    params
}

/// 按逗号切分，但不切分引号内的逗号。
fn split_auth_pairs(raw: &str) -> Vec<String> {
    let mut pairs = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ',' if !in_quotes => {
                if !current.trim().is_empty() {
                    pairs.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        pairs.push(current);
    }
    pairs
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let end = prefix.len();
    let head = text.get(..end)?;
    if head.eq_ignore_ascii_case(prefix) {
        text.get(end..)
    } else {
        None
    }
}

/// 生成 16 字节随机 nonce（十六进制字符串）。
pub fn new_nonce() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn md5_hex(text: &str) -> String {
    md5(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 最小 MD5 实现：GB28181 的 SIP 摘要只用到 MD5，单独实现避免为一次用途引入依赖。
fn md5(data: &[u8]) -> [u8; 16] {
    const SHIFTS: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in message.as_chunks::<64>().0 {
        let mut words = [0u32; 16];
        for (index, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            words[index] = u32::from_le_bytes(*word);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for (i, shift) in SHIFTS.iter().enumerate() {
            let (function, word_index) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            // K[i] = floor(abs(sin(i + 1)) * 2^32)，与查表结果一致。
            let constant = ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32;
            let sum = a
                .wrapping_add(function)
                .wrapping_add(constant)
                .wrapping_add(words[word_index]);
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(sum.rotate_left(*shift));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    digest
}

// ── 极简 XML 解析（只服务 MANSCDP）────────────────────────────────────────

/// 解析后的 XML 节点。属性只用于跳过，不保留（MANSCDP 的 `Num` 等属性可忽略）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct XmlNode {
    name: String,
    children: Vec<XmlNode>,
    text: String,
}

impl XmlNode {
    fn local_name(&self) -> &str {
        local_name(&self.name)
    }

    fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children
            .iter()
            .find(|child| child.local_name().eq_ignore_ascii_case(name))
    }

    fn child_text(&self, name: &str) -> Option<String> {
        self.child(name)
            .map(|child| xml_unescape(child.text.trim()))
    }

    fn descendants(&self, name: &str) -> Vec<&XmlNode> {
        let mut found = Vec::new();
        for child in &self.children {
            if child.local_name().eq_ignore_ascii_case(name) {
                found.push(child);
            }
            found.extend(child.descendants(name));
        }
        found
    }
}

fn local_name(tag: &str) -> &str {
    tag.rsplit(':').next().unwrap_or(tag)
}

fn parse_xml(input: &str) -> Result<XmlNode, GbError> {
    let mut position = 0;
    skip_misc(input, &mut position)?;
    parse_element(input, &mut position)
}

fn skip_ws(input: &str, position: &mut usize) {
    while let Some(ch) = input[*position..].chars().next() {
        if ch.is_whitespace() {
            *position += ch.len_utf8();
        } else {
            break;
        }
    }
}

fn skip_misc(input: &str, position: &mut usize) -> Result<(), GbError> {
    loop {
        skip_ws(input, position);
        let rest = &input[*position..];
        if let Some(after) = rest.strip_prefix("<?") {
            let end = after
                .find("?>")
                .ok_or_else(|| GbError::Xml("XML 声明未闭合".into()))?;
            *position += 2 + end + 2;
        } else if let Some(after) = rest.strip_prefix("<!--") {
            let end = after
                .find("-->")
                .ok_or_else(|| GbError::Xml("XML 注释未闭合".into()))?;
            *position += 4 + end + 3;
        } else if rest.starts_with("<!DOCTYPE") || rest.starts_with("<!doctype") {
            let end = rest
                .find('>')
                .ok_or_else(|| GbError::Xml("DOCTYPE 未闭合".into()))?;
            *position += end + 1;
        } else {
            return Ok(());
        }
    }
}

fn parse_element(input: &str, position: &mut usize) -> Result<XmlNode, GbError> {
    if !input[*position..].starts_with('<') {
        return Err(GbError::Xml(format!(
            "期望元素起始标签（字节位置 {position}）"
        )));
    }
    let start = *position + 1;
    let name_end = input[start..]
        .find(|ch: char| ch.is_whitespace() || ch == '>' || ch == '/')
        .map(|offset| start + offset)
        .ok_or_else(|| GbError::Xml("标签名未结束".into()))?;
    let name = input[start..name_end].to_string();
    if name.is_empty() {
        return Err(GbError::Xml("元素名为空".into()));
    }

    let mut cursor = name_end;
    loop {
        skip_ws(input, &mut cursor);
        let rest = &input[cursor..];
        if rest.starts_with("/>") {
            *position = cursor + 2;
            return Ok(XmlNode {
                name,
                children: Vec::new(),
                text: String::new(),
            });
        }
        if rest.starts_with('>') {
            *position = cursor + 1;
            break;
        }
        let equal = rest
            .find('=')
            .ok_or_else(|| GbError::Xml("属性缺少 =".into()))?;
        let attr_name = rest[..equal].trim().to_string();
        if attr_name.is_empty() {
            return Err(GbError::Xml("属性名为空".into()));
        }
        let after = &rest[equal + 1..];
        let after_trim = after.trim_start();
        let leading = after.len() - after_trim.len();
        let (value, consumed_from_after) = if let Some(stripped) = after_trim.strip_prefix('"') {
            let end = stripped
                .find('"')
                .ok_or_else(|| GbError::Xml("属性引号未闭合".into()))?;
            (stripped[..end].to_string(), leading + 1 + end + 1)
        } else if let Some(stripped) = after_trim.strip_prefix('\'') {
            let end = stripped
                .find('\'')
                .ok_or_else(|| GbError::Xml("属性引号未闭合".into()))?;
            (stripped[..end].to_string(), leading + 1 + end + 1)
        } else {
            let end = after_trim
                .find(|ch: char| ch.is_whitespace() || ch == '>' || ch == '/')
                .unwrap_or(after_trim.len());
            (after_trim[..end].to_string(), leading + end)
        };
        let _value = xml_unescape(&value);
        cursor += equal + 1 + consumed_from_after;
    }

    let mut children = Vec::new();
    let mut text = String::new();
    loop {
        let rest = &input[*position..];
        if rest.is_empty() {
            return Err(GbError::Xml(format!("元素 <{name}> 未闭合")));
        }
        if let Some(after) = rest.strip_prefix("</") {
            let end = after
                .find('>')
                .ok_or_else(|| GbError::Xml("闭合标签未结束".into()))?;
            let close_name = after[..end].trim();
            if local_name(close_name) != local_name(&name) {
                return Err(GbError::Xml(format!(
                    "闭合标签 </{close_name}> 与 <{name}> 不匹配"
                )));
            }
            *position += 2 + end + 1;
            break;
        }
        if let Some(after) = rest.strip_prefix("<!--") {
            let end = after
                .find("-->")
                .ok_or_else(|| GbError::Xml("XML 注释未闭合".into()))?;
            *position += 4 + end + 3;
            continue;
        }
        if let Some(after) = rest.strip_prefix("<![CDATA[") {
            let end = after
                .find("]]>")
                .ok_or_else(|| GbError::Xml("CDATA 未闭合".into()))?;
            text.push_str(&after[..end]);
            *position += 9 + end + 3;
            continue;
        }
        if let Some(after) = rest.strip_prefix("<?") {
            let end = after
                .find("?>")
                .ok_or_else(|| GbError::Xml("处理指令未闭合".into()))?;
            *position += 2 + end + 2;
            continue;
        }
        if rest.starts_with('<') {
            children.push(parse_element(input, position)?);
            continue;
        }
        let end = rest.find('<').unwrap_or(rest.len());
        text.push_str(&rest[..end]);
        *position += end;
    }

    Ok(XmlNode {
        name,
        children,
        text,
    })
}

/// XML 文本转义。
pub fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// XML 文本反转义（含十进制/十六进制字符引用）。
pub fn xml_unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('&') {
        out.push_str(&rest[..position]);
        let after = &rest[position..];
        let Some(end) = after.find(';') else {
            out.push('&');
            rest = &rest[position + 1..];
            continue;
        };
        let entity = &after[1..end];
        let replacement = match entity {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(ch) = replacement {
            out.push(ch);
            rest = &after[end + 1..];
        } else {
            out.push('&');
            rest = &rest[position + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// MANSCDP 文本通常声明 GB2312/GBK；这里只保证"不因编码失败而整体解析失败"。
fn decode_body(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

// ── MANSCDP 数据类型 ───────────────────────────────────────────────────────

/// MANSCDP 消息分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManscdpMessage {
    CatalogQuery(CatalogQuery),
    CatalogResponse(CatalogResponse),
    DeviceInfo(DeviceInfoResponse),
    Keepalive(Keepalive),
    Unknown { cmd_type: String },
}

/// Catalog 查询（`<Query><CmdType>Catalog</CmdType>...`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogQuery {
    pub device_id: String,
    pub sn: u32,
}

impl CatalogQuery {
    pub fn to_xml(&self) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<Query>\r\n<CmdType>Catalog</CmdType>\r\n<SN>{}</SN>\r\n<DeviceID>{}</DeviceID>\r\n</Query>",
            self.sn,
            xml_escape(&self.device_id)
        )
    }

    fn from_node(node: &XmlNode) -> Self {
        Self {
            device_id: node.child_text("DeviceID").unwrap_or_default(),
            sn: parse_u32(node.child_text("SN")),
        }
    }
}

/// Catalog 条目（设备/通道）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogItem {
    pub device_id: String,
    pub name: String,
    pub manufacturer: String,
    pub model: String,
    pub owner: String,
    pub civil_code: String,
    pub address: String,
    pub parental: u32,
    pub parent_id: String,
    pub safety_way: u32,
    pub register_way: u32,
    pub secrecy: u32,
    pub status: String,
}

impl CatalogItem {
    fn from_node(node: &XmlNode) -> Self {
        Self {
            device_id: node.child_text("DeviceID").unwrap_or_default(),
            name: node.child_text("Name").unwrap_or_default(),
            manufacturer: node.child_text("Manufacturer").unwrap_or_default(),
            model: node.child_text("Model").unwrap_or_default(),
            owner: node.child_text("Owner").unwrap_or_default(),
            civil_code: node.child_text("CivilCode").unwrap_or_default(),
            address: node.child_text("Address").unwrap_or_default(),
            parental: parse_u32(node.child_text("Parental")),
            parent_id: node.child_text("ParentID").unwrap_or_default(),
            safety_way: parse_u32(node.child_text("SafetyWay")),
            register_way: parse_u32(node.child_text("RegisterWay")),
            secrecy: parse_u32(node.child_text("Secrecy")),
            status: node.child_text("Status").unwrap_or_default(),
        }
    }

    fn to_xml(&self) -> String {
        format!(
            "<Item><DeviceID>{}</DeviceID><Name>{}</Name><Manufacturer>{}</Manufacturer><Model>{}</Model><Owner>{}</Owner><CivilCode>{}</CivilCode><Address>{}</Address><Parental>{}</Parental><ParentID>{}</ParentID><SafetyWay>{}</SafetyWay><RegisterWay>{}</RegisterWay><Secrecy>{}</Secrecy><Status>{}</Status></Item>",
            xml_escape(&self.device_id),
            xml_escape(&self.name),
            xml_escape(&self.manufacturer),
            xml_escape(&self.model),
            xml_escape(&self.owner),
            xml_escape(&self.civil_code),
            xml_escape(&self.address),
            self.parental,
            xml_escape(&self.parent_id),
            self.safety_way,
            self.register_way,
            self.secrecy,
            xml_escape(&self.status)
        )
    }
}

/// Catalog 响应（`<Response><CmdType>Catalog</CmdType><DeviceList>...`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogResponse {
    pub device_id: String,
    pub sn: u32,
    pub items: Vec<CatalogItem>,
}

impl CatalogResponse {
    pub fn to_xml(&self) -> String {
        let mut items = String::new();
        for item in &self.items {
            items.push_str(&item.to_xml());
        }
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<Response>\r\n<CmdType>Catalog</CmdType>\r\n<SN>{}</SN>\r\n<DeviceID>{}</DeviceID>\r\n<SumNum>{}</SumNum>\r\n<DeviceList Num=\"{}\">{}</DeviceList>\r\n</Response>",
            self.sn,
            xml_escape(&self.device_id),
            self.items.len(),
            self.items.len(),
            items
        )
    }

    fn from_node(node: &XmlNode) -> Self {
        let items = node
            .child("DeviceList")
            .map(|list| {
                list.descendants("Item")
                    .into_iter()
                    .map(CatalogItem::from_node)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            device_id: node.child_text("DeviceID").unwrap_or_default(),
            sn: parse_u32(node.child_text("SN")),
            items,
        }
    }
}

/// 设备信息响应（`<Response><CmdType>DeviceInfo</CmdType>...`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfoResponse {
    pub device_id: String,
    pub sn: u32,
    pub name: String,
    pub manufacturer: String,
    pub model: String,
    pub firmware: String,
    pub channel: u32,
}

impl DeviceInfoResponse {
    pub fn to_xml(&self) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<Response>\r\n<CmdType>DeviceInfo</CmdType>\r\n<SN>{}</SN>\r\n<DeviceID>{}</DeviceID>\r\n<DeviceName>{}</DeviceName>\r\n<Manufacturer>{}</Manufacturer>\r\n<Model>{}</Model>\r\n<Firmware>{}</Firmware>\r\n<Channel>{}</Channel>\r\n</Response>",
            self.sn,
            xml_escape(&self.device_id),
            xml_escape(&self.name),
            xml_escape(&self.manufacturer),
            xml_escape(&self.model),
            xml_escape(&self.firmware),
            self.channel
        )
    }

    fn from_node(node: &XmlNode) -> Self {
        Self {
            device_id: node.child_text("DeviceID").unwrap_or_default(),
            sn: parse_u32(node.child_text("SN")),
            name: node.child_text("DeviceName").unwrap_or_default(),
            manufacturer: node.child_text("Manufacturer").unwrap_or_default(),
            model: node.child_text("Model").unwrap_or_default(),
            firmware: node.child_text("Firmware").unwrap_or_default(),
            channel: parse_u32(node.child_text("Channel")),
        }
    }
}

/// 心跳（`<Notify><CmdType>Keepalive</CmdType>...`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keepalive {
    pub device_id: String,
    pub sn: u32,
    pub status: String,
    pub time: Option<String>,
}

impl Keepalive {
    pub fn to_xml(&self) -> String {
        let time = self
            .time
            .as_ref()
            .map(|value| format!("<Time>{}</Time>", xml_escape(value)))
            .unwrap_or_default();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<Notify>\r\n<CmdType>Keepalive</CmdType>\r\n<SN>{}</SN>\r\n<DeviceID>{}</DeviceID>\r\n<Status>{}</Status>\r\n{}</Notify>",
            self.sn,
            xml_escape(&self.device_id),
            xml_escape(&self.status),
            time
        )
    }

    fn from_node(node: &XmlNode) -> Self {
        Self {
            device_id: node.child_text("DeviceID").unwrap_or_default(),
            sn: parse_u32(node.child_text("SN")),
            status: node.child_text("Status").unwrap_or_default(),
            time: node.child_text("Time"),
        }
    }
}

/// 解析 MANSCDP 消息体（按根节点与 CmdType 分类）。
pub fn parse_manscdp(body: &[u8]) -> Result<ManscdpMessage, GbError> {
    let text = decode_body(body);
    let root = parse_xml(&text)?;
    let cmd_type = root
        .child_text("CmdType")
        .ok_or_else(|| GbError::Xml("MANSCDP 缺少 CmdType".into()))?;
    match cmd_type.trim() {
        "Catalog" if root.local_name().eq_ignore_ascii_case("Query") => {
            Ok(ManscdpMessage::CatalogQuery(CatalogQuery::from_node(&root)))
        }
        "Catalog" => Ok(ManscdpMessage::CatalogResponse(CatalogResponse::from_node(
            &root,
        ))),
        "DeviceInfo" => Ok(ManscdpMessage::DeviceInfo(DeviceInfoResponse::from_node(
            &root,
        ))),
        "Keepalive" => Ok(ManscdpMessage::Keepalive(Keepalive::from_node(&root))),
        other => Ok(ManscdpMessage::Unknown {
            cmd_type: other.to_string(),
        }),
    }
}

fn parse_u32(value: Option<String>) -> u32 {
    value
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

// ── 配置与设备 ID ──────────────────────────────────────────────────────────

/// GB28181 运行时配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GbConfig {
    /// 本端 SIP ID（20 位国标编码）。
    pub local_sip_id: String,
    /// 本端域（通常为 10 位中心编码）。
    pub local_domain: String,
    pub local_ip: String,
    pub local_port: u16,
    /// SIP 注册口令（摘要认证用）。
    pub password: String,
    /// 级联上级平台 ID；`None` 表示不级联。
    pub platform_id: Option<String>,
    /// 目录刷新周期（秒），供后续调度器使用。
    pub catalog_refresh_secs: u64,
}

impl GbConfig {
    /// 由配置生成本端 SIP 身份。
    pub fn account(&self) -> SipAccount {
        SipAccount::new(
            self.local_sip_id.clone(),
            self.local_domain.clone(),
            self.local_ip.clone(),
            self.local_port,
        )
    }
}

/// 20 位国标设备 ID 校验（全部为 ASCII 数字）。
pub fn is_valid_device_id(id: &str) -> bool {
    id.len() == 20 && id.bytes().all(|byte| byte.is_ascii_digit())
}

/// 设备 ID 的域部分（前 10 位）；非法 ID 返回 `None`。
pub fn device_domain(id: &str) -> Option<&str> {
    if is_valid_device_id(id) {
        id.get(..10)
    } else {
        None
    }
}

fn domain_key(value: &str) -> String {
    value.trim().chars().take(10).collect()
}

// ── 设备注册与目录 ─────────────────────────────────────────────────────────

/// 已注册设备。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceEntry {
    pub device_id: String,
    pub domain: String,
    pub contact: Option<String>,
    pub online: bool,
    pub expires_secs: u32,
    pub registered_at_ms: u64,
    pub last_seen_ms: u64,
    pub catalog: Vec<CatalogItem>,
}

struct RegisterRequest {
    device_id: String,
    domain: String,
    expires_secs: u32,
    contact: Option<String>,
}

/// 设备注册表：校验 REGISTER、维护在线状态、合并目录。
#[derive(Debug)]
pub struct DeviceRegistry {
    config: GbConfig,
    devices: BTreeMap<String, DeviceEntry>,
    challenges: BTreeMap<String, String>,
}

impl DeviceRegistry {
    pub fn new(config: GbConfig) -> Self {
        Self {
            config,
            devices: BTreeMap::new(),
            challenges: BTreeMap::new(),
        }
    }

    pub fn config(&self) -> &GbConfig {
        &self.config
    }

    /// 处理 REGISTER：返回可直接回给设备的 SIP 响应（401/200/403/400）。
    pub fn handle_register(
        &mut self,
        message: &SipMessage,
        now_ms: u64,
    ) -> Result<SipMessage, GbError> {
        if message.method() != SipMethod::Register {
            return build_response(message, 400, "Bad Request", &[]);
        }
        let request = match parse_register_request(message) {
            Ok(request) => request,
            Err(GbError::InvalidDeviceId(_)) => {
                return build_response(message, 403, "Forbidden", &[])
            }
            Err(err) => return Err(err),
        };

        let local_domain = domain_key(&self.config.local_domain);
        let from_domain = domain_key(&request.domain);
        let id_domain = domain_key(&request.device_id);
        if from_domain != local_domain && id_domain != local_domain {
            return build_response(message, 403, "Forbidden", &[]);
        }

        if self.verify_register_auth(message, &request).is_err() {
            let nonce = new_nonce();
            self.challenges
                .insert(request.device_id.clone(), nonce.clone());
            let mut response = build_response(message, 401, "Unauthorized", &[])?;
            response.set_header(
                "WWW-Authenticate",
                format!(
                    "Digest realm=\"{}\", nonce=\"{nonce}\", algorithm=MD5",
                    self.config.local_domain
                ),
            );
            return Ok(response);
        }
        self.challenges.remove(&request.device_id);

        let mut response = build_response(message, 200, "OK", &[])?;
        if request.expires_secs == 0 {
            if let Some(entry) = self.devices.get_mut(&request.device_id) {
                entry.online = false;
            }
            response.set_header("Expires", "0");
            return Ok(response);
        }

        let entry = self
            .devices
            .entry(request.device_id.clone())
            .or_insert_with(|| DeviceEntry {
                device_id: request.device_id.clone(),
                domain: domain_key(&request.domain),
                contact: None,
                online: false,
                expires_secs: request.expires_secs,
                registered_at_ms: now_ms,
                last_seen_ms: now_ms,
                catalog: Vec::new(),
            });
        entry.domain = domain_key(&request.domain);
        entry.contact = request.contact.clone();
        entry.online = true;
        entry.expires_secs = request.expires_secs;
        entry.registered_at_ms = now_ms;
        entry.last_seen_ms = now_ms;

        response.set_header("Expires", request.expires_secs.to_string());
        if let Some(contact) = request.contact {
            response.set_header("Contact", contact);
        }
        Ok(response)
    }

    /// 处理 MANSCDP MESSAGE：Keepalive 刷新在线状态，Catalog 查询返回合并目录。
    pub fn handle_message(
        &mut self,
        message: &SipMessage,
        now_ms: u64,
    ) -> Result<SipMessage, GbError> {
        if message.method() != SipMethod::Message {
            return build_response(message, 405, "Method Not Allowed", &[]);
        }
        match parse_manscdp(&message.body)? {
            ManscdpMessage::Keepalive(keepalive) => {
                if self
                    .on_keepalive(&keepalive.device_id, &keepalive.status, now_ms)
                    .is_err()
                {
                    return build_response(message, 404, "Not Found", &[]);
                }
                build_response(message, 200, "OK", &[])
            }
            ManscdpMessage::CatalogQuery(query) => {
                let response = CatalogResponse {
                    device_id: query.device_id,
                    sn: query.sn,
                    items: self.catalog(),
                };
                let body = response.to_xml();
                let mut sip = build_response(message, 200, "OK", body.as_bytes())?;
                sip.set_header("Content-Type", MANSCDP_CONTENT_TYPE);
                Ok(sip)
            }
            _ => build_response(message, 200, "OK", &[]),
        }
    }

    /// 刷新设备心跳时间；未注册设备返回 [`GbError::NotRegistered`]。
    pub fn on_keepalive(
        &mut self,
        device_id: &str,
        status: &str,
        now_ms: u64,
    ) -> Result<(), GbError> {
        if !is_valid_device_id(device_id) {
            return Err(GbError::InvalidDeviceId(device_id.to_string()));
        }
        let entry = self
            .devices
            .get_mut(device_id)
            .ok_or_else(|| GbError::NotRegistered(device_id.to_string()))?;
        entry.last_seen_ms = now_ms;
        entry.online = status.is_empty() || status.eq_ignore_ascii_case("OK");
        Ok(())
    }

    /// 把超过 `timeout_ms` 未心跳的在线设备标为离线，返回本次下线的设备 ID。
    pub fn sweep(&mut self, now_ms: u64, timeout_ms: u64) -> Vec<String> {
        let mut offline = Vec::new();
        for entry in self.devices.values_mut() {
            if entry.online && now_ms.saturating_sub(entry.last_seen_ms) > timeout_ms {
                entry.online = false;
                offline.push(entry.device_id.clone());
            }
        }
        offline
    }

    /// 写入某设备上报的目录。
    pub fn update_catalog(
        &mut self,
        device_id: &str,
        items: Vec<CatalogItem>,
        now_ms: u64,
    ) -> Result<(), GbError> {
        let entry = self
            .devices
            .get_mut(device_id)
            .ok_or_else(|| GbError::NotRegistered(device_id.to_string()))?;
        entry.catalog = items;
        entry.last_seen_ms = now_ms;
        Ok(())
    }

    /// 合并所有设备上报的目录（按通道 ID 去重，后者覆盖前者）。
    pub fn catalog(&self) -> Vec<CatalogItem> {
        let mut merged: BTreeMap<&str, &CatalogItem> = BTreeMap::new();
        for entry in self.devices.values() {
            for item in &entry.catalog {
                merged.insert(item.device_id.as_str(), item);
            }
        }
        merged.into_values().cloned().collect()
    }

    pub fn device(&self, device_id: &str) -> Option<&DeviceEntry> {
        self.devices.get(device_id)
    }

    pub fn devices(&self) -> impl Iterator<Item = &DeviceEntry> {
        self.devices.values()
    }

    pub fn online_count(&self) -> usize {
        self.devices.values().filter(|entry| entry.online).count()
    }

    fn verify_register_auth(
        &self,
        message: &SipMessage,
        request: &RegisterRequest,
    ) -> Result<(), GbError> {
        let raw = message
            .header("Authorization")
            .ok_or_else(|| GbError::Unauthorized("缺少 Authorization".into()))?;
        let params = parse_auth_params(raw);
        let username = params
            .get("username")
            .ok_or_else(|| GbError::Unauthorized("Authorization 缺少 username".into()))?;
        if !username.eq_ignore_ascii_case(&request.device_id) {
            return Err(GbError::Unauthorized(format!(
                "username 与设备 ID 不一致: {username}"
            )));
        }
        let realm = params
            .get("realm")
            .map(String::as_str)
            .unwrap_or(self.config.local_domain.as_str());
        let nonce = params
            .get("nonce")
            .ok_or_else(|| GbError::Unauthorized("Authorization 缺少 nonce".into()))?;
        if let Some(expected) = self.challenges.get(&request.device_id) {
            if nonce != expected {
                return Err(GbError::Unauthorized("nonce 已失效".into()));
            }
        }
        let uri = params
            .get("uri")
            .ok_or_else(|| GbError::Unauthorized("Authorization 缺少 uri".into()))?;
        let response = params
            .get("response")
            .ok_or_else(|| GbError::Unauthorized("Authorization 缺少 response".into()))?;
        let algorithm = params.get("algorithm").map(String::as_str).unwrap_or("MD5");
        let credentials = DigestCredentials {
            method: "REGISTER",
            username,
            realm,
            nonce,
            uri,
            password: &self.config.password,
            algorithm,
            qop: params.get("qop").map(String::as_str),
            nc: params.get("nc").map(String::as_str),
            cnonce: params.get("cnonce").map(String::as_str),
        };
        let expected = digest_response(&credentials)?;
        if !expected.eq_ignore_ascii_case(response) {
            return Err(GbError::Unauthorized("摘要校验失败".into()));
        }
        Ok(())
    }
}

fn parse_register_request(message: &SipMessage) -> Result<RegisterRequest, GbError> {
    let from = message
        .header("From")
        .ok_or_else(|| GbError::MissingHeader("From".into()))?;
    let (device_id, domain) = uri_parts(from)
        .ok_or_else(|| GbError::InvalidDeviceId(format!("From 不是合法 SIP URI: {from}")))?;
    if !is_valid_device_id(&device_id) {
        return Err(GbError::InvalidDeviceId(device_id));
    }
    let expires_secs = message
        .header("Expires")
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_EXPIRES_SECS);
    Ok(RegisterRequest {
        device_id,
        domain,
        expires_secs,
        contact: message.header("Contact").map(str::to_string),
    })
}

/// 从 `From`/`To` 头里取 `(user, host)`。
fn uri_parts(value: &str) -> Option<(String, String)> {
    let trimmed = value.trim();
    let uri = if let Some(start) = trimmed.find('<') {
        trimmed[start + 1..].split('>').next()?
    } else {
        trimmed.split(';').next()?
    };
    let uri = strip_prefix_ci(uri, "sip:").unwrap_or(uri);
    let (user, host) = uri.split_once('@')?;
    Some((user.to_string(), host.to_string()))
}

// ── INVITE 会话状态机 ──────────────────────────────────────────────────────

/// INVITE 会话状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteState {
    Idle,
    Calling,
    Trying,
    WaitingAck,
    Established,
    Terminated,
}

impl InviteState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Calling => "Calling",
            Self::Trying => "Trying",
            Self::WaitingAck => "WaitingAck",
            Self::Established => "Established",
            Self::Terminated => "Terminated",
        }
    }
}

/// INVITE → 100 Trying → 200 OK → ACK → BYE 的状态机骨架。
///
/// 只描述 SIP 信令状态，不包含 RTP/PS 收流与解包。
#[derive(Debug, Clone)]
pub struct SessionState {
    call_id: String,
    state: InviteState,
}

impl SessionState {
    pub fn new(call_id: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            state: InviteState::Idle,
        }
    }

    pub fn state(&self) -> InviteState {
        self.state
    }

    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// 发出 INVITE。
    pub fn on_invite(&mut self) -> Result<(), GbError> {
        self.transition(InviteState::Calling, "INVITE", &[InviteState::Idle])
    }

    /// 收到临时/最终响应。1xx 进入 Trying，200 进入等待 ACK，3xx+ 直接终止。
    pub fn on_response(&mut self, status: u16) -> Result<(), GbError> {
        match status {
            100 => self.transition(
                InviteState::Trying,
                "100 Trying",
                &[InviteState::Calling, InviteState::Trying],
            ),
            180..=199 => self.transition(
                InviteState::Trying,
                "1xx Ringing",
                &[InviteState::Calling, InviteState::Trying],
            ),
            200 => self.transition(
                InviteState::WaitingAck,
                "200 OK",
                &[InviteState::Calling, InviteState::Trying],
            ),
            300..=699 => self.transition(
                InviteState::Terminated,
                "3xx-6xx",
                &[
                    InviteState::Calling,
                    InviteState::Trying,
                    InviteState::WaitingAck,
                ],
            ),
            _ => Err(GbError::InvalidTransition {
                from: self.state,
                event: "未知状态码",
            }),
        }
    }

    /// 发出 ACK（携带会话建立确认）。
    pub fn on_ack(&mut self) -> Result<(), GbError> {
        self.transition(InviteState::Established, "ACK", &[InviteState::WaitingAck])
    }

    /// 收到/发出 BYE。
    pub fn on_bye(&mut self) -> Result<(), GbError> {
        self.transition(InviteState::Terminated, "BYE", &[InviteState::Established])
    }

    fn transition(
        &mut self,
        to: InviteState,
        event: &'static str,
        allowed: &[InviteState],
    ) -> Result<(), GbError> {
        if allowed.contains(&self.state) {
            self.state = to;
            Ok(())
        } else {
            Err(GbError::InvalidTransition {
                from: self.state,
                event,
            })
        }
    }
}

/// 生成 GB28181 点播 SDP（只协商参数，不建立 RTP 通道）。
pub fn sdp_play(local_ip: &str, local_port: u16, ssrc: &str) -> String {
    format!(
        "v=0\r\n\
         o={ssrc} 0 0 IN IP4 {local_ip}\r\n\
         s=Play\r\n\
         c=IN IP4 {local_ip}\r\n\
         t=0 0\r\n\
         m=video {local_port} RTP/AVP 96 98 97\r\n\
         a=recvonly\r\n\
         a=rtpmap:96 PS/90000\r\n\
         a=rtpmap:98 H264/90000\r\n\
         a=rtpmap:97 MPEG4/90000\r\n\
         y={ssrc}\r\n\
         f=\r\n"
    )
}

// ── 级联客户端骨架 ─────────────────────────────────────────────────────────

/// 级联上级平台地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CascadePlatform {
    pub sip_id: String,
    pub domain: String,
    pub ip: String,
    pub port: u16,
}

/// 向下级→上级注册的客户端骨架。
///
/// 传输层不在此处实现：调用方拿到 [`SipMessage`] 后自行通过 UDP/TCP 发送，
/// 再把响应交回 [`CascadeClient::handle_challenge`] / [`CascadeClient::handle_register_response`]。
#[derive(Debug)]
pub struct CascadeClient {
    config: GbConfig,
    platform: CascadePlatform,
    call_id: String,
    cseq: u32,
    registered: bool,
    last_register_ms: Option<u64>,
    keepalive_sn: u32,
}

impl CascadeClient {
    pub fn new(mut config: GbConfig, mut platform: CascadePlatform) -> Result<Self, GbError> {
        if config.platform_id.is_none() {
            return Err(GbError::NoPlatform);
        }
        if !is_valid_device_id(&platform.sip_id) {
            return Err(GbError::InvalidDeviceId(platform.sip_id));
        }
        if platform.domain.is_empty() {
            platform.domain = domain_key(&platform.sip_id);
        }
        let call_id = format!(
            "{}@{}:{}",
            config.local_sip_id, config.local_ip, config.local_port
        );
        config.platform_id = Some(platform.sip_id.clone());
        Ok(Self {
            config,
            platform,
            call_id,
            cseq: 1,
            registered: false,
            last_register_ms: None,
            keepalive_sn: 0,
        })
    }

    /// 构造（未认证的）REGISTER，Expires 显式携带。
    pub fn register_request(&self, expires_secs: u32) -> SipMessage {
        SipMessage::register(
            &self.config.account(),
            &self.request_uri(),
            &self.call_id,
            self.cseq,
            expires_secs,
        )
    }

    /// 处理 401/407：解析 `WWW-Authenticate` 并以摘要重发 REGISTER。
    pub fn handle_challenge(&mut self, response: &SipMessage) -> Result<SipMessage, GbError> {
        match response.status_code() {
            Some(401) | Some(407) => {}
            Some(other) => {
                return Err(GbError::Unauthorized(format!(
                    "期望 401/407 挑战，实际 {other}"
                )))
            }
            None => return Err(GbError::MalformedHeader("不是 SIP 响应".into())),
        }
        let challenge = response
            .header("WWW-Authenticate")
            .or_else(|| response.header("Proxy-Authenticate"))
            .ok_or_else(|| GbError::MissingHeader("WWW-Authenticate".into()))?;
        let uri = self.request_uri();
        self.cseq = self.cseq.wrapping_add(1);
        let mut request = SipMessage::register(
            &self.config.account(),
            &uri,
            &self.call_id,
            self.cseq,
            DEFAULT_EXPIRES_SECS,
        );
        let authorization = digest_authorization(
            "REGISTER",
            &uri,
            &self.config.local_sip_id,
            &self.config.password,
            challenge,
        )?;
        request.set_header("Authorization", authorization);
        Ok(request)
    }

    /// 处理 REGISTER 的最终响应；200 视为注册成功。
    pub fn handle_register_response(
        &mut self,
        response: &SipMessage,
        now_ms: u64,
    ) -> Result<(), GbError> {
        match response.status_code() {
            Some(200) => {
                self.registered = true;
                self.last_register_ms = Some(now_ms);
                Ok(())
            }
            Some(401) | Some(407) => Err(GbError::Unauthorized(
                "上级平台要求摘要认证，请先调用 handle_challenge".into(),
            )),
            Some(code) => Err(GbError::Unauthorized(format!("上级平台拒绝注册：{code}"))),
            None => Err(GbError::MalformedHeader("不是 SIP 响应".into())),
        }
    }

    pub fn is_registered(&self) -> bool {
        self.registered
    }

    pub fn last_register_ms(&self) -> Option<u64> {
        self.last_register_ms
    }

    /// 生成一条 Keepalive MESSAGE（未注册时返回 [`GbError::NotRegistered`]）。
    pub fn keepalive_message(&mut self) -> Result<SipMessage, GbError> {
        if !self.registered {
            return Err(GbError::NotRegistered(self.config.local_sip_id.clone()));
        }
        self.cseq = self.cseq.wrapping_add(1);
        self.keepalive_sn = self.keepalive_sn.wrapping_add(1);
        Ok(self.keepalive_with_sn(self.keepalive_sn))
    }

    /// 应答上级的 Catalog 查询，返回本域设备目录。
    pub fn catalog_response(
        &self,
        request: &SipMessage,
        devices: &[CatalogItem],
    ) -> Result<SipMessage, GbError> {
        let query = match parse_manscdp(&request.body)? {
            ManscdpMessage::CatalogQuery(query) => query,
            _ => return Err(GbError::Xml("期望 Catalog 查询".into())),
        };
        let body = CatalogResponse {
            device_id: query.device_id,
            sn: query.sn,
            items: devices.to_vec(),
        }
        .to_xml();
        let mut response = build_response(request, 200, "OK", body.as_bytes())?;
        response.set_header("Content-Type", MANSCDP_CONTENT_TYPE);
        Ok(response)
    }

    /// Keepalive 定时骨架：每 `interval` 生成一条消息交给 `send`。
    ///
    /// 传输层由调用方提供；未注册或发送失败时返回错误并终止循环。
    pub async fn keepalive_loop<F>(
        &mut self,
        interval: Duration,
        mut send: F,
    ) -> Result<(), GbError>
    where
        F: FnMut(SipMessage) -> Result<(), GbError>,
    {
        if !self.registered {
            return Err(GbError::NotRegistered(self.config.local_sip_id.clone()));
        }
        let mut ticker = tokio::time::interval(interval);
        loop {
            ticker.tick().await;
            let message = self.keepalive_message()?;
            send(message)?;
        }
    }

    fn request_uri(&self) -> String {
        format!("sip:{}", self.platform.domain)
    }

    fn keepalive_with_sn(&self, sn: u32) -> SipMessage {
        let keepalive = Keepalive {
            device_id: self.config.local_sip_id.clone(),
            sn,
            status: "OK".to_string(),
            time: Some(chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()),
        };
        let body = keepalive.to_xml();
        let target = format!("sip:{}@{}", self.platform.sip_id, self.platform.domain);
        SipMessage::message(
            &self.config.account(),
            &target,
            &self.call_id,
            self.cseq,
            body.as_bytes(),
        )
    }
}

// ── UDP SIP 服务 ───────────────────────────────────────────────────────────

/// 单个 SIP 报文上限。
///
/// GB28181 的设备→平台信令只有 REGISTER / Keepalive / Catalog 查询等小报文，
/// 8KB 已远高于实际需求；设为远低于 UDP 单播上限（IPv4 约 65KB）便于对超长包
/// 做确定性的拒绝，且不会被内核在 recv 前静默截断。
const MAX_SIP_PACKET: usize = 8 * 1024;

/// 接收缓冲区：留足余量，保证超限报文能被完整收下再判定，而不是依赖内核截断。
const RECV_BUFFER: usize = 64 * 1024;

/// 无报文时轮询 shutdown 标志的间隔。
const SHUTDOWN_POLL: Duration = Duration::from_millis(200);

/// 发送一条 SIP 消息到 `addr`，返回写入字节数。
pub async fn send_sip(
    socket: &UdpSocket,
    addr: SocketAddr,
    message: &SipMessage,
) -> io::Result<usize> {
    socket.send_to(&message.to_bytes(), addr).await
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// 由原始报文尽力恢复一条错误响应（解析失败时用）。
///
/// 只在能从报文里凑出 `Call-ID` 与 `CSeq` 时返回，否则丢弃——缺这两个头部
/// 设备无法把响应关联回原请求，回包只会制造噪声。
fn best_effort_response(raw: &[u8], status: u16, reason: &str) -> Option<SipMessage> {
    let text = String::from_utf8_lossy(raw);
    let text: &str = &text;
    let head = text.split("\r\n\r\n").next().unwrap_or(text);
    let head = head.split("\n\n").next().unwrap_or(head);

    let (mut via, mut from, mut to, mut call_id, mut cseq) = (None, None, None, None, None);
    for line in head.split('\n') {
        let line = line.trim_end_matches('\r');
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim().to_string();
        if value.is_empty() {
            continue;
        }
        if name.eq_ignore_ascii_case("Via") && via.is_none() {
            via = Some(value);
        } else if name.eq_ignore_ascii_case("From") && from.is_none() {
            from = Some(value);
        } else if name.eq_ignore_ascii_case("To") && to.is_none() {
            to = Some(value);
        } else if name.eq_ignore_ascii_case("Call-ID") && call_id.is_none() {
            call_id = Some(value);
        } else if name.eq_ignore_ascii_case("CSeq") && cseq.is_none() {
            cseq = Some(value);
        }
    }

    let call_id = call_id?;
    let cseq = cseq?;
    let mut response = SipMessage::new(format!("SIP/2.0 {status} {reason}"));
    if let Some(via) = via {
        response.set_header("Via", via);
    }
    if let Some(from) = from {
        response.set_header("From", from);
    }
    if let Some(to) = to {
        if has_tag(&to) {
            response.set_header("To", to);
        } else {
            response.set_header("To", format!("{to};tag={}", stable_tag(&call_id, "to")));
        }
    }
    response.set_header("Call-ID", call_id);
    response.set_header("CSeq", cseq);
    Some(response)
}

fn error_response(message: &SipMessage, status: u16, reason: &str) -> Vec<SipMessage> {
    match build_response(message, status, reason, &[]) {
        Ok(response) => vec![response],
        Err(err) => {
            tracing::warn!("[GB28181] 构造 {status} 响应失败: {err}");
            Vec::new()
        }
    }
}

/// INVITE 应答：100 Trying + 200 OK（SDP 占位），并把会话交给状态机跟踪。
fn invite_responses(
    message: &SipMessage,
    config: &GbConfig,
    sessions: &mut BTreeMap<String, SessionState>,
) -> Vec<SipMessage> {
    let call_id = message.call_id().unwrap_or_default().to_string();
    let mut session = SessionState::new(call_id.clone());
    if session.on_invite().is_err() {
        return error_response(message, 500, "Server Internal Error");
    }

    let mut responses = Vec::new();
    if let Ok(trying) = build_response(message, 100, "Trying", &[]) {
        responses.push(trying);
    }
    if session.on_response(200).is_ok() {
        // SDP 只是占位：本模块不解 RTP/PS，真正收流由调用方按 SDP 交给 MediaMTX/FFmpeg。
        let ssrc = stable_tag(&call_id, "ssrc");
        let sdp = sdp_play(&config.local_ip, config.local_port, &ssrc);
        match build_response(message, 200, "OK", sdp.as_bytes()) {
            Ok(mut ok) => {
                ok.set_header("Content-Type", SDP_CONTENT_TYPE);
                ok.set_header("Contact", config.account().contact());
                responses.push(ok);
            }
            Err(err) => tracing::warn!("[GB28181] 构造 INVITE 200 OK 失败: {err}"),
        }
    }
    sessions.insert(call_id, session);
    responses
}

/// 把一条已解析的 SIP 请求分派到对应处理逻辑，返回需要回给设备的响应列表。
fn route_message(
    message: &SipMessage,
    registry: &Arc<Mutex<DeviceRegistry>>,
    config: &GbConfig,
    sessions: &mut BTreeMap<String, SessionState>,
    now_ms: u64,
) -> Vec<SipMessage> {
    match message.method() {
        SipMethod::Register => match registry.lock().handle_register(message, now_ms) {
            Ok(response) => vec![response],
            Err(err) => {
                tracing::warn!("[GB28181] REGISTER 处理失败: {err}");
                error_response(message, 400, "Bad Request")
            }
        },
        SipMethod::Message => match registry.lock().handle_message(message, now_ms) {
            Ok(response) => vec![response],
            Err(err) => {
                tracing::warn!("[GB28181] MESSAGE 处理失败: {err}");
                error_response(message, 400, "Bad Request")
            }
        },
        SipMethod::Invite => invite_responses(message, config, sessions),
        SipMethod::Ack => {
            // ACK 不产生响应；仅推进状态机。
            if let Some(call_id) = message.call_id() {
                if let Some(session) = sessions.get_mut(call_id) {
                    let _ = session.on_ack();
                }
            }
            Vec::new()
        }
        SipMethod::Bye => {
            if let Some(call_id) = message.call_id().map(str::to_string) {
                if let Some(mut session) = sessions.remove(&call_id) {
                    let _ = session.on_bye();
                }
            }
            error_response(message, 200, "OK")
        }
        SipMethod::Options => error_response(message, 200, "OK"),
        SipMethod::Unknown => error_response(message, 405, "Method Not Allowed"),
    }
}

/// UDP SIP 服务：持有监听 socket 与共享注册表，循环处理收到的信令。
pub struct SipServer {
    socket: UdpSocket,
    registry: Arc<Mutex<DeviceRegistry>>,
    config: GbConfig,
    shutdown: Arc<AtomicBool>,
}

impl SipServer {
    /// 绑定 UDP 地址。用 `127.0.0.1:0` 可让内核分配端口，再经 [`Self::local_addr`] 取回。
    pub async fn bind(
        bind: SocketAddr,
        registry: Arc<Mutex<DeviceRegistry>>,
        config: GbConfig,
        shutdown: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let socket = UdpSocket::bind(bind).await?;
        Ok(Self {
            socket,
            registry,
            config,
            shutdown,
        })
    }

    /// 实际监听地址（`bind` 传端口 0 时用于回读）。
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// 运行接收循环，直到 `shutdown` 置位。
    ///
    /// 分派策略：
    /// - REGISTER → 共享注册表做 401 挑战 / 200 / 403；
    /// - MESSAGE → Keepalive 刷新、Catalog 查询回 XML；
    /// - INVITE → 100 Trying + 200 OK；ACK/BYE 推进会话状态机；
    /// - OPTIONS → 200；未知方法 → 405；
    /// - 解析失败 → 能凑出 Call-ID/CSeq 时回 400，否则丢弃；
    /// - 超长包 → 丢弃并记日志。
    ///
    /// 未知设备发来的非 REGISTER 不做源地址前置拦截：交给注册表按消息内容判定
    /// （例如未注册设备的 Keepalive 回 404），避免引入易被伪造的地址白名单。
    pub async fn run(self) -> io::Result<()> {
        let Self {
            socket,
            registry,
            config,
            shutdown,
        } = self;
        let local = socket.local_addr()?;
        tracing::info!("[GB28181] SIP UDP 服务已启动: {local}");

        let mut sessions: BTreeMap<String, SessionState> = BTreeMap::new();
        let mut buffer = vec![0u8; RECV_BUFFER];

        loop {
            if shutdown.load(Ordering::Relaxed) {
                tracing::info!("[GB28181] SIP UDP 服务收到停止信号，退出循环");
                break;
            }
            let (len, source) = match timeout(SHUTDOWN_POLL, socket.recv_from(&mut buffer)).await {
                Err(_elapsed) => continue,
                Ok(Err(err)) => {
                    tracing::warn!("[GB28181] UDP 接收失败: {err}");
                    continue;
                }
                Ok(Ok(pair)) => pair,
            };

            if len > MAX_SIP_PACKET {
                tracing::warn!(
                    "[GB28181] 丢弃超长 SIP 报文 {len} 字节（上限 {MAX_SIP_PACKET}），来源 {source}"
                );
                continue;
            }

            let raw = &buffer[..len];
            let message = match parse_sip(raw) {
                Ok(message) => message,
                Err(err) => {
                    tracing::warn!("[GB28181] SIP 解析失败（来源 {source}）: {err}");
                    if let Some(response) = best_effort_response(raw, 400, "Bad Request") {
                        if let Err(err) = send_sip(&socket, source, &response).await {
                            tracing::warn!("[GB28181] 回复 400 失败（发往 {source}）: {err}");
                        }
                    }
                    continue;
                }
            };

            for response in route_message(&message, &registry, &config, &mut sessions, now_ms()) {
                if let Err(err) = send_sip(&socket, source, &response).await {
                    tracing::warn!("[GB28181] 发送 SIP 响应失败（发往 {source}）: {err}");
                }
            }
        }
        Ok(())
    }
}

/// 便捷入口：绑定并运行直到 `shutdown` 置位。
///
/// 需要回读监听端口（测试用 `127.0.0.1:0`）时改用 [`SipServer::bind`] + [`SipServer::run`]。
pub async fn serve_udp(
    bind: SocketAddr,
    registry: Arc<Mutex<DeviceRegistry>>,
    config: GbConfig,
    shutdown: Arc<AtomicBool>,
) -> io::Result<()> {
    SipServer::bind(bind, registry, config, shutdown)
        .await?
        .run()
        .await
}

/// 从环境变量装配的运行时配置。
///
/// 必需：`GB28181_SIP_ID`。可选：`GB28181_DOMAIN`（缺省取 SIP ID 前 10 位）、
/// `GB28181_BIND`（缺省 `0.0.0.0:5060`）、`GB28181_PASSWORD`（缺省空）、
/// `GB28181_TCP`（仅保留兼容，本版本固定 UDP）。
#[derive(Debug, Clone)]
pub struct GbServiceConfig {
    pub bind: SocketAddr,
    pub config: GbConfig,
    /// `GB28181_TCP` 是否显式打开；TCP 传输尚未实现，仅用于启动告警。
    pub tcp: bool,
}

impl GbServiceConfig {
    /// 从环境变量读取；未配置 `GB28181_SIP_ID` 时返回 `None`（调用方据此不启动服务）。
    pub fn from_env() -> Option<Self> {
        let sip_id = std::env::var("GB28181_SIP_ID").ok()?;
        let sip_id = sip_id.trim();
        if sip_id.is_empty() {
            return None;
        }

        let domain = std::env::var("GB28181_DOMAIN")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| domain_key(sip_id));

        let password = std::env::var("GB28181_PASSWORD").unwrap_or_default();

        let bind = std::env::var("GB28181_BIND")
            .ok()
            .and_then(|value| value.trim().parse::<SocketAddr>().ok())
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 5060)));

        // 未显式指定本地 IP 时按绑定地址推断；0.0.0.0 只能作为占位（设备会忽略).
        let local_ip = match bind.ip() {
            std::net::IpAddr::V4(v4) if v4.is_unspecified() => "0.0.0.0".to_string(),
            ip => ip.to_string(),
        };

        let tcp = std::env::var("GB28181_TCP")
            .ok()
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);

        Some(Self {
            bind,
            config: GbConfig {
                local_sip_id: sip_id.to_string(),
                local_domain: domain,
                local_ip,
                local_port: bind.port(),
                password,
                platform_id: None,
                catalog_refresh_secs: 3600,
            },
            tcp,
        })
    }
}

/// 已启动服务的句柄：可读监听地址、共享注册表，并可请求停止或等待退出。
pub struct GbServiceHandle {
    pub local_addr: SocketAddr,
    pub registry: Arc<Mutex<DeviceRegistry>>,
    shutdown: Arc<AtomicBool>,
    join: tokio::task::JoinHandle<io::Result<()>>,
}

impl GbServiceHandle {
    /// 请求服务循环退出（下一次 shutdown 轮询生效）。
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    /// 等待服务循环结束。
    pub async fn wait(self) -> io::Result<()> {
        self.join.await.map_err(io::Error::other)?
    }

    /// 直接中止后台任务。
    pub fn abort(&self) {
        self.join.abort();
    }
}

/// 在当前 tokio 运行时中启动 UDP SIP 服务，返回句柄。
///
/// 这是唯一自动启动入口；任务生命周期接线（何时随引擎启动/停止）由调用方负责，
/// 本模块不在 fg-app 内自动拉起。绑定失败会作为 `Err` 返回，由调用方明确记录。
pub async fn spawn(cfg: GbServiceConfig) -> io::Result<GbServiceHandle> {
    if cfg.tcp {
        tracing::warn!("[GB28181] GB28181_TCP 已设置，但 TCP 传输尚未实现，按 UDP 启动");
    }
    let registry = Arc::new(Mutex::new(DeviceRegistry::new(cfg.config.clone())));
    let shutdown = Arc::new(AtomicBool::new(false));
    let server = SipServer::bind(
        cfg.bind,
        registry.clone(),
        cfg.config.clone(),
        shutdown.clone(),
    )
    .await?;
    let local_addr = server.local_addr()?;
    let join = tokio::spawn(server.run());
    Ok(GbServiceHandle {
        local_addr,
        registry,
        shutdown,
        join,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn test_config() -> GbConfig {
        GbConfig {
            local_sip_id: "34020000002000000001".into(),
            local_domain: "3402000000".into(),
            local_ip: "192.168.1.10".into(),
            local_port: 5060,
            password: "12345678".into(),
            platform_id: None,
            catalog_refresh_secs: 3600,
        }
    }

    fn catalog_item(device_id: &str, name: &str) -> CatalogItem {
        CatalogItem {
            device_id: device_id.into(),
            name: name.into(),
            status: "ON".into(),
            ..CatalogItem::default()
        }
    }

    fn register_device(
        registry: &mut DeviceRegistry,
        cfg: &GbConfig,
        device_id: &str,
        now_ms: u64,
    ) {
        let account = SipAccount::new(device_id, cfg.local_domain.clone(), "10.0.0.20", 5060);
        let uri = format!("sip:{}", cfg.local_domain);
        let call_id = format!("reg-{device_id}");
        let request = SipMessage::register(&account, &uri, &call_id, 1, 3600);
        let challenge = registry
            .handle_register(&request, now_ms)
            .expect("注册挑战响应");
        assert_eq!(challenge.status_code(), Some(401));
        let challenge_header = challenge
            .header("WWW-Authenticate")
            .expect("WWW-Authenticate")
            .to_string();
        let authorization = digest_authorization(
            "REGISTER",
            &uri,
            device_id,
            &cfg.password,
            &challenge_header,
        )
        .expect("摘要");
        let mut authenticated = request;
        authenticated.set_header("Authorization", authorization);
        let ok = registry
            .handle_register(&authenticated, now_ms)
            .expect("注册响应");
        assert_eq!(ok.status_code(), Some(200));
    }

    // ── SIP ────────────────────────────────────────────────────────────────

    #[test]
    fn parse_register_roundtrip() {
        let cfg = test_config();
        let account = cfg.account();
        let message = SipMessage::register(&account, "sip:3402000000", "call-100", 7, 3600);
        let raw = message.to_bytes();
        let parsed = parse_sip(&raw).expect("解析 REGISTER");
        assert_eq!(parsed.method(), SipMethod::Register);
        assert_eq!(parsed.call_id(), Some("call-100"));
        assert_eq!(parsed.header("cseq"), Some("7 REGISTER"));
        assert_eq!(parsed.header("expires"), Some("3600"));
        assert_eq!(parsed.header("max-forwards"), Some("70"));
        assert!(parsed.header("via").unwrap().starts_with("SIP/2.0/UDP"));
        assert!(parsed
            .header("contact")
            .unwrap()
            .contains("@192.168.1.10:5060"));
        assert!(parsed.body.is_empty());
    }

    #[test]
    fn parse_message_folding_and_utf8_body() {
        let body = "<Notify><CmdType>Keepalive</CmdType><DeviceID>34020000001320000001</DeviceID><Status>OK</Status><Name>火焰监测</Name></Notify>";
        let raw = format!(
            "MESSAGE sip:x@y SIP/2.0\r\nVia: SIP/2.0/UDP 10.0.0.1:5060\r\nX-Folded: part1\r\n part2\r\nCall-ID: msg-1\r\nCSeq: 2 MESSAGE\r\nFrom: <sip:a@b>;tag=1\r\nTo: <sip:c@d>\r\nContent-Type: Application/MANSCDP+xml\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let parsed = parse_sip(raw.as_bytes()).expect("解析 MESSAGE");
        assert_eq!(parsed.method(), SipMethod::Message);
        assert_eq!(parsed.header("x-folded"), Some("part1 part2"));
        assert_eq!(
            parsed.header("content-type"),
            Some("Application/MANSCDP+xml")
        );
        assert_eq!(parsed.body, body.as_bytes());
    }

    #[test]
    fn parse_invite_with_sdp() {
        let cfg = test_config();
        let account = cfg.account();
        let sdp = sdp_play("192.168.1.10", 30000, "0000000001");
        let message = SipMessage::invite(
            &account,
            "sip:34020000001320000001@3402000000",
            "call-invite",
            3,
            &sdp,
        );
        let parsed = parse_sip(&message.to_bytes()).expect("解析 INVITE");
        assert_eq!(parsed.method(), SipMethod::Invite);
        assert_eq!(parsed.header("Content-Type"), Some(SDP_CONTENT_TYPE));
        let body = String::from_utf8_lossy(&parsed.body);
        assert!(body.contains("m=video 30000 RTP/AVP 96"));
        assert!(body.contains("a=rtpmap:96 PS/90000"));
        assert!(body.contains("y=0000000001"));
    }

    #[test]
    fn build_response_copies_headers_and_adds_to_tag() {
        let cfg = test_config();
        let account = cfg.account();
        let invite = SipMessage::invite(
            &account,
            "sip:34020000001320000001@3402000000",
            "call-resp",
            5,
            "v=0\r\n",
        );
        let response = build_response(&invite, 200, "OK", b"v=0\r\n").expect("响应");
        assert_eq!(response.status_code(), Some(200));
        assert_eq!(response.header("CSeq"), Some("5 INVITE"));
        assert_eq!(response.header("Call-ID"), Some("call-resp"));
        assert!(response.header("To").unwrap().contains(";tag="));
        assert!(response.header("From").is_some());
        assert!(response.header("Via").is_some());
        let parsed = parse_sip(&response.to_bytes()).expect("解析响应");
        assert_eq!(parsed.body, b"v=0\r\n");
    }

    #[test]
    fn reject_missing_content_length() {
        let raw = b"REGISTER sip:x SIP/2.0\r\nVia: SIP/2.0/UDP 1.1.1.1:5060\r\nFrom: <sip:a@b>;tag=1\r\nTo: <sip:a@b>\r\nCall-ID: c\r\nCSeq: 1 REGISTER\r\n\r\n";
        assert_eq!(
            parse_sip(raw),
            Err(GbError::MissingHeader("Content-Length".into()))
        );
    }

    #[test]
    fn reject_missing_cseq() {
        let raw = b"REGISTER sip:x SIP/2.0\r\nVia: SIP/2.0/UDP 1.1.1.1:5060\r\nFrom: <sip:a@b>;tag=1\r\nTo: <sip:a@b>\r\nCall-ID: c\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(parse_sip(raw), Err(GbError::MissingHeader("CSeq".into())));
    }

    #[test]
    fn reject_invalid_start_line() {
        let raw = b"REGISTER sip:x\r\nVia: SIP/2.0/UDP 1.1.1.1:5060\r\nFrom: <sip:a@b>;tag=1\r\nTo: <sip:a@b>\r\nCall-ID: c\r\nCSeq: 1 REGISTER\r\nContent-Length: 0\r\n\r\n";
        assert!(matches!(parse_sip(raw), Err(GbError::InvalidStartLine(_))));
    }

    #[test]
    fn reject_content_length_mismatch() {
        let raw = b"MESSAGE sip:x SIP/2.0\r\nVia: SIP/2.0/UDP 1.1.1.1:5060\r\nFrom: <sip:a@b>;tag=1\r\nTo: <sip:a@b>\r\nCall-ID: c\r\nCSeq: 1 MESSAGE\r\nContent-Length: 10\r\n\r\nabc";
        assert!(matches!(
            parse_sip(raw),
            Err(GbError::InvalidContentLength(_))
        ));
    }

    #[test]
    fn unknown_method_is_preserved_as_unknown() {
        let raw = b"SUBSCRIBE sip:x SIP/2.0\r\nVia: SIP/2.0/UDP 1.1.1.1:5060\r\nFrom: <sip:a@b>;tag=1\r\nTo: <sip:a@b>\r\nCall-ID: c\r\nCSeq: 1 SUBSCRIBE\r\nContent-Length: 0\r\n\r\n";
        let parsed = parse_sip(raw).expect("解析扩展方法");
        assert_eq!(parsed.method(), SipMethod::Unknown);
        assert_eq!(parsed.method_name(), Some("SUBSCRIBE"));
    }

    #[test]
    fn ack_and_bye_roundtrip() {
        let cfg = test_config();
        let account = cfg.account();
        let target = "sip:34020000001320000001@3402000000";
        let ack = SipMessage::ack(&account, target, "dialog-1", 6, Some("abc123"));
        let parsed = parse_sip(&ack.to_bytes()).expect("解析 ACK");
        assert_eq!(parsed.method(), SipMethod::Ack);
        assert!(parsed.header("To").unwrap().ends_with(";tag=abc123"));

        let bye = SipMessage::bye(&account, target, "dialog-1", 7, Some("abc123"));
        let parsed = parse_sip(&bye.to_bytes()).expect("解析 BYE");
        assert_eq!(parsed.method(), SipMethod::Bye);
        assert_eq!(parsed.header("CSeq"), Some("7 BYE"));
    }

    // ── XML / MANSCDP ──────────────────────────────────────────────────────

    #[test]
    fn catalog_query_roundtrip() {
        let query = CatalogQuery {
            device_id: "34020000001320000001".into(),
            sn: 42,
        };
        let parsed = parse_manscdp(query.to_xml().as_bytes()).expect("解析 Catalog 查询");
        assert_eq!(parsed, ManscdpMessage::CatalogQuery(query));
    }

    #[test]
    fn catalog_response_roundtrip_and_escape() {
        let item = CatalogItem {
            device_id: "34020000001320000001".into(),
            name: "A&B <C> \"D\" 'E'".into(),
            manufacturer: "Hik".into(),
            model: "DS-2CD".into(),
            owner: "owner".into(),
            civil_code: "110000".into(),
            address: "1 号院".into(),
            parental: 0,
            parent_id: "34020000002000000001".into(),
            safety_way: 0,
            register_way: 1,
            secrecy: 0,
            status: "ON".into(),
        };
        let response = CatalogResponse {
            device_id: "34020000002000000001".into(),
            sn: 7,
            items: vec![item.clone()],
        };
        let xml = response.to_xml();
        assert!(!xml.contains("<C>"));
        assert!(xml.contains("&amp;"));
        let parsed = parse_manscdp(xml.as_bytes()).expect("解析 Catalog 响应");
        match parsed {
            ManscdpMessage::CatalogResponse(parsed) => {
                assert_eq!(parsed.device_id, response.device_id);
                assert_eq!(parsed.sn, 7);
                assert_eq!(parsed.items, vec![item]);
            }
            other => panic!("期望 Catalog 响应，实际 {other:?}"),
        }
    }

    #[test]
    fn device_info_roundtrip() {
        let info = DeviceInfoResponse {
            device_id: "34020000001320000001".into(),
            sn: 1,
            name: "前门摄像机".into(),
            manufacturer: "Hikvision".into(),
            model: "DS-2CD7".into(),
            firmware: "V5.7".into(),
            channel: 1,
        };
        let parsed = parse_manscdp(info.to_xml().as_bytes()).expect("解析 DeviceInfo");
        assert_eq!(parsed, ManscdpMessage::DeviceInfo(info));
    }

    #[test]
    fn keepalive_roundtrip() {
        let keepalive = Keepalive {
            device_id: "34020000001320000001".into(),
            sn: 9,
            status: "OK".into(),
            time: Some("2026-12-07T10:00:00".into()),
        };
        let parsed = parse_manscdp(keepalive.to_xml().as_bytes()).expect("解析 Keepalive");
        assert_eq!(parsed, ManscdpMessage::Keepalive(keepalive));
    }

    #[test]
    fn xml_escape_and_unescape_entities() {
        let raw = "<a href=\"x\">&'中文'&#65;&#x42;</a>";
        let escaped = xml_escape(raw);
        assert!(!escaped.contains('<'));
        assert_eq!(xml_unescape(&escaped), raw);
        assert_eq!(xml_unescape("&lt;x&gt;"), "<x>");
        assert_eq!(xml_unescape("&#x4E2D;"), "中");
    }

    #[test]
    fn malformed_xml_is_rejected() {
        assert!(matches!(
            parse_manscdp(b"<Response><CmdType>Catalog</CmdType>"),
            Err(GbError::Xml(_))
        ));
        assert!(matches!(parse_manscdp(b"not xml"), Err(GbError::Xml(_))));
        assert!(matches!(
            parse_manscdp(b"<Response><SN>1</SN></Response>"),
            Err(GbError::Xml(_))
        ));
    }

    // ── 设备注册 ───────────────────────────────────────────────────────────

    #[test]
    fn device_id_validation() {
        assert!(is_valid_device_id("34020000001320000001"));
        assert_eq!(device_domain("34020000001320000001"), Some("3402000000"));
        assert!(!is_valid_device_id("3402000000132000000"));
        assert!(!is_valid_device_id("3402000000132000000a"));
        assert_eq!(device_domain("bad"), None);
    }

    #[test]
    fn register_requires_digest_then_accepts() {
        let cfg = test_config();
        let mut registry = DeviceRegistry::new(cfg.clone());
        let device_id = "34020000001320000001";
        let account = SipAccount::new(device_id, "3402000000", "10.0.0.9", 5060);
        let request = SipMessage::register(&account, "sip:3402000000", "dev-call-1", 1, 3600);

        let challenge = registry.handle_register(&request, 1_000).expect("挑战");
        assert_eq!(challenge.status_code(), Some(401));
        assert!(challenge
            .header("WWW-Authenticate")
            .unwrap()
            .contains("nonce"));
        assert!(registry.device(device_id).is_none());

        let challenge_header = challenge.header("WWW-Authenticate").unwrap().to_string();
        let authorization = digest_authorization(
            "REGISTER",
            "sip:3402000000",
            device_id,
            &cfg.password,
            &challenge_header,
        )
        .expect("摘要");
        let mut authenticated = request;
        authenticated.set_header("Authorization", authorization);
        let ok = registry
            .handle_register(&authenticated, 2_000)
            .expect("注册响应");
        assert_eq!(ok.status_code(), Some(200));
        assert_eq!(ok.header("Expires"), Some("3600"));
        let entry = registry.device(device_id).expect("设备已注册");
        assert!(entry.online);
        assert_eq!(entry.last_seen_ms, 2_000);
        assert_eq!(registry.online_count(), 1);
    }

    #[test]
    fn register_wrong_password_is_rejected() {
        let cfg = test_config();
        let mut registry = DeviceRegistry::new(cfg);
        let device_id = "34020000001320000001";
        let account = SipAccount::new(device_id, "3402000000", "10.0.0.9", 5060);
        let request = SipMessage::register(&account, "sip:3402000000", "dev-call-2", 1, 3600);
        let challenge = registry.handle_register(&request, 1_000).expect("挑战");
        let header = challenge.header("WWW-Authenticate").unwrap().to_string();
        let authorization = digest_authorization(
            "REGISTER",
            "sip:3402000000",
            device_id,
            "wrong-pass",
            &header,
        )
        .expect("摘要");
        let mut authenticated = request;
        authenticated.set_header("Authorization", authorization);
        let rejected = registry
            .handle_register(&authenticated, 2_000)
            .expect("响应");
        assert_eq!(rejected.status_code(), Some(401));
        assert!(registry.device(device_id).is_none());
    }

    #[test]
    fn register_domain_mismatch_is_forbidden() {
        let cfg = test_config();
        let mut registry = DeviceRegistry::new(cfg);
        let account = SipAccount::new("34020100001320000001", "3402010000", "10.0.0.9", 5060);
        let request = SipMessage::register(&account, "sip:3402010000", "dev-call-3", 1, 3600);
        let response = registry.handle_register(&request, 1_000).expect("响应");
        assert_eq!(response.status_code(), Some(403));
    }

    #[test]
    fn keepalive_refreshes_then_timeout_goes_offline() {
        let cfg = test_config();
        let mut registry = DeviceRegistry::new(cfg.clone());
        let device_id = "34020000001320000001";
        register_device(&mut registry, &cfg, device_id, 1_000);

        assert!(registry.on_keepalive(device_id, "OK", 30_000).is_ok());
        assert!(registry.device(device_id).unwrap().online);
        assert_eq!(registry.device(device_id).unwrap().last_seen_ms, 30_000);

        let offline = registry.sweep(30_001 + 60_000, 60_000);
        assert_eq!(offline, vec![device_id.to_string()]);
        assert!(!registry.device(device_id).unwrap().online);
    }

    #[test]
    fn keepalive_for_unknown_device_is_not_registered() {
        let mut registry = DeviceRegistry::new(test_config());
        assert_eq!(
            registry.on_keepalive("34020000001320000009", "OK", 1_000),
            Err(GbError::NotRegistered("34020000001320000009".to_string()))
        );
    }

    #[test]
    fn catalog_merges_reported_lists() {
        let cfg = test_config();
        let mut registry = DeviceRegistry::new(cfg.clone());
        let device_a = "34020000001320000001";
        let device_b = "34020000001320000002";
        register_device(&mut registry, &cfg, device_a, 1_000);
        register_device(&mut registry, &cfg, device_b, 1_000);

        registry
            .update_catalog(
                device_a,
                vec![catalog_item("34020000001320000101", "通道一")],
                2_000,
            )
            .expect("写入目录");
        registry
            .update_catalog(
                device_b,
                vec![catalog_item("34020000001320000102", "通道二")],
                2_000,
            )
            .expect("写入目录");

        let catalog = registry.catalog();
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog[0].device_id, "34020000001320000101");
        assert_eq!(catalog[1].device_id, "34020000001320000102");
    }

    #[test]
    fn registry_answers_catalog_query_message() {
        let cfg = test_config();
        let mut registry = DeviceRegistry::new(cfg.clone());
        let device_id = "34020000001320000001";
        register_device(&mut registry, &cfg, device_id, 1_000);
        registry
            .update_catalog(
                device_id,
                vec![catalog_item("34020000001320000101", "通道一")],
                1_000,
            )
            .expect("写入目录");

        let query = CatalogQuery {
            device_id: cfg.local_sip_id.clone(),
            sn: 3,
        };
        let account = SipAccount::new(device_id, "3402000000", "10.0.0.20", 5060);
        let message = SipMessage::message(
            &account,
            "sip:34020000002000000001@3402000000",
            "msg-catalog",
            4,
            query.to_xml().as_bytes(),
        );
        let response = registry.handle_message(&message, 2_000).expect("应答");
        assert_eq!(response.status_code(), Some(200));
        match parse_manscdp(&response.body).expect("解析响应") {
            ManscdpMessage::CatalogResponse(response) => {
                assert_eq!(response.sn, 3);
                assert_eq!(response.items.len(), 1);
            }
            other => panic!("期望 Catalog 响应，实际 {other:?}"),
        }
    }

    // ── 会话状态机 ─────────────────────────────────────────────────────────

    #[test]
    fn session_happy_path() {
        let mut session = SessionState::new("call-1");
        assert_eq!(session.state(), InviteState::Idle);
        session.on_invite().expect("INVITE");
        assert_eq!(session.state(), InviteState::Calling);
        session.on_response(100).expect("100 Trying");
        assert_eq!(session.state(), InviteState::Trying);
        session.on_response(200).expect("200 OK");
        assert_eq!(session.state(), InviteState::WaitingAck);
        session.on_ack().expect("ACK");
        assert_eq!(session.state(), InviteState::Established);
        session.on_bye().expect("BYE");
        assert_eq!(session.state(), InviteState::Terminated);
        assert_eq!(session.call_id(), "call-1");
    }

    #[test]
    fn session_rejects_invalid_transitions() {
        let mut session = SessionState::new("call-2");
        assert!(matches!(
            session.on_ack(),
            Err(GbError::InvalidTransition { .. })
        ));
        session.on_invite().expect("INVITE");
        session.on_response(100).expect("100 Trying");
        session.on_response(200).expect("200 OK");
        session.on_ack().expect("ACK");
        assert!(matches!(
            session.on_ack(),
            Err(GbError::InvalidTransition { .. })
        ));
        session.on_bye().expect("BYE");
        assert!(matches!(
            session.on_bye(),
            Err(GbError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn session_failure_response_terminates() {
        let mut session = SessionState::new("call-3");
        session.on_invite().expect("INVITE");
        session.on_response(486).expect("486 Busy");
        assert_eq!(session.state(), InviteState::Terminated);
    }

    // ── 级联 ───────────────────────────────────────────────────────────────

    fn cascade_client() -> (GbConfig, CascadeClient) {
        let mut config = test_config();
        config.platform_id = Some("34020000002000000009".into());
        let platform = CascadePlatform {
            sip_id: "34020000002000000009".into(),
            domain: "3402000000".into(),
            ip: "10.1.1.1".into(),
            port: 5060,
        };
        let client = CascadeClient::new(config.clone(), platform).expect("级联客户端");
        (config, client)
    }

    #[test]
    fn cascade_register_request_carries_expires_and_identity() {
        let (config, client) = cascade_client();
        let request = client.register_request(3600);
        assert_eq!(request.method(), SipMethod::Register);
        assert_eq!(request.start_line, "REGISTER sip:3402000000 SIP/2.0");
        assert_eq!(request.header("Expires"), Some("3600"));
        assert!(request
            .header("From")
            .unwrap()
            .contains(&config.local_sip_id));
        assert!(request
            .header("Contact")
            .unwrap()
            .contains("192.168.1.10:5060"));
    }

    #[test]
    fn cascade_handles_401_challenge_with_digest() {
        let (config, mut client) = cascade_client();
        let request = client.register_request(3600);
        let mut challenge = build_response(&request, 401, "Unauthorized", &[]).expect("挑战");
        challenge.set_header(
            "WWW-Authenticate",
            "Digest realm=\"3402000000\", nonce=\"abcdef0123456789\", algorithm=MD5",
        );

        let authenticated = client.handle_challenge(&challenge).expect("摘要重试");
        assert_eq!(authenticated.method(), SipMethod::Register);
        assert_eq!(authenticated.header("CSeq"), Some("2 REGISTER"));
        let authorization = authenticated
            .header("Authorization")
            .expect("Authorization");
        assert!(authorization.starts_with("Digest "));
        assert!(authorization.contains(&format!("username=\"{}\"", config.local_sip_id)));
        assert!(authorization.contains("response=\""));
        assert!(!client.is_registered());

        let ok = build_response(&authenticated, 200, "OK", &[]).expect("200");
        client
            .handle_register_response(&ok, 5_000)
            .expect("注册成功");
        assert!(client.is_registered());
        assert_eq!(client.last_register_ms(), Some(5_000));
    }

    #[test]
    fn cascade_catalog_response_returns_local_devices() {
        let (_config, client) = cascade_client();
        let query = CatalogQuery {
            device_id: "34020000002000000001".into(),
            sn: 11,
        };
        let account = SipAccount::new("34020000002000000009", "3402000000", "10.1.1.1", 5060);
        let message = SipMessage::message(
            &account,
            "sip:34020000002000000001@3402000000",
            "msg-cascade",
            2,
            query.to_xml().as_bytes(),
        );
        let items = vec![catalog_item("34020000001320000101", "通道一")];
        let response = client
            .catalog_response(&message, &items)
            .expect("Catalog 应答");
        assert_eq!(response.status_code(), Some(200));
        match parse_manscdp(&response.body).expect("解析应答") {
            ManscdpMessage::CatalogResponse(response) => {
                assert_eq!(response.sn, 11);
                assert_eq!(response.items, items);
            }
            other => panic!("期望 Catalog 响应，实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn cascade_keepalive_requires_registration() {
        let (_config, mut client) = cascade_client();
        let error = client
            .keepalive_loop(Duration::from_millis(10), |_message| Ok(()))
            .await;
        assert!(matches!(error, Err(GbError::NotRegistered(_))));
    }

    #[tokio::test]
    async fn cascade_keepalive_loop_sends_messages() {
        let (_config, mut client) = cascade_client();
        let request = client.register_request(3600);
        let ok = build_response(&request, 200, "OK", &[]).expect("200");
        client.handle_register_response(&ok, 0).expect("注册成功");

        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        let _ = tokio::time::timeout(
            Duration::from_millis(80),
            client.keepalive_loop(Duration::from_millis(20), move |message| {
                assert_eq!(message.method(), SipMethod::Message);
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        )
        .await;

        assert!(count.load(Ordering::SeqCst) >= 2);
    }

    // ── MD5 ────────────────────────────────────────────────────────────────

    #[test]
    fn md5_known_vectors() {
        assert_eq!(md5_hex(""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex("The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
    }

    // ── UDP SIP 服务（本机回环）────────────────────────────────────────────

    use tokio::net::UdpSocket;

    type UdpServerFixture = (
        SocketAddr,
        Arc<parking_lot::Mutex<DeviceRegistry>>,
        Arc<AtomicBool>,
        tokio::task::JoinHandle<io::Result<()>>,
    );

    async fn start_udp_server() -> UdpServerFixture {
        let cfg = test_config();
        let registry = Arc::new(parking_lot::Mutex::new(DeviceRegistry::new(cfg.clone())));
        let shutdown = Arc::new(AtomicBool::new(false));
        let server = SipServer::bind(
            "127.0.0.1:0".parse().expect("回环地址"),
            registry.clone(),
            cfg,
            shutdown.clone(),
        )
        .await
        .expect("启动 SIP 服务");
        let addr = server.local_addr().expect("读取本地地址");
        let handle = tokio::spawn(server.run());
        (addr, registry, shutdown, handle)
    }

    async fn connected_client(addr: SocketAddr) -> UdpSocket {
        let client = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("绑定客户端 socket");
        client.connect(addr).await.expect("连接服务端");
        client
    }

    async fn recv_sip(socket: &UdpSocket) -> SipMessage {
        let mut buffer = vec![0u8; RECV_BUFFER];
        let len = timeout(Duration::from_secs(2), socket.recv(&mut buffer))
            .await
            .expect("等待 SIP 响应超时")
            .expect("接收 SIP 响应失败");
        parse_sip(&buffer[..len]).expect("解析 SIP 响应")
    }

    async fn stop_server(
        shutdown: &Arc<AtomicBool>,
        handle: tokio::task::JoinHandle<io::Result<()>>,
    ) {
        shutdown.store(true, Ordering::SeqCst);
        let outcome = timeout(Duration::from_secs(2), handle).await;
        assert!(outcome.is_ok(), "shutdown 后服务循环应退出");
    }

    async fn udp_register(client: &UdpSocket, device_id: &str, password: &str) {
        let uri = "sip:3402000000";
        let account = SipAccount::new(device_id, "3402000000", "127.0.0.1", 5060);
        let request = SipMessage::register(&account, uri, &format!("reg-{device_id}"), 1, 3600);
        client
            .send(&request.to_bytes())
            .await
            .expect("发送 REGISTER");
        let challenge = recv_sip(client).await;
        assert_eq!(
            challenge.status_code(),
            Some(401),
            "首次 REGISTER 应收到挑战"
        );
        let challenge_header = challenge
            .header("WWW-Authenticate")
            .expect("WWW-Authenticate")
            .to_string();
        let authorization =
            digest_authorization("REGISTER", uri, device_id, password, &challenge_header)
                .expect("计算摘要");
        let mut authenticated = request;
        authenticated.set_header("Authorization", authorization);
        client
            .send(&authenticated.to_bytes())
            .await
            .expect("发送带摘要 REGISTER");
        let ok = recv_sip(client).await;
        assert_eq!(ok.status_code(), Some(200), "带正确摘要的 REGISTER 应成功");
    }

    #[tokio::test]
    async fn udp_register_challenge_then_accepts() {
        let (addr, registry, shutdown, handle) = start_udp_server().await;
        let client = connected_client(addr).await;
        let device_id = "34020000001320000001";
        udp_register(&client, device_id, "12345678").await;
        assert!(registry.lock().device(device_id).is_some(), "设备应已注册");
        assert_eq!(registry.lock().online_count(), 1);
        stop_server(&shutdown, handle).await;
    }

    #[tokio::test]
    async fn udp_register_wrong_password_rejected() {
        let (addr, registry, shutdown, handle) = start_udp_server().await;
        let client = connected_client(addr).await;
        let device_id = "34020000001320000001";
        let uri = "sip:3402000000";
        let account = SipAccount::new(device_id, "3402000000", "127.0.0.1", 5060);
        let request = SipMessage::register(&account, uri, "wrong-pass-1", 1, 3600);
        client
            .send(&request.to_bytes())
            .await
            .expect("发送 REGISTER");
        let challenge = recv_sip(&client).await;
        assert_eq!(challenge.status_code(), Some(401));
        let challenge_header = challenge.header("WWW-Authenticate").unwrap().to_string();
        let authorization = digest_authorization(
            "REGISTER",
            uri,
            device_id,
            "bad-password",
            &challenge_header,
        )
        .expect("计算摘要");
        let mut authenticated = request;
        authenticated.set_header("Authorization", authorization);
        client
            .send(&authenticated.to_bytes())
            .await
            .expect("发送带摘要 REGISTER");
        let rejected = recv_sip(&client).await;
        assert!(matches!(rejected.status_code(), Some(401) | Some(403)));
        assert!(
            registry.lock().device(device_id).is_none(),
            "设备不应注册成功"
        );
        stop_server(&shutdown, handle).await;
    }

    #[tokio::test]
    async fn udp_keepalive_returns_200() {
        let (addr, _registry, shutdown, handle) = start_udp_server().await;
        let client = connected_client(addr).await;
        let device_id = "34020000001320000001";
        udp_register(&client, device_id, "12345678").await;

        let keepalive = Keepalive {
            device_id: device_id.into(),
            sn: 2,
            status: "OK".into(),
            time: Some("2026-12-08T10:00:00".into()),
        };
        let account = SipAccount::new(device_id, "3402000000", "127.0.0.1", 5060);
        let message = SipMessage::message(
            &account,
            "sip:34020000002000000001@3402000000",
            "ka-1",
            2,
            keepalive.to_xml().as_bytes(),
        );
        client
            .send(&message.to_bytes())
            .await
            .expect("发送 Keepalive");
        let response = recv_sip(&client).await;
        assert_eq!(response.status_code(), Some(200));
        stop_server(&shutdown, handle).await;
    }

    #[tokio::test]
    async fn udp_catalog_query_returns_device_xml() {
        let (addr, registry, shutdown, handle) = start_udp_server().await;
        let client = connected_client(addr).await;
        let device_id = "34020000001320000001";
        udp_register(&client, device_id, "12345678").await;
        registry
            .lock()
            .update_catalog(
                device_id,
                vec![catalog_item("34020000001320000101", "通道一")],
                0,
            )
            .expect("写入目录");

        let query = CatalogQuery {
            device_id: "34020000002000000001".into(),
            sn: 7,
        };
        let account = SipAccount::new(device_id, "3402000000", "127.0.0.1", 5060);
        let message = SipMessage::message(
            &account,
            "sip:34020000002000000001@3402000000",
            "cat-1",
            3,
            query.to_xml().as_bytes(),
        );
        client
            .send(&message.to_bytes())
            .await
            .expect("发送 Catalog 查询");
        let response = recv_sip(&client).await;
        assert_eq!(response.status_code(), Some(200));
        let body = String::from_utf8_lossy(&response.body);
        assert!(
            body.contains("<CmdType>Catalog</CmdType>"),
            "响应应含 Catalog"
        );
        assert!(body.contains("34020000001320000101"), "响应应含设备通道");
        stop_server(&shutdown, handle).await;
    }

    #[tokio::test]
    async fn udp_keepalive_unknown_device_answered() {
        let (addr, _registry, shutdown, handle) = start_udp_server().await;
        let client = connected_client(addr).await;
        let device_id = "34020000001320000009";
        let keepalive = Keepalive {
            device_id: device_id.into(),
            sn: 1,
            status: "OK".into(),
            time: None,
        };
        let account = SipAccount::new(device_id, "3402000000", "127.0.0.1", 5060);
        let message = SipMessage::message(
            &account,
            "sip:34020000002000000001@3402000000",
            "ka-unknown",
            1,
            keepalive.to_xml().as_bytes(),
        );
        client
            .send(&message.to_bytes())
            .await
            .expect("发送 Keepalive");
        let response = recv_sip(&client).await;
        // 未注册设备不刷新状态：实现回 404；任务允许 200/400 变体，这里兼容校验。
        assert!(matches!(
            response.status_code(),
            Some(200) | Some(400) | Some(404)
        ));
        stop_server(&shutdown, handle).await;
    }

    #[tokio::test]
    async fn udp_invalid_packet_returns_400() {
        let (addr, _registry, shutdown, handle) = start_udp_server().await;
        let client = connected_client(addr).await;
        let raw = b"BOGUS start line\r\nFrom: <sip:34020000001320000001@3402000000>;tag=1\r\nTo: <sip:34020000002000000001@3402000000>\r\nCall-ID: bad-1\r\nCSeq: 1 MESSAGE\r\nContent-Length: 0\r\n\r\n";
        client.send(raw).await.expect("发送非法报文");
        let response = recv_sip(&client).await;
        assert_eq!(response.status_code(), Some(400));
        stop_server(&shutdown, handle).await;
    }

    #[tokio::test]
    async fn udp_garbage_packet_dropped_server_survives() {
        let (addr, _registry, shutdown, handle) = start_udp_server().await;
        let client = connected_client(addr).await;
        client
            .send(b"not a sip message at all")
            .await
            .expect("发送垃圾报文");
        // 垃圾包无 Call-ID/CSeq，应被丢弃；随后正常 REGISTER 仍拿到 401 证明服务存活。
        let account = SipAccount::new("34020000001320000001", "3402000000", "127.0.0.1", 5060);
        let request = SipMessage::register(&account, "sip:3402000000", "after-garbage", 1, 3600);
        client
            .send(&request.to_bytes())
            .await
            .expect("发送 REGISTER");
        let response = recv_sip(&client).await;
        assert_eq!(response.status_code(), Some(401));
        stop_server(&shutdown, handle).await;
    }

    #[tokio::test]
    async fn udp_oversize_packet_dropped_without_panic() {
        let (addr, _registry, shutdown, handle) = start_udp_server().await;
        let client = connected_client(addr).await;
        let oversize = vec![b'A'; MAX_SIP_PACKET + 1024];
        client.send(&oversize).await.expect("发送超长报文");
        // 超长包被丢弃；服务不 panic，后续正常 REGISTER 仍能收到 401。
        let account = SipAccount::new("34020000001320000001", "3402000000", "127.0.0.1", 5060);
        let request = SipMessage::register(&account, "sip:3402000000", "after-oversize", 1, 3600);
        client
            .send(&request.to_bytes())
            .await
            .expect("发送 REGISTER");
        let response = recv_sip(&client).await;
        assert_eq!(response.status_code(), Some(401));
        stop_server(&shutdown, handle).await;
    }

    #[tokio::test]
    async fn udp_shutdown_stops_loop() {
        let (_addr, _registry, shutdown, handle) = start_udp_server().await;
        shutdown.store(true, Ordering::SeqCst);
        let outcome = timeout(Duration::from_secs(2), handle).await;
        assert!(outcome.is_ok(), "shutdown 后循环应退出");
        assert!(outcome.expect("已完成").is_ok(), "循环应以 Ok 结束");
    }

    #[tokio::test]
    async fn udp_invite_then_ack_bye() {
        let (addr, _registry, shutdown, handle) = start_udp_server().await;
        let client = connected_client(addr).await;
        let device_id = "34020000001320000001";
        let target = "sip:34020000002000000001@3402000000";
        let account = SipAccount::new(device_id, "3402000000", "127.0.0.1", 5060);
        let sdp = sdp_play("127.0.0.1", 30000, "0000000001");
        let invite = SipMessage::invite(&account, target, "invite-1", 1, &sdp);
        client.send(&invite.to_bytes()).await.expect("发送 INVITE");
        let trying = recv_sip(&client).await;
        assert_eq!(trying.status_code(), Some(100));
        let ok = recv_sip(&client).await;
        assert_eq!(ok.status_code(), Some(200));
        assert!(String::from_utf8_lossy(&ok.body).contains("m=video"));

        let ack = SipMessage::ack(&account, target, "invite-1", 2, Some("tag1"));
        client.send(&ack.to_bytes()).await.expect("发送 ACK");
        let bye = SipMessage::bye(&account, target, "invite-1", 3, Some("tag1"));
        client.send(&bye.to_bytes()).await.expect("发送 BYE");
        let bye_response = recv_sip(&client).await;
        assert_eq!(bye_response.status_code(), Some(200));
        stop_server(&shutdown, handle).await;
    }
}
