//! 推理结果溯源：记录这次输出由哪个模型、以什么模态、在哪个后端产生。
//!
//! 溯源字段必须随结果一起落库与推送，否则多模型融合后无法回答
//! “这条检测是哪个模型给出的、延迟多少、跑在本地还是远程”。

use serde::{Deserialize, Serialize};

/// 模型执行的部署形态。
///
/// 与模型注册元数据中的 backend 共用同一枚举，避免各处用字符串各自约定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    /// 进程内 ort 会话，唯一事实源。
    InProcess,
    /// 同机/同 Pod 的 gRPC 推理服务。
    Sidecar,
    /// 第三方远程模型服务；默认关闭，需数据出域策略。
    Remote,
    /// 离线大文件分析的容器任务。
    ContainerJob,
    /// 远端边缘盒执行，中心只做融合。
    Edge,
}

impl BackendKind {
    /// 稳定字符串标识；与 serde 的 `snake_case` 输出保持一致，供落库列直接使用。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProcess => "in_process",
            Self::Sidecar => "sidecar",
            Self::Remote => "remote",
            Self::ContainerJob => "container_job",
            Self::Edge => "edge",
        }
    }
}

/// 一次推理结果的完整溯源信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    pub model_id: String,
    pub model_version: String,
    /// 输入模态标识（`rgb` / `ir` / `dual` / `audio` / `sensor` / `text` 等）。
    ///
    /// 保持字符串而非枚举：模型适配器可声明未来新增的模态，
    /// 强枚举会把未知模态变成反序列化失败。
    pub modality: String,
    pub backend: BackendKind,
    /// 本次推理调用的唯一标识，用于和审计日志、指标关联。
    pub run_id: String,
    pub latency_ms: f32,
    /// 执行该次推理的工作线程/Pod 标识；进程内推理可缺省。
    #[serde(default)]
    pub worker_id: Option<String>,
}
