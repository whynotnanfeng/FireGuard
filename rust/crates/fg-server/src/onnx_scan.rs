//! 最小 ONNX protobuf 扫描器（P-A09 模型上传校验的算子/资源准入）。
//!
//! 上传的 ONNX 是不可信输入。这里不引入完整 protobuf/onnx 依赖，而是手写 wire 级解析，
//! 只提取安全准入需要的字段：
//!
//! - `ModelProto.graph`（field 7）下的全部 `NodeProto.op_type`（field 4）；
//! - 递归进入 `NodeProto.attribute`（field 5）里的子图（`AttributeProto.g`=6 /
//!   `graphs`=10、11），因此 If/Loop 之类控制流的子图算子同样会被收集；
//! - `GraphProto.initializer`（field 5）中 `TensorProto` 的声明字节数（dims 乘积 × 数据类型字节数，
//!   外部数据只标记不展开）；
//! - `TensorProto.data_location`（field 14）== EXTERNAL 或 `external_data`（field 13）存在；
//! - `ir_version`（field 1）与 `producer_name`（field 2，仅用于展示/日志）。
//!
//! 安全边界：所有 varint 最多 10 字节、length-delimited 必须落在父消息边界内、
//! 未知字段按 wire type 跳过、递归深度有上限，任何畸形输入返回 `ScanError` 而不是 panic。

use std::collections::{BTreeMap, HashSet};
use std::io::{Cursor, Read};

/// 默认节点数上限：十万级已远超常见检测模型（YOLO 系列通常 <1000 节点）。
pub const DEFAULT_MAX_NODES: usize = 100_000;

/// 默认子图嵌套上限：正常模型嵌套个位数，超过说明可能是构造出来的深度炸弹。
pub const DEFAULT_MAX_DEPTH: usize = 32;

/// 默认权重声明上限：2GB，与 `MODEL_MAX_BYTES` 默认值一致。
pub const DEFAULT_MAX_INITIALIZER_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// 深度硬上限，避免环境变量被设成天文数字后递归爆栈。
const MAX_DEPTH_HARD_LIMIT: usize = 256;

/// op_type / producer_name 只用于识别与展示，读取长度封顶。
const MAX_OP_TYPE_BYTES: u64 = 128;
const MAX_PRODUCER_BYTES: u64 = 256;

/// 默认算子白名单：覆盖主流检测模型（YOLO/SSD/Faster R-CNN 等）的导出算子。
///
/// 控制流算子（`If` / `Loop` / `Scan`）以及序列算子刻意不在名单内：它们能表达任意
/// 计算图，对上传校验来说没有必要放行。存量模型确实需要时可经 `MODEL_OP_WHITELIST` 追加。
pub const DEFAULT_OPS: &[&str] = &[
    // 卷积与归一化
    "Conv",
    "ConvTranspose",
    "BatchNormalization",
    "InstanceNormalization",
    "LayerNormalization",
    "GroupNormalization",
    "Relu",
    "LeakyRelu",
    "PRelu",
    "Elu",
    "Selu",
    "Celu",
    "Gelu",
    "Sigmoid",
    "HardSigmoid",
    "Softplus",
    "Softsign",
    "Tanh",
    "Swish",
    "HardSwish",
    "Mish",
    // 池化与重采样
    "MaxPool",
    "AveragePool",
    "GlobalAveragePool",
    "GlobalMaxPool",
    "Resize",
    "Upsample",
    "SpaceToDepth",
    "DepthToSpace",
    // 检测头与量化（INT8 模型）
    "RoiAlign",
    "QuantizeLinear",
    "DequantizeLinear",
    "DynamicQuantizeLinear",
    "QLinearConv",
    "QLinearMatMul",
    "ConvInteger",
    "MatMulInteger",
    // 张量形状与索引
    "Concat",
    "Split",
    "Slice",
    "StridedSlice",
    "Gather",
    "GatherElements",
    "GatherND",
    "ScatterND",
    "GridSample",
    "Shape",
    "Unsqueeze",
    "Squeeze",
    "Cast",
    "CastLike",
    "Constant",
    "ConstantOfShape",
    "Expand",
    "Tile",
    "Pad",
    "Transpose",
    "Reshape",
    "Flatten",
    "Range",
    // 矩阵与逐元素
    "MatMul",
    "Gemm",
    "Einsum",
    "Add",
    "Sub",
    "Mul",
    "Div",
    "Mod",
    "Pow",
    "Sqrt",
    "Reciprocal",
    "Exp",
    "Log",
    "Clip",
    "Min",
    "Max",
    "Sum",
    "Mean",
    "Abs",
    "Neg",
    "Sign",
    "Floor",
    "Ceil",
    "Round",
    // 概率与归约
    "Softmax",
    "LogSoftmax",
    "ReduceMax",
    "ReduceMin",
    "ReduceMean",
    "ReduceSum",
    "ReduceProd",
    "ReduceL2",
    "ArgMax",
    "ArgMin",
    "TopK",
    "NonMaxSuppression",
    "NonZero",
    // 比较与逻辑
    "Where",
    "Greater",
    "GreaterOrEqual",
    "Less",
    "LessOrEqual",
    "Equal",
    "Not",
    "And",
    "Or",
    "Xor",
    "Erf",
    "Cos",
    "Sin",
    // 其他常见占位/直通算子
    "Identity",
    "Dropout",
];

