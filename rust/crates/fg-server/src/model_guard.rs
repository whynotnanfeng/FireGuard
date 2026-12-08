//! 模型上传校验与沙箱边界（P-A09）。
//!
//! 上传的 ONNX 属于不可信输入：可能是损坏文件、伪装成 `.onnx` 的可执行/脚本，
//! 或引用外部数据（模型把权重指向任意本地路径，加载时由运行时读取）。这里做
//! 最小但明确的准入校验，违规文件在落盘/加载前被拒绝并给出可读原因：
//!
//! - 扩展名必须是 `.onnx`，文件非空；
//! - 拒绝可执行/脚本/HTML 魔数；
//! - 大小上限由 `MODEL_MAX_BYTES` 控制（默认 2GB）；
//! - 结构化扫描（[`crate::onnx_scan`]）：外部数据引用、算子白名单、
//!   节点/子图深度/权重声明上限；字节级 `external_data` 扫描保留作兜底。
//!
//! 签名验证属于模型供应链（M1-06）：[`ModelLimits::require_attestation`]
//! 是预留开关，默认关闭；接入证书/签名校验后在这里要求模型附带可信来源证明。

use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::onnx_scan::{self, OnnxSummary, OpPolicy, ScanError, ScanLimits};

/// 默认单模型大小上限：2GB。超大文件既拖慢加载，也常是打包/伪装异常的征兆。
pub const DEFAULT_MODEL_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// ONNX TensorProto 外部数据引用的 protobuf 键名。模型文件里以 UTF-8 出现。
const EXTERNAL_DATA_MARKER: &[u8] = b"external_data";

/// 分块扫描大小；不可把 GB 级模型整体读入内存。
const SCAN_CHUNK_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelLimits {
    pub max_bytes: u64,
    /// 预留：M1-06 接入签名/来源证明后置为 true，要求模型携带可信签名。
    pub require_attestation: bool,
}

impl Default for ModelLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MODEL_MAX_BYTES,
            require_attestation: false,
        }
    }
}

impl ModelLimits {
    /// 从环境变量读取上限；非法值回退默认值而不是让进程启动失败。
    pub fn from_env() -> Self {
        let max_bytes = std::env::var("MODEL_MAX_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_MODEL_MAX_BYTES);
        Self {
            max_bytes,
            require_attestation: env_bool("MODEL_REQUIRE_ATTESTATION"),
        }
    }
}

fn env_bool(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE") | Some("yes")
    )
}

/// 模型被拒绝的原因。`message()` 面向用户，不包含底层运行时堆栈。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelReject {
    Extension(String),
    Empty,
    Executable(&'static str),
    TooLarge { size: u64, limit: u64 },
    ExternalData,
    Malformed(String),
    UnsupportedOps { ops: Vec<String>, total: usize },
    TooManyNodes { limit: usize },
    TooDeep { limit: usize },
    InitializerTooLarge { bytes: u64, limit: u64 },
    ReadFailed(String),
}

impl ModelReject {
    pub fn message(&self) -> String {
        match self {
            Self::Extension(name) => format!("仅支持 .onnx 模型文件，收到: {name}"),
            Self::Empty => "模型文件为空".to_string(),
            Self::Executable(kind) => format!("模型文件内容疑似 {kind}，已拒绝加载"),
            Self::TooLarge { size, limit } => format!(
                "模型文件过大（{:.1}MB，上限 {:.0}MB）",
                *size as f64 / 1_048_576.0,
                *limit as f64 / 1_048_576.0
            ),
            Self::ExternalData => {
                "模型引用了外部数据（external_data），可能读取任意本地文件，已拒绝".to_string()
            }
            Self::Malformed(reason) => format!("模型结构非法或已损坏：{reason}"),
            Self::UnsupportedOps { ops, total } => {
                let joined = ops.join(", ");
                if *total > ops.len() {
                    format!(
                        "模型包含未授权算子：{joined} 等共 {total} 个；请在 MODEL_OP_WHITELIST 中显式放行后再上传"
                    )
                } else {
                    format!(
                        "模型包含未授权算子：{joined}（共 {total} 个）；请在 MODEL_OP_WHITELIST 中显式放行后再上传"
                    )
                }
            }
            Self::TooManyNodes { limit } => {
                format!("模型节点数超过上限（{limit}），请精简模型后重试")
            }
            Self::TooDeep { limit } => {
                format!("模型子图嵌套超过上限（{limit} 层），已拒绝加载")
            }
            Self::InitializerTooLarge { bytes, limit } => format!(
                "模型声明的权重数据过大（{:.1}MB，上限 {:.0}MB）",
                *bytes as f64 / 1_048_576.0,
                *limit as f64 / 1_048_576.0
            ),
            Self::ReadFailed(err) => format!("模型文件读取失败: {err}"),
        }
    }
}

impl fmt::Display for ModelReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ModelReject {}

