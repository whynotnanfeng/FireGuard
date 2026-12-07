//! 推理运行时端口实现（P-C01）：把进程内 ort 会话池包装成 `InferenceRuntime`。
//!
//! 中心版会换成推理 worker 池或远程后端；业务层只依赖
//! [`fg_contracts::ports::inference_runtime::InferenceRuntime`]，装配时替换本适配器即可。
//!
//! 输入映射：`FrameInput.rgb` 按三通道 8 位数据解释，通道顺序沿用当前 ONNX 模型
//! 期望的 BGR（与既有采集链路一致）；`ir` 存在时按双光模型处理，否则按单光 RGB。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use fg_contracts::events::HealthStatus;
use fg_contracts::ports::inference_runtime::{
    InferenceRequest, InferenceRuntime, LoadedModel, RuntimeCapabilities, RuntimeError,
    RuntimeModelSpec,
};
use fg_contracts::ports::model_backend::{
    BackendCapabilities, BackendError, BackendHealth, EgressClass, ModelBackend,
};
use fg_domain::provenance::{BackendKind, Provenance};
use fg_domain::result::{BboxItem, ConfidenceSemantics, InferenceOutput, InferencePayload};
use fg_domain::spatial::{SpatialKind, SpatialRef};
use fg_domain::time::now_epoch_ms;
use parking_lot::Mutex;

use crate::breaker::BreakerState;
use crate::runtime::InferenceRuntime as LocalRuntime;

/// 检测阈值缺省值；与模型注册的默认阈值保持一致，待契约补充字段后再按模型覆盖。
const DEFAULT_THRESHOLD: f32 = 0.25;

#[derive(Clone)]
struct LoadedEntry {
    path: PathBuf,
    use_gpu: bool,
    backend: BackendKind,
}

/// 进程内会话池的端口适配器。
pub struct RuntimeAdapter {
    runtime: Mutex<LocalRuntime>,
    loaded: Mutex<HashMap<(String, String), LoadedEntry>>,
    default_threshold: f32,
    run_seq: AtomicU64,
}

impl RuntimeAdapter {
    pub fn new(onnxruntime_dll: PathBuf, pool_size: usize) -> Self {
        Self {
            runtime: Mutex::new(LocalRuntime::new(onnxruntime_dll, pool_size)),
            loaded: Mutex::new(HashMap::new()),
            default_threshold: DEFAULT_THRESHOLD,
            run_seq: AtomicU64::new(0),
        }
    }

    pub fn with_threshold(mut self, threshold: f32) -> Self {
        self.default_threshold = threshold;
        self
    }

    /// 已成功加载的模型数（诊断与测试用）。
    pub fn loaded_count(&self) -> usize {
        self.loaded.lock().len()
    }

    fn next_run_id(&self) -> String {
        let seq = self.run_seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("run-{}-{seq}", now_epoch_ms())
    }
}

fn execution_providers() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        ["directml", "cuda", "cpu"]
            .iter()
            .map(|value| value.to_string())
            .collect()
    }
    #[cfg(not(target_os = "windows"))]
    {
        ["cuda", "cpu"]
            .iter()
            .map(|value| value.to_string())
            .collect()
    }
}