/// 扫描器错误。全部为结构性问题或资源超限，`message()` 面向用户，不含堆栈。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanError {
    /// 数据在字段中途结束（文件截断或长度声明大于实际内容）。
    Truncated { offset: u64 },
    /// varint 超过 10 字节或第 10 字节溢出。
    InvalidVarint { offset: u64 },
    /// length-delimited 字段声明的长度越过父消息边界。
    LengthOverflow { offset: u64, len: u64 },
    /// protobuf 中已废弃/不支持的 wire type（group 等）。
    UnsupportedWireType { offset: u64, wire: u8 },
    /// 底层读取失败（非 EOF）。
    Io,
    /// 子图嵌套超过上限。
    DepthLimit { limit: usize },
    /// 节点总数超过上限。
    NodeLimit { limit: usize },
    /// 初始器声明字节数超过上限。
    InitializerLimit { bytes: u64, limit: u64 },
}

impl ScanError {
    /// 面向用户的原因描述；不包含路径、堆栈或内部类型名。
    pub fn message(&self) -> String {
        match self {
            Self::Truncated { offset } => format!("模型结构不完整（偏移 {offset} 处意外结束）"),
            Self::InvalidVarint { offset } => format!("模型包含非法编码（偏移 {offset}）"),
            Self::LengthOverflow { offset, .. } => format!("模型字段长度越界（偏移 {offset}）"),
            Self::UnsupportedWireType { offset, .. } => {
                format!("模型包含不支持的编码类型（偏移 {offset}）")
            }
            Self::Io => "模型文件读取出错".to_string(),
            Self::DepthLimit { limit } => format!("模型子图嵌套超过上限（{limit} 层）"),
            Self::NodeLimit { limit } => format!("模型节点数超过上限（{limit}）"),
            Self::InitializerLimit { limit, .. } => format!(
                "模型声明的权重数据超过上限（{:.0}MB）",
                *limit as f64 / 1_048_576.0
            ),
        }
    }
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ScanError {}

/// 扫描时的资源上限；由 `MODEL_MAX_NODES` / `MODEL_MAX_DEPTH` / `MODEL_MAX_INITIALIZER_BYTES` 覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanLimits {
    pub max_nodes: usize,
    pub max_depth: usize,
    pub max_initializer_bytes: u64,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            max_nodes: DEFAULT_MAX_NODES,
            max_depth: DEFAULT_MAX_DEPTH,
            max_initializer_bytes: DEFAULT_MAX_INITIALIZER_BYTES,
        }
    }
}

impl ScanLimits {
    pub fn new(max_nodes: usize, max_depth: usize, max_initializer_bytes: u64) -> Self {
        Self {
            max_nodes: max_nodes.max(1),
            max_depth: max_depth.clamp(1, MAX_DEPTH_HARD_LIMIT),
            max_initializer_bytes: max_initializer_bytes.max(1),
        }
    }