/// 只校验文件名后缀（analyze 在流式落盘前可先做一次快速预检）。
pub fn validate_model_name(name: &str) -> Result<(), ModelReject> {
    if !name.to_ascii_lowercase().ends_with(".onnx") {
        return Err(ModelReject::Extension(name.to_string()));
    }
    Ok(())
}

/// 校验内存中的模型字节；供小文件与单元测试使用。资源上限取环境变量。
pub fn validate_model_bytes(
    name: &str,
    bytes: &[u8],
    limits: &ModelLimits,
) -> Result<(), ModelReject> {
    let scan_limits = ScanLimits::from_env();
    let policy = OpPolicy::from_env();
    validate_model_bytes_with(name, bytes, limits, &scan_limits, &policy)
}

/// 校验内存中的模型字节，显式传入扫描上限与算子策略。
pub fn validate_model_bytes_with(
    name: &str,
    bytes: &[u8],
    limits: &ModelLimits,
    scan_limits: &ScanLimits,
    policy: &OpPolicy,
) -> Result<(), ModelReject> {
    validate_model_name(name)?;
    check_size(bytes.len() as u64, limits)?;
    check_magic(bytes)?;
    // 字节级兜底：即使 protobuf 解析失败，字面量 external_data 也直接拒绝。
    if contains_external_data(bytes) {
        return Err(ModelReject::ExternalData);
    }
    let summary = onnx_scan::scan_onnx_with_limits(bytes, scan_limits).map_err(map_scan_error)?;
    check_summary(&summary, policy)
}

/// 校验磁盘上的模型文件：大小/魔数 → 外部数据字节扫描 → 结构化扫描。
pub fn validate_model_file(
    path: &Path,
    name: &str,
    limits: &ModelLimits,
) -> Result<(), ModelReject> {
    let scan_limits = ScanLimits::from_env();
    let policy = OpPolicy::from_env();
    validate_model_file_with(path, name, limits, &scan_limits, &policy)
}

/// 校验磁盘上的模型文件，显式传入扫描上限与算子策略。
pub fn validate_model_file_with(
    path: &Path,
    name: &str,
    limits: &ModelLimits,
    scan_limits: &ScanLimits,
    policy: &OpPolicy,
) -> Result<(), ModelReject> {
    validate_model_name(name)?;
    let meta = std::fs::metadata(path).map_err(|err| ModelReject::ReadFailed(err.to_string()))?;
    if !meta.is_file() {
        return Err(ModelReject::ReadFailed("不是普通文件".to_string()));
    }
    check_size(meta.len(), limits)?;

    let mut file = File::open(path).map_err(|err| ModelReject::ReadFailed(err.to_string()))?;
    let mut head = [0u8; 512];
    let read = file
        .read(&mut head)
        .map_err(|err| ModelReject::ReadFailed(err.to_string()))?;
    check_magic(&head[..read])?;

    file.seek(SeekFrom::Start(0))
        .map_err(|err| ModelReject::ReadFailed(err.to_string()))?;
    scan_external_data(&mut file)?;

    // 结构化扫描是流式的，不会把 GB 级模型整体读进内存。
    file.seek(SeekFrom::Start(0))
        .map_err(|err| ModelReject::ReadFailed(err.to_string()))?;
    let reader = BufReader::new(file);
    let summary =
        onnx_scan::scan_onnx_reader(reader, meta.len(), scan_limits).map_err(map_scan_error)?;
    check_summary(&summary, policy)
}

fn map_scan_error(err: ScanError) -> ModelReject {
    match err {
        ScanError::NodeLimit { limit } => ModelReject::TooManyNodes { limit },
        ScanError::DepthLimit { limit } => ModelReject::TooDeep { limit },
        ScanError::InitializerLimit { bytes, limit } => {
            ModelReject::InitializerTooLarge { bytes, limit }
        }
        other => ModelReject::Malformed(other.message()),
    }
}

fn check_summary(summary: &OnnxSummary, policy: &OpPolicy) -> Result<(), ModelReject> {
    if summary.has_external_data {
        return Err(ModelReject::ExternalData);
    }
    let Some(violation) = policy.violation(&summary.op_types) else {
        return Ok(());
    };
    if !policy.strict() {
        tracing::warn!(
            ops = ?violation.ops,
            total = violation.total,
            "模型包含白名单外算子，MODEL_OP_STRICT=0 已放行（存在供应链风险）"
        );
        return Ok(());
    }
    Err(ModelReject::UnsupportedOps {
        ops: violation.ops,
        total: violation.total,
    })
}

fn check_size(size: u64, limits: &ModelLimits) -> Result<(), ModelReject> {
    if size == 0 {
        return Err(ModelReject::Empty);
    }
    if size > limits.max_bytes {
        return Err(ModelReject::TooLarge {
            size,
            limit: limits.max_bytes,
        });
    }
    Ok(())
}

