//! ort 薄封装层（M0-08）。
//!
//! 所有对 `ort` crate 的直接引用都收敛在本模块：会话构建、执行提供者（EP）注册、
//! 输入输出绑定、Tensor 提取、错误映射。`detector.rs` / `runtime.rs` 只使用本模块
//! re-export 的类型别名，不再书写 `ort::` 路径。
//!
//! # 为什么必须只有这一层
//!
//! `ort 2.0.0-rc.15` 仍是预发布版本，下一版已知 breaking：
//! - `ort::tensor` 模块改名为 `ort::value`；
//! - `execution_providers` 相关 API 改为 `ep`；
//! - `load-dynamic` 下的 preload 迁移到独立的 `preload-dylibs` feature；
//! - `Session::metadata()` 返回值由 `Result<Metadata>` 改为 `Option<Metadata>`；
//! - 环境变量 `ORT_LIB_LOCATION` 改为 `ORT_LIB_PATH`；
//! - 若干 session option 重命名。
//!
//! # 升级演练方法
//!
//! 1. 只修改本文件与 `Cargo.toml` 里的 ort 版本/features；
//! 2. `cargo test -p fg-infer` 通过（本模块已隔离所有 ort 调用）；
//! 3. 用 `scripts/test_rgbir_case.ps1` 对 golden 做端到端验证；
//! 4. 若失败，仅回滚本文件即可，业务代码零改动。
//!
//! # 执行提供者（P-C05）
//!
//! `Cargo.toml` 按 target 选择 feature：Windows 启用 DirectML + CUDA（后者供
//! 可选 cuda_runtime 覆盖包使用），其他平台只启用 CUDA。DirectML 分支必须用
//! `cfg(target_os = "windows")` 门控，不能在非 Windows 构建里引用它。

use std::path::Path;

use anyhow::{Context, Result};
use ndarray::ArrayViewD;

/// 会话与环境类型别名；业务代码不得再写 `ort::...`。
pub use ort::environment::Environment;
pub use ort::session::{Session, SessionOutputs};
pub use ort::value::TensorRef;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Cpu,
    /// 仅 Windows 编译：基础包内置 onnxruntime-directml，任何 DX12 显卡可用。
    #[cfg(target_os = "windows")]
    DirectMl,
    Cuda,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Provider::Cpu => "CPU",
            #[cfg(target_os = "windows")]
            Provider::DirectMl => "DirectML",
            Provider::Cuda => "CUDA",
        }
    }
}

/// ort 的错误携带内部指针与 C 字符串，不能直接 `?` 转 anyhow，统一转成字符串。
fn map_err<E: std::fmt::Display>(err: E) -> anyhow::Error {
    anyhow::anyhow!("{err}")
}

/// CPU 推理只用一半核心，避免和采集/编码抢满 CPU。
fn cpu_threads() -> usize {
    (std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(4)
        / 2)
    .max(1)
}

/// 从 DLL 路径创建 ONNX Runtime 环境；仅在首次推理时调用，避免拖慢 API 启动。
pub fn init_environment(dll_path: &Path) -> Result<Environment> {
    ort::init_from(dll_path)
        .context("加载 onnxruntime.dll 失败")?
        .with_name("fireguardd")
        .build()
        .map_err(map_err)
}

pub fn build_session(env: &Environment, model: &Path, provider: Provider) -> Result<Session> {
    let builder = Session::builder(env).map_err(map_err)?;
    let mut builder = match provider {
        Provider::Cpu => builder.with_intra_threads(cpu_threads()).map_err(map_err)?,
        #[cfg(target_os = "windows")]
        Provider::DirectMl => builder
            .with_execution_providers([ort::ep::DirectML::default().build()])
            .map_err(map_err)?
            // GPU 会话固定 1 个 intra 线程：多任务靠会话池并行，避免线程超订。
            .with_intra_threads(1)
            .map_err(map_err)?,
        Provider::Cuda => builder
            .with_execution_providers([ort::ep::CUDA::default().build()])
            .map_err(map_err)?
            .with_intra_threads(1)
            .map_err(map_err)?,
    };
    builder
        .commit_from_file(model)
        .with_context(|| format!("加载模型失败: {}", model.display()))
}

pub fn input_names(session: &Session) -> Vec<String> {
    session
        .inputs()
        .iter()
        .map(|i| i.name().to_string())
        .collect()
}

pub fn output_names(session: &Session) -> Vec<String> {
    session
        .outputs()
        .iter()
        .map(|o| o.name().to_string())
        .collect()
}

/// 读取模型自定义元数据。rc.15 返回 `Result`，下一版返回 `Option`；
/// 这里统一成 `Option`，升级时调用方无需改动。
pub fn custom_metadata(session: &Session, key: &str) -> Option<String> {
    session.metadata().ok()?.custom(key)
}

pub fn tensor_from_view<'a>(view: ArrayViewD<'a, f32>) -> Result<TensorRef<'a, f32>> {
    TensorRef::from_array_view(view).map_err(map_err)
}

pub fn run_single<'s>(
    session: &'s mut Session,
    input: TensorRef<'_, f32>,
) -> Result<SessionOutputs<'s>> {
    session.run(ort::inputs![input]).map_err(map_err)
}

pub fn run_dual<'s>(
    session: &'s mut Session,
    rgb: TensorRef<'_, f32>,
    ir: TensorRef<'_, f32>,
) -> Result<SessionOutputs<'s>> {
    session
        .run(ort::inputs! { "rgb" => rgb, "ir" => ir })
        .map_err(map_err)
}

/// 提取第 `index` 个输出的 f32 视图；越界或类型不符返回 `None`。
pub fn extract_output_f32<'a, 'r>(
    outputs: &'a SessionOutputs<'r>,
    index: usize,
) -> Option<ArrayViewD<'a, f32>> {
    if index >= outputs.len() {
        return None;
    }
    outputs[index].try_extract_array::<f32>().ok()
}