    /// 从环境变量读取；非法值回退默认值，越界值被钳制，避免让服务因配置错误起不来。
    pub fn from_env() -> Self {
        let defaults = Self::default();
        let max_nodes = env_usize("MODEL_MAX_NODES").unwrap_or(defaults.max_nodes);
        let max_depth = env_usize("MODEL_MAX_DEPTH").unwrap_or(defaults.max_depth);
        let max_initializer_bytes =
            env_u64("MODEL_MAX_INITIALIZER_BYTES").unwrap_or(defaults.max_initializer_bytes);
        Self::new(max_nodes, max_depth, max_initializer_bytes)
    }
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
}

/// 扫描结果。`op_types` 是算子名 → 出现次数，`max_depth` 顶层 graph 记为 1。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnnxSummary {
    pub ir_version: Option<i64>,
    pub producer: Option<String>,
    pub node_count: usize,
    pub max_depth: usize,
    pub initializer_bytes: u64,
    pub has_external_data: bool,
    pub op_types: BTreeMap<String, usize>,
}

/// 从内存字节扫描，资源上限取环境变量。
pub fn scan_onnx(bytes: &[u8]) -> Result<OnnxSummary, ScanError> {
    scan_onnx_with_limits(bytes, &ScanLimits::from_env())
}

/// 从内存字节扫描，显式传入资源上限（测试与预检使用）。
pub fn scan_onnx_with_limits(bytes: &[u8], limits: &ScanLimits) -> Result<OnnxSummary, ScanError> {
    scan_onnx_reader(Cursor::new(bytes), bytes.len() as u64, limits)
}

/// 从任意 `Read` 扫描；`total_len` 用于在读取前判断 length-delimited 是否越界。
///
/// 采用流式读取，GB 级模型不会被整体载入内存；`total_len` 与实际可读长度不一致时，
/// 读取阶段会返回 `Truncated`。
pub fn scan_onnx_reader<R: Read>(
    reader: R,
    total_len: u64,
    limits: &ScanLimits,
) -> Result<OnnxSummary, ScanError> {
    let mut input = Input {
        reader,
        pos: 0,
        limit: Some(total_len),
    };
    parse_model(&mut input, limits)
}

/// 白名单外的算子信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpViolation {
    /// 违规算子名（最多 10 个，便于错误提示）。
    pub ops: Vec<String>,
    /// 违规算子种类总数（可能大于 `ops.len()`）。
    pub total: usize,
}

/// 算子白名单策略。
#[derive(Debug, Clone)]
pub struct OpPolicy {
    allowed: HashSet<String>,
    strict: bool,
}

impl Default for OpPolicy {
    fn default() -> Self {
        Self::from_parts(Vec::new(), true)
    }
}

impl OpPolicy {
    /// 默认白名单 + `MODEL_OP_WHITELIST`（逗号分隔追加）；`MODEL_OP_STRICT` 默认 1。
    ///
    /// 非严格模式（`MODEL_OP_STRICT=0`）只告警不拒绝，仅用于兼容存量模型；
    /// 放行白名单外算子意味着把未经验证的算子交给推理运行时执行，存在供应链风险。
    pub fn from_env() -> Self {
        let extra = std::env::var("MODEL_OP_WHITELIST").unwrap_or_default();
        let extras = extra
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let strict = std::env::var("MODEL_OP_STRICT")
            .ok()
            .map(|v| !matches!(v.trim(), "0" | "false" | "FALSE" | "no" | "NO"))
            .unwrap_or(true);
        Self::from_parts(extras, strict)
    }

    /// 默认白名单 + 追加算子，显式指定严格模式。
    pub fn from_parts<I: IntoIterator<Item = String>>(extra: I, strict: bool) -> Self {
        let mut allowed: HashSet<String> = DEFAULT_OPS.iter().map(|s| (*s).to_string()).collect();
        allowed.extend(extra);
        Self { allowed, strict }
    }

    pub fn strict(&self) -> bool {
        self.strict
    }

    pub fn is_allowed(&self, op: &str) -> bool {
        self.allowed.contains(op)
    }

    /// 返回白名单外算子；全部命中白名单时返回 `None`。
    pub fn violation(&self, op_types: &BTreeMap<String, usize>) -> Option<OpViolation> {
        let unknown: Vec<&String> = op_types
            .keys()
            .filter(|op| !self.allowed.contains(op.as_str()))
            .collect();
        if unknown.is_empty() {
            return None;
        }
        let total = unknown.len();
        let ops = unknown.into_iter().take(10).cloned().collect();
        Some(OpViolation { ops, total })
    }
}