#[async_trait]
impl InferenceRuntime for RuntimeAdapter {
    async fn load(&self, spec: RuntimeModelSpec) -> Result<LoadedModel, RuntimeError> {
        let artifact = spec
            .artifact_uri
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                RuntimeError::InvalidRequest(format!(
                    "模型 {}@{} 缺少 artifact_uri，本地运行时无法加载",
                    spec.model_id, spec.version
                ))
            })?;
        let path = PathBuf::from(artifact);
        if !path.is_file() {
            return Err(RuntimeError::BackendUnavailable(format!(
                "模型文件不存在: {}",
                path.display()
            )));
        }

        let use_gpu = !spec.execution_provider.eq_ignore_ascii_case("cpu");
        // 加载成功后再登记；失败不留下“已加载”的假状态。
        {
            let mut runtime = self.runtime.lock();
            runtime
                .detector(&path, use_gpu)
                .map_err(|err| RuntimeError::BackendUnavailable(err.to_string()))?;
        }

        let loaded_at_ms = now_epoch_ms();
        self.loaded.lock().insert(
            (spec.model_id.clone(), spec.version.clone()),
            LoadedEntry {
                path,
                use_gpu,
                backend: spec.backend,
            },
        );
        Ok(LoadedModel {
            model_id: spec.model_id,
            version: spec.version,
            backend: spec.backend,
            loaded_at_ms,
        })
    }

    async fn infer(&self, request: InferenceRequest) -> Result<Vec<InferenceOutput>, RuntimeError> {
        let entry = {
            self.loaded
                .lock()
                .get(&(request.model_id.clone(), request.model_version.clone()))
                .cloned()
        }
        .ok_or_else(|| {
            RuntimeError::NotFound(format!("{}@{}", request.model_id, request.model_version))
        })?;

        let mut outputs = Vec::with_capacity(request.frames.len());
        for frame in &request.frames {
            let rgb = frame.rgb.as_deref().ok_or_else(|| {
                RuntimeError::InvalidRequest("FrameInput 缺少 rgb 帧数据".to_string())
            })?;
            let width = frame.width as usize;
            let height = frame.height as usize;
            let expected = width.saturating_mul(height).saturating_mul(3);
            if rgb.len() != expected {
                return Err(RuntimeError::InvalidRequest(format!(
                    "rgb 字节数 {} 与 {}x{}x3 不匹配",
                    rgb.len(),
                    frame.width,
                    frame.height
                )));
            }
            let modality = if frame.ir.is_some() { "dual" } else { "rgb" };
            let ir = frame.ir.as_deref().map(|bytes| (bytes, width, height));

            let detector = {
                let mut runtime = self.runtime.lock();
                runtime
                    .detector(&entry.path, entry.use_gpu)
                    .map_err(|err| RuntimeError::BackendUnavailable(err.to_string()))?
            };
            let started = Instant::now();
            // 用 checked 版本把推理错误显式上抛，避免端口层静默返回空结果；
            // 熔断计数仍由 Detector 内部维护。
            let detections = detector
                .detect_checked(
                    rgb,
                    width,
                    height,
                    ir,
                    self.default_threshold,
                    &detector.label_map,
                )
                .map_err(|err| RuntimeError::InferenceFailed(err.to_string()))?;
            let latency_ms = started.elapsed().as_secs_f32() * 1000.0;

            let confidence = if detections.is_empty() {
                None
            } else {
                Some(
                    detections
                        .iter()
                        .map(|detection| detection.confidence)
                        .fold(f32::MIN, f32::max),
                )
            };
            let boxes: Vec<BboxItem> = detections.iter().map(BboxItem::from).collect();
            let provenance = Provenance {
                model_id: request.model_id.clone(),
                model_version: request.model_version.clone(),
                modality: modality.to_string(),
                backend: entry.backend,
                run_id: self.next_run_id(),
                latency_ms,
                worker_id: None,
            };
            let mut output = InferenceOutput::new(
                InferencePayload::Bbox { boxes },
                confidence,
                ConfidenceSemantics::Probability,
                request.time,
                provenance,
            );
            // 坐标是像素系；未声明配准信息，融合层据此拒绝跨模态直接套用。
            output.spatial = Some(SpatialRef {
                kind: SpatialKind::ImagePx,
                width: Some(frame.width),
                height: Some(frame.height),
                registration: None,
            });
            outputs.push(output);
        }
        Ok(outputs)
    }

    async fn unload(&self, model_id: &str, version: &str) -> Result<(), RuntimeError> {
        let entry = self
            .loaded
            .lock()
            .remove(&(model_id.to_string(), version.to_string()))
            .ok_or_else(|| RuntimeError::NotFound(format!("{model_id}@{version}")))?;
        self.runtime.lock().unload_model(&entry.path);
        Ok(())
    }

    async fn capabilities(&self) -> Result<RuntimeCapabilities, RuntimeError> {
        Ok(RuntimeCapabilities {
            // 当前实现逐帧推理，不做批内并行。
            supports_batching: false,
            max_batch: 1,
            // YOLO 系列按 letterbox 支持动态输入尺寸。
            supports_dynamic_shape: true,
            execution_providers: execution_providers(),
            backends: vec![BackendKind::InProcess],
        })
    }

    async fn health(&self) -> Result<HealthStatus, RuntimeError> {
        let entries: Vec<LoadedEntry> = self.loaded.lock().values().cloned().collect();
        if entries.is_empty() {
            return Ok(HealthStatus::Healthy);
        }
        let runtime = self.runtime.lock();
        let unhealthy = entries
            .iter()
            .any(|entry| runtime.health(&entry.path, entry.use_gpu) == BreakerState::Unhealthy);
        Ok(if unhealthy {
            HealthStatus::Degraded
        } else {
            HealthStatus::Healthy
        })
    }
}