fn check_magic(bytes: &[u8]) -> Result<(), ModelReject> {
    if bytes.is_empty() {
        return Err(ModelReject::Empty);
    }
    if bytes.starts_with(b"MZ") {
        return Err(ModelReject::Executable("Windows 可执行文件"));
    }
    if bytes.starts_with(b"\x7fELF") {
        return Err(ModelReject::Executable("ELF 可执行文件"));
    }
    if bytes.starts_with(b"#!") {
        return Err(ModelReject::Executable("脚本文件"));
    }
    // ONNX 是 protobuf 二进制；以 '<' 开头只可能是 HTML/XML 伪装。
    if bytes
        .iter()
        .copied()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|first| first == b'<')
    {
        return Err(ModelReject::Executable("HTML/XML 文本"));
    }
    Ok(())
}

fn contains_external_data(bytes: &[u8]) -> bool {
    bytes
        .windows(EXTERNAL_DATA_MARKER.len())
        .any(|window| window == EXTERNAL_DATA_MARKER)
}

/// 分块扫描，只保留 marker 长度-1 的重叠，内存占用固定。
fn scan_external_data(file: &mut File) -> Result<(), ModelReject> {
    let overlap = EXTERNAL_DATA_MARKER.len() - 1;
    let mut buffer = vec![0u8; SCAN_CHUNK_BYTES + overlap];
    let mut carry = 0usize;
    loop {
        let read = file
            .read(&mut buffer[carry..])
            .map_err(|err| ModelReject::ReadFailed(err.to_string()))?;
        if read == 0 {
            return Ok(());
        }
        let total = carry + read;
        if contains_external_data(&buffer[..total]) {
            return Err(ModelReject::ExternalData);
        }
        let keep = overlap.min(total);
        buffer.copy_within(total - keep..total, 0);
        carry = keep;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn limits(max_bytes: u64) -> ModelLimits {
        ModelLimits {
            max_bytes,
            require_attestation: false,
        }
    }

    #[test]
    fn accepts_minimal_onnx_bytes() {
        // 最小 protobuf 前缀（ir_version 字段）足以通过魔数检查。
        let bytes = [0x08, 0x07, 0x12, 0x00];
        assert!(validate_model_bytes("model.onnx", &bytes, &limits(1024)).is_ok());
    }

    #[test]
    fn rejects_wrong_extension() {
        assert_eq!(
            validate_model_bytes("model.exe", &[0x08, 0x07], &limits(1024)),
            Err(ModelReject::Extension("model.exe".to_string()))
        );
    }

    #[test]
    fn rejects_empty_file() {
        assert_eq!(
            validate_model_bytes("model.onnx", &[], &limits(1024)),
            Err(ModelReject::Empty)
        );
    }

    #[test]
    fn rejects_executable_and_script_magic() {
        for (bytes, expected) in [
            (&b"MZ\x90\x00"[..], "Windows 可执行文件"),
            (b"\x7fELF\x02\x01", "ELF 可执行文件"),
            (b"#!/bin/sh\n", "脚本文件"),
            (b"  <!DOCTYPE html>", "HTML/XML 文本"),
        ] {
            let reject = validate_model_bytes("model.onnx", bytes, &limits(1024)).unwrap_err();
            assert_eq!(reject, ModelReject::Executable(expected));
        }
    }

    #[test]
    fn rejects_oversized_model() {
        let bytes = vec![0x08; 32];
        assert_eq!(
            validate_model_bytes("model.onnx", &bytes, &limits(16)),
            Err(ModelReject::TooLarge {
                size: 32,
                limit: 16
            })
        );
    }

    #[test]
    fn rejects_external_data_reference() {
        let mut bytes = vec![0x08, 0x07, 0x0a, 0x0d];
        bytes.extend_from_slice(b"external_data");
        assert_eq!(
            validate_model_bytes("model.onnx", &bytes, &limits(1024)),
            Err(ModelReject::ExternalData)
        );
    }

    #[test]
    fn file_validation_scans_across_chunk_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.onnx");
        let mut file = File::create(&path).unwrap();
        // marker 跨越 SCAN_CHUNK_BYTES 边界，验证重叠窗口有效。
        let mut prefix = vec![0x08u8; SCAN_CHUNK_BYTES - 4];
        prefix.extend_from_slice(b"external_data");
        file.write_all(&prefix).unwrap();
        file.flush().unwrap();
        assert_eq!(
            validate_model_file(&path, "model.onnx", &limits(4 * 1024 * 1024)),
            Err(ModelReject::ExternalData)
        );
    }

    #[test]
    fn file_validation_accepts_valid_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.onnx");
        std::fs::write(&path, [0x08, 0x07, 0x12, 0x00]).unwrap();
        assert!(validate_model_file(&path, "model.onnx", &limits(1024)).is_ok());
    }

    #[test]
    fn file_validation_rejects_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.onnx");
        assert!(matches!(
            validate_model_file(&path, "missing.onnx", &limits(1024)),
            Err(ModelReject::ReadFailed(_))
        ));
    }
}