/// 带边界与位置追踪的 protobuf wire 读取器。
struct Input<R> {
    reader: R,
    /// 已消费的字节数，用于错误定位。
    pos: u64,
    /// 当前消息剩余字节；`None` 表示读到 EOF 为止。
    limit: Option<u64>,
}

impl<R: Read> Input<R> {
    fn at_end(&self) -> bool {
        self.limit == Some(0)
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), ScanError> {
        let want = buf.len() as u64;
        if let Some(remaining) = self.limit {
            if want > remaining {
                return Err(ScanError::LengthOverflow {
                    offset: self.pos,
                    len: want,
                });
            }
        }
        self.reader.read_exact(buf).map_err(|err| {
            if err.kind() == std::io::ErrorKind::UnexpectedEof {
                ScanError::Truncated { offset: self.pos }
            } else {
                ScanError::Io
            }
        })?;
        self.pos += want;
        if let Some(remaining) = self.limit.as_mut() {
            *remaining -= want;
        }
        Ok(())
    }

    /// 严格 varint：最多 10 字节，第 10 字节只允许 0/1。
    fn read_varint(&mut self) -> Result<u64, ScanError> {
        let offset = self.pos;
        let mut value = 0u64;
        for index in 0..10u32 {
            let mut byte = [0u8; 1];
            self.read_exact(&mut byte)?;
            let byte = byte[0];
            if index == 9 && byte > 1 {
                return Err(ScanError::InvalidVarint { offset });
            }
            value |= u64::from(byte & 0x7f) << (7 * index);
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(ScanError::InvalidVarint { offset })
    }

    fn read_key(&mut self) -> Result<(u64, u8), ScanError> {
        let offset = self.pos;
        let key = self.read_varint()?;
        let field = key >> 3;
        let wire = (key & 0x07) as u8;
        if field == 0 {
            return Err(ScanError::InvalidVarint { offset });
        }
        Ok((field, wire))
    }

    fn skip_bytes(&mut self, mut len: u64) -> Result<(), ScanError> {
        if let Some(remaining) = self.limit {
            if len > remaining {
                return Err(ScanError::LengthOverflow {
                    offset: self.pos,
                    len,
                });
            }
        }
        let mut buffer = [0u8; 8192];
        while len > 0 {
            let take = len.min(buffer.len() as u64) as usize;
            self.read_exact(&mut buffer[..take])?;
            len -= take as u64;
        }
        Ok(())
    }

    fn skip_field(&mut self, wire: u8) -> Result<(), ScanError> {
        match wire {
            0 => {
                self.read_varint()?;
                Ok(())
            }
            1 => self.skip_bytes(8),
            2 => {
                let len = self.read_varint()?;
                self.skip_bytes(len)
            }
            5 => self.skip_bytes(4),
            other => Err(ScanError::UnsupportedWireType {
                offset: self.pos,
                wire: other,
            }),
        }
    }

    /// 读取 length-delimited 字符串；超长部分只跳过不缓存。
    fn read_string_capped(&mut self, len: u64, cap: u64) -> Result<String, ScanError> {
        let take = len.min(cap);
        let mut buffer = vec![0u8; take as usize];
        self.read_exact(&mut buffer)?;
        self.skip_bytes(len - take)?;
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    }

    /// 在子消息边界内执行解析；父消息剩余字节同步扣减。
    fn with_limit<T>(
        &mut self,
        len: u64,
        parse: impl FnOnce(&mut Self) -> Result<T, ScanError>,
    ) -> Result<T, ScanError> {
        let parent = self.limit;
        if let Some(remaining) = parent {
            if len > remaining {
                return Err(ScanError::LengthOverflow {
                    offset: self.pos,
                    len,
                });
            }
        }
        self.limit = Some(len);
        let result = parse(self);
        self.limit = parent.map(|remaining| remaining - len);
        result
    }
}

fn parse_model<R: Read>(
    input: &mut Input<R>,
    limits: &ScanLimits,
) -> Result<OnnxSummary, ScanError> {
    let mut summary = OnnxSummary::default();
    while !input.at_end() {
        let (field, wire) = input.read_key()?;
        match (field, wire) {
            (1, 0) => summary.ir_version = Some(input.read_varint()? as i64),
            (2, 2) => {
                let len = input.read_varint()?;
                summary.producer = Some(input.read_string_capped(len, MAX_PRODUCER_BYTES)?);
            }
            (7, 2) => {
                let len = input.read_varint()?;
                input.with_limit(len, |inner| parse_graph(inner, limits, &mut summary, 1))?;
            }
            _ => input.skip_field(wire)?,
        }
    }
    Ok(summary)
}

fn parse_graph<R: Read>(
    input: &mut Input<R>,
    limits: &ScanLimits,
    summary: &mut OnnxSummary,
    depth: usize,
) -> Result<(), ScanError> {
    if depth > limits.max_depth {
        return Err(ScanError::DepthLimit {
            limit: limits.max_depth,
        });
    }
    summary.max_depth = summary.max_depth.max(depth);

    while !input.at_end() {
        let (field, wire) = input.read_key()?;
        match (field, wire) {
            (1, 2) => {
                let len = input.read_varint()?;
                summary.node_count += 1;
                if summary.node_count > limits.max_nodes {
                    return Err(ScanError::NodeLimit {
                        limit: limits.max_nodes,
                    });
                }
                input.with_limit(len, |inner| parse_node(inner, limits, summary, depth))?;
            }
            (5, 2) => {
                let len = input.read_varint()?;
                input.with_limit(len, |inner| parse_tensor(inner, limits, summary))?;
            }
            _ => input.skip_field(wire)?,
        }
    }
    Ok(())
}

fn parse_node<R: Read>(
    input: &mut Input<R>,
    limits: &ScanLimits,
    summary: &mut OnnxSummary,
    depth: usize,
) -> Result<(), ScanError> {
    let mut op_type = None;
    while !input.at_end() {
        let (field, wire) = input.read_key()?;
        match (field, wire) {
            (4, 2) => {
                let len = input.read_varint()?;
                op_type = Some(input.read_string_capped(len, MAX_OP_TYPE_BYTES)?);
            }
            (5, 2) => {
                let len = input.read_varint()?;
                input.with_limit(len, |inner| parse_attribute(inner, limits, summary, depth))?;
            }
            _ => input.skip_field(wire)?,
        }
    }
    if let Some(op) = op_type.filter(|op| !op.is_empty()) {
        *summary.op_types.entry(op).or_insert(0) += 1;
    }
    Ok(())
}

fn parse_attribute<R: Read>(
    input: &mut Input<R>,
    limits: &ScanLimits,
    summary: &mut OnnxSummary,
    depth: usize,
) -> Result<(), ScanError> {
    while !input.at_end() {
        let (field, wire) = input.read_key()?;
        match (field, wire) {
            // AttributeProto.t：常量/权重张量，同样可能是外部数据或占资源。
            (5, 2) => {
                let len = input.read_varint()?;
                input.with_limit(len, |inner| parse_tensor(inner, limits, summary))?;
            }
            // AttributeProto.g：单个子图。
            (6, 2) => {
                let len = input.read_varint()?;
                input.with_limit(len, |inner| parse_graph(inner, limits, summary, depth + 1))?;
            }
            // AttributeProto.graphs：子图列表。官方 schema 为 11，部分实现/文档写作 10，两者都按子图处理。
            (10, 2) | (11, 2) => {
                let len = input.read_varint()?;
                input.with_limit(len, |inner| parse_graph(inner, limits, summary, depth + 1))?;
            }
            _ => input.skip_field(wire)?,
        }
    }
    Ok(())
}

fn parse_tensor<R: Read>(
    input: &mut Input<R>,
    limits: &ScanLimits,
    summary: &mut OnnxSummary,
) -> Result<(), ScanError> {
    let mut dims_product: u64 = 1;
    let mut dims_seen = false;
    let mut data_type: Option<u64> = None;

    while !input.at_end() {
        let (field, wire) = input.read_key()?;
        match (field, wire) {
            (1, 0) => {
                let dim = input.read_varint()?;
                accumulate_dim(&mut dims_product, &mut dims_seen, dim);
            }
            (1, 2) => {
                // packed repeated int64
                let len = input.read_varint()?;
                input.with_limit(len, |inner| {
                    while !inner.at_end() {
                        let dim = inner.read_varint()?;
                        accumulate_dim(&mut dims_product, &mut dims_seen, dim);
                    }
                    Ok(())
                })?;
            }
            (2, 0) => data_type = Some(input.read_varint()?),
            // TensorProto.external_data：存在即标记，内容不展开。
            (13, 2) => {
                summary.has_external_data = true;
                let len = input.read_varint()?;
                input.skip_bytes(len)?;
            }
            // TensorProto.data_location：1 = EXTERNAL。
            (14, 0) => {
                if input.read_varint()? == 1 {
                    summary.has_external_data = true;
                }
            }
            _ => input.skip_field(wire)?,
        }
    }

    let element = element_size(data_type);
    let bytes = if dims_seen {
        dims_product.saturating_mul(element)
    } else if data_type.is_some() {
        element
    } else {
        0
    };
    summary.initializer_bytes = summary.initializer_bytes.saturating_add(bytes);
    if summary.initializer_bytes > limits.max_initializer_bytes {
        return Err(ScanError::InitializerLimit {
            bytes: summary.initializer_bytes,
            limit: limits.max_initializer_bytes,
        });
    }
    Ok(())
}

fn accumulate_dim(product: &mut u64, seen: &mut bool, dim: u64) {
    *seen = true;
    if dim == 0 {
        *product = 0;
    } else if *product != 0 {
        *product = product.saturating_mul(dim);
    }
}

/// 单元素字节数近似（子字节类型按 1 计）；未知类型按 4 字节保守估计。
fn element_size(data_type: Option<u64>) -> u64 {
    match data_type {
        Some(1) => 4,                                   // FLOAT
        Some(2) => 1,                                   // UINT8
        Some(3) => 1,                                   // INT8
        Some(4) => 2,                                   // UINT16
        Some(5) => 2,                                   // INT16
        Some(6) => 4,                                   // INT32
        Some(7) => 8,                                   // INT64
        Some(9) => 1,                                   // BOOL
        Some(10) => 2,                                  // FLOAT16
        Some(11) => 8,                                  // DOUBLE
        Some(12) => 4,                                  // UINT32
        Some(13) => 8,                                  // UINT64
        Some(14) => 8,                                  // COMPLEX64
        Some(15) => 16,                                 // COMPLEX128
        Some(16) => 2,                                  // BFLOAT16
        Some(17) | Some(18) | Some(19) | Some(20) => 1, // FLOAT8 系列
        Some(21) | Some(22) | Some(23) => 1,            // INT4/UINT4/FLOAT4
        Some(_) => 4,
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn varint_bytes(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                return out;
            }
        }
    }