fn map_runtime_error(err: RuntimeError) -> BackendError {
    match err {
        RuntimeError::NotFound(message) => BackendError::Unavailable(message),
        RuntimeError::InvalidRequest(message) => BackendError::InvalidResponse(message),
        RuntimeError::BackendUnavailable(message) => BackendError::Unavailable(message),
        RuntimeError::InferenceFailed(message) => BackendError::Unavailable(message),
    }
}

/// 进程内实现：直接复用 [`RuntimeAdapter`] 的会话池，不改变其既有方法。
#[async_trait]
impl ModelBackend for RuntimeAdapter {
    fn kind(&self) -> BackendKind {
        BackendKind::InProcess
    }

    async fn health(&self) -> BackendHealth {
        match InferenceRuntime::health(self).await {
            Ok(HealthStatus::Healthy) => BackendHealth::healthy(),
            Ok(HealthStatus::Degraded) => BackendHealth::degraded("部分模型会话降级"),
            Ok(HealthStatus::Unhealthy) => BackendHealth::unhealthy("模型会话不可用"),
            Err(err) => BackendHealth::unhealthy(err.to_string()),
        }
    }

    async fn load(&self, spec: &RuntimeModelSpec) -> Result<LoadedModel, BackendError> {
        InferenceRuntime::load(self, spec.clone())
            .await
            .map_err(|err| match err {
                RuntimeError::BackendUnavailable(message) => BackendError::LoadFailed(message),
                other => map_runtime_error(other),
            })
    }

    async fn infer(&self, request: InferenceRequest) -> Result<Vec<InferenceOutput>, BackendError> {
        InferenceRuntime::infer(self, request)
            .await
            .map_err(map_runtime_error)
    }

    async fn unload(&self, model_id: &str, version: &str) -> Result<(), BackendError> {
        InferenceRuntime::unload(self, model_id, version)
            .await
            .map_err(map_runtime_error)
    }

    async fn capabilities(&self) -> BackendCapabilities {
        let capabilities = InferenceRuntime::capabilities(self)
            .await
            .unwrap_or_else(|_| RuntimeCapabilities {
                supports_batching: false,
                max_batch: 1,
                supports_dynamic_shape: false,
                execution_providers: Vec::new(),
                backends: vec![BackendKind::InProcess],
            });
        BackendCapabilities {
            supports_batching: capabilities.supports_batching,
            max_batch: capabilities.max_batch,
            supports_dynamic_shape: capabilities.supports_dynamic_shape,
            execution_providers: capabilities.execution_providers,
            backends: capabilities.backends,
            egress: EgressClass::None,
        }
    }
}