    fn field_varint(field: u32, value: u64) -> Vec<u8> {
        let mut out = varint_bytes(u64::from(field) << 3);
        out.extend(varint_bytes(value));
        out
    }

    fn field_bytes(field: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = varint_bytes((u64::from(field) << 3) | 2);
        out.extend(varint_bytes(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }

    fn node(op: &str) -> Vec<u8> {
        field_bytes(4, op.as_bytes())
    }

    fn graph(nodes: &[Vec<u8>], initializers: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for item in nodes {
            out.extend(field_bytes(1, item));
        }
        for init in initializers {
            out.extend(field_bytes(5, init));
        }
        out
    }

    fn model(graph: &[u8]) -> Vec<u8> {
        let mut out = field_varint(1, 8);
        out.extend(field_bytes(2, b"fireguard-test"));
        out.extend(field_bytes(7, graph));
        out
    }

    #[test]
    fn counts_nodes_and_ops_and_depth() {
        let bytes = model(&graph(&[node("Conv"), node("Relu")], &[]));
        let summary = scan_onnx_with_limits(&bytes, &ScanLimits::default()).unwrap();
        assert_eq!(summary.ir_version, Some(8));
        assert_eq!(summary.producer.as_deref(), Some("fireguard-test"));
        assert_eq!(summary.node_count, 2);
        assert_eq!(summary.op_types.get("Conv"), Some(&1));
        assert_eq!(summary.op_types.get("Relu"), Some(&1));
        assert_eq!(summary.max_depth, 1);
        assert!(!summary.has_external_data);
    }

    #[test]
    fn recurses_into_subgraph_attribute() {
        let inner = graph(&[node("Sigmoid")], &[]);
        let attribute = field_bytes(6, &inner);
        let mut outer_node = node("Conv");
        outer_node.extend(field_bytes(5, &attribute));
        let bytes = model(&graph(&[outer_node], &[]));
        let summary = scan_onnx_with_limits(&bytes, &ScanLimits::default()).unwrap();
        assert_eq!(summary.node_count, 2);
        assert_eq!(summary.max_depth, 2);
        assert!(summary.op_types.contains_key("Sigmoid"));
    }

    #[test]
    fn detects_external_data_location_and_entry() {
        let mut location = field_varint(1, 1);
        location.extend(field_varint(2, 1));
        location.extend(field_varint(14, 1));
        let mut entry = Vec::new();
        entry.extend(field_bytes(1, b"location"));
        entry.extend(field_bytes(2, b"weights.bin"));
        let mut with_entry = field_varint(1, 4);
        with_entry.extend(field_varint(2, 1));
        with_entry.extend(field_bytes(13, &entry));

        for tensor in [location, with_entry] {
            let bytes = model(&graph(&[node("Conv")], &[tensor]));
            let summary = scan_onnx_with_limits(&bytes, &ScanLimits::default()).unwrap();
            assert!(summary.has_external_data);
        }
    }

    #[test]
    fn rejects_truncated_input() {
        let mut bytes = model(&graph(&[node("Conv")], &[]));
        bytes.pop();
        assert!(matches!(
            scan_onnx_with_limits(&bytes, &ScanLimits::default()),
            Err(ScanError::Truncated { .. } | ScanError::LengthOverflow { .. })
        ));
    }

    #[test]
    fn rejects_invalid_varint() {
        let mut bytes = vec![0x08];
        bytes.extend_from_slice(&[0xff; 11]);
        assert!(matches!(
            scan_onnx_with_limits(&bytes, &ScanLimits::default()),
            Err(ScanError::InvalidVarint { .. })
        ));
    }

    #[test]
    fn enforces_depth_and_node_limits() {
        let bytes = model(&graph(&[node("Conv"), node("Relu"), node("Max")], &[]));
        assert!(matches!(
            scan_onnx_with_limits(&bytes, &ScanLimits::new(2, 8, 1 << 20)),
            Err(ScanError::NodeLimit { limit: 2 })
        ));

        let mut inner = graph(&[node("Conv")], &[]);
        for _ in 0..3 {
            let mut wrapped = node("Conv");
            wrapped.extend(field_bytes(5, &field_bytes(6, &inner)));
            inner = graph(&[wrapped], &[]);
        }
        let deep = model(&inner);
        assert!(matches!(
            scan_onnx_with_limits(&deep, &ScanLimits::new(100, 2, 1 << 20)),
            Err(ScanError::DepthLimit { limit: 2 })
        ));
    }

    #[test]
    fn enforces_initializer_limit() {
        let mut tensor = field_varint(1, 1000);
        tensor.extend(field_varint(1, 1000));
        tensor.extend(field_varint(2, 1));
        let bytes = model(&graph(&[node("Conv")], &[tensor]));
        assert!(matches!(
            scan_onnx_with_limits(&bytes, &ScanLimits::new(1000, 8, 1024)),
            Err(ScanError::InitializerLimit { .. })
        ));
    }

    #[test]
    fn op_policy_env_appends_and_respects_strict() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        std::env::set_var("MODEL_OP_WHITELIST", "MyFancyOp, OtherOp");
        std::env::set_var("MODEL_OP_STRICT", "0");
        let policy = OpPolicy::from_env();
        let limits = ScanLimits::from_env();
        std::env::remove_var("MODEL_OP_WHITELIST");
        std::env::remove_var("MODEL_OP_STRICT");

        assert!(policy.is_allowed("MyFancyOp"));
        assert!(policy.is_allowed("OtherOp"));
        assert!(policy.is_allowed("Conv"));
        assert!(!policy.is_allowed("If"));
        assert!(!policy.strict());
        assert!(limits.max_nodes > 0);
    }
}
