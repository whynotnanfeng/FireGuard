//! 推理计划（Recipe 快照）：把任务配置解析成模型计划，并支持流会话热交换。
//!
//! ## 计划构建
//! 计划来源只有 `task_models`（`tasks.model_id` 已在 P-B11 删除）。阈值、权重、
//! 启用类别、RGBIR 判定与 WBF IoU 在这里统一解析，创建/执行与热加载共用同一份
//! 逻辑，避免服务端与引擎各写一套导致行为漂移。
//!
//! ## 热更范围
//! - 可热更：模型增删、每模型权重、逐类阈值、启用类别、全局阈值、融合 IoU。
//! - 不可热更：任务类型、源地址、输入通道数——这些变化必须停止后重新执行任务。
//! - 每次变更让 `tasks.config_version` 自增；审计记录与 `[HotReload]` 日志都带
//!   版本号，可回溯“某次检测用了哪一版计划”。

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::PathBuf;

use serde_json::{json, Value};

use fg_domain::ModelPlan;
use fg_infer::fusion::ClassConfig;
use fg_store::models::TaskRow;
use fg_store::repo::TaskRepository;
use fg_store::Database;

/// 任务未显式配置阈值时的统一默认值，避免 UI 0.6 / 引擎 0.25 双默认。
const DEFAULT_THRESHOLD: f32 = 0.6;

/// 计划构建失败。
///
/// 单独定义而不是用 `anyhow`：接口层需要区分“未绑定模型（400）”与
/// “模型不存在（404）”，保持与原实现一致的错误语义。
#[derive(Debug)]
pub enum PlanError {
    NoModels,
    ModelNotFound(String),
    Db(fg_store::DbError),
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoModels => write!(f, "任务未绑定模型，无法执行"),
            Self::ModelNotFound(id) => write!(f, "Model {id} not found"),
            Self::Db(err) => write!(f, "读取任务模型配置失败: {err}"),
        }
    }
}

impl std::error::Error for PlanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(err) => Some(err),
            _ => None,
        }
    }
}

impl From<fg_store::DbError> for PlanError {
    fn from(err: fg_store::DbError) -> Self {
        Self::Db(err)
    }
}

/// 构建推理计划：`task_models` 是唯一模型来源。
///
/// `gpu_auto` 来自运行时配置（存在 DirectML/CUDA 运行时即尝试 GPU），
/// 与任务自身的 `use_gpu` 取或关系。
pub async fn build_plans(
    pool: &Database,
    task: &TaskRow,
    gpu_auto: bool,
) -> Result<Vec<ModelPlan>, PlanError> {
    let repo = TaskRepository::from_database(pool.clone());
    let task_models = repo.task_models(&task.id).await?;
    if task_models.is_empty() {
        return Err(PlanError::NoModels);
    }

    let config: Value = serde_json::from_str(&task.detection_config).unwrap_or(json!({}));
    let global_threshold = config
        .get("global_threshold")
        .and_then(|v| v.as_f64())
        .map(|v| v as f32)
        .filter(|v| *v > 0.0)
        .unwrap_or(DEFAULT_THRESHOLD);
    let fusion_iou = config
        .get("fusion_config")
        .and_then(|v| v.get("wbf_iou_threshold"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.55) as f32;

    let mut plans = Vec::with_capacity(task_models.len());
    for tm in &task_models {
        let model = repo
            .model(&tm.model_id)
            .await?
            .ok_or_else(|| PlanError::ModelNotFound(tm.model_id.clone()))?;

        let class_names: Vec<String> = serde_json::from_str(&model.class_names).unwrap_or_default();
        let thresholds: HashMap<String, f64> =
            serde_json::from_str(&tm.per_class_thresholds).unwrap_or_default();
        let enabled: Vec<String> = serde_json::from_str(&tm.enabled_classes).unwrap_or_default();
        let label_mapping: HashMap<String, String> = model
            .label_config
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();

        let per_class_config = build_per_class_config(
            &class_names,
            &label_mapping,
            &thresholds,
            &enabled,
            global_threshold,
        );

        let input_types: Vec<String> =
            serde_json::from_str(&model.input_types).unwrap_or_else(|_| vec!["rgb".into()]);
        let is_rgbir = input_types.len() > 1 && input_types.iter().any(|t| t == "ir");

        plans.push(ModelPlan {
            model_id: tm.model_id.clone(),
            model_path: PathBuf::from(&model.file_path),
            label_mapping,
            weight: tm.weight as f32,
            input_types,
            is_rgbir,
            per_class_config,
            threshold: global_threshold,
            fusion_iou,
            use_gpu: task.use_gpu != 0 || gpu_auto,
        });
    }
    Ok(plans)
}

/// 构建逐类配置，键使用**检测输出实际使用的类名**。
///
/// 检测框的 `class_name` 是 `label_config` 映射后的显示名；如果用模型原始
/// `class_names` 建键，映射过的模型逐类阈值/启用类别会全部落回全局默认值。
/// 类别 id 仍来自 `enabled_classes` / `per_class_thresholds`（前端按索引保存）。
fn build_per_class_config(
    class_names: &[String],
    label_mapping: &HashMap<String, String>,
    thresholds: &HashMap<String, f64>,
    enabled: &[String],
    global_threshold: f32,
) -> HashMap<String, ClassConfig> {
    let mut class_ids: BTreeSet<usize> = (0..class_names.len()).collect();
    for key in label_mapping.keys() {
        if let Ok(id) = key.parse::<usize>() {
            class_ids.insert(id);
        }
    }

    let mut config = HashMap::with_capacity(class_ids.len());
    for idx in class_ids {
        let id_str = idx.to_string();
        let display_name = label_mapping
            .get(&id_str)
            .cloned()
            .or_else(|| class_names.get(idx).cloned())
            .unwrap_or_else(|| format!("Class {idx}"));
        let is_enabled = enabled.is_empty() || enabled.contains(&id_str);
        let threshold = thresholds
            .get(&id_str)
            .copied()
            .map(|v| v as f32)
            .unwrap_or(global_threshold);
        config.insert(
            display_name,
            ClassConfig {
                enabled: is_enabled,
                threshold,
            },
        );
    }
    config
}

/// 一轮检测使用的计划快照与溯源信息。
///
/// 检测循环每批从共享槽位取当前快照（`Arc` 克隆，不长期持锁）；热更新时整体
/// 替换，旧快照仍可安全使用到当前帧处理结束。
#[derive(Clone)]
pub struct RunPlans {
    pub plans: Vec<ModelPlan>,
    pub fusion_iou: f32,
    pub fusion_threshold: f32,
    /// 任务检测配置摘要（原样保留解析结果，便于排查与后续策略分派）。
    pub detection_config: Value,
    pub provenance: RunProvenance,
    /// 构建该快照时的 `tasks.config_version`。
    pub config_version: i64,
    /// 快照代数：每次成功交换单调递增，检测循环据此判断是否需要重载模型会话。
    pub generation: u64,
}

/// 检测结果溯源信息；融合后的框无法区分单个模型，这里保存参与模型列表。
#[derive(Debug, Clone)]
pub struct RunProvenance {
    /// 主模型（融合后取全部模型 id 逗号连接）。
    pub model_id: String,
    /// 参与融合的模型 id 列表。
    pub models: String,
    pub model_version: String,
    pub modality: &'static str,
    pub backend: &'static str,
    pub output_kind: &'static str,
}

impl RunProvenance {
    fn from_plans(plans: &[ModelPlan]) -> Self {
        let joined = plans
            .iter()
            .map(|plan| plan.model_id.trim())
            .filter(|id| !id.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        let modality = if plans.iter().any(|plan| plan.is_rgbir) {
            "rgbir"
        } else {
            "rgb"
        };
        Self {
            model_id: joined.clone(),
            models: joined,
            model_version: env!("CARGO_PKG_VERSION").to_string(),
            modality,
            backend: "in_process",
            output_kind: "bbox",
        }
    }
}

impl RunPlans {
    pub fn new(plans: Vec<ModelPlan>, detection_config: Value, config_version: i64) -> Self {
        // 融合参数必须来自任务配置（随计划下发），不能回落到引擎硬编码默认值。
        let fusion_iou = plans.first().map(|p| p.fusion_iou).unwrap_or(0.55);
        let fusion_threshold = plans
            .first()
            .map(|p| p.threshold)
            .unwrap_or(DEFAULT_THRESHOLD);
        let provenance = RunProvenance::from_plans(&plans);
        Self {
            plans,
            fusion_iou,
            fusion_threshold,
            detection_config,
            provenance,
            config_version,
            generation: 0,
        }
    }

    /// 从任务行构建快照；`plans` 由 [`build_plans`] 生成。
    pub fn from_task(task: &TaskRow, plans: Vec<ModelPlan>, config_version: i64) -> Self {
        let config = serde_json::from_str(&task.detection_config).unwrap_or_else(|_| json!({}));
        Self::new(plans, config, config_version)
    }

    /// 生成下一代快照：`generation` 必须单调递增，检测循环才不会漏掉交换。
    pub fn bumped(mut self, current_generation: u64) -> Self {
        self.generation = current_generation.wrapping_add(1);
        self
    }

    /// 参与融合的模型 id 列表（逗号分隔），用于日志与审计。
    pub fn model_ids(&self) -> String {
        self.provenance.models.clone()
    }
}

/// 配置版本是否发生变化；未变化时流会话不重建计划。
pub fn version_changed(last: i64, current: i64) -> bool {
    current != last
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn plan(id: &str) -> ModelPlan {
        ModelPlan {
            model_id: id.to_string(),
            model_path: PathBuf::from(format!("{id}.onnx")),
            label_mapping: Default::default(),
            weight: 1.0,
            input_types: vec!["rgb".into()],
            is_rgbir: false,
            per_class_config: Default::default(),
            threshold: 0.6,
            fusion_iou: 0.55,
            use_gpu: false,
        }
    }

    #[test]
    fn per_class_config_uses_mapped_display_name_as_key() {
        let class_names = vec!["fire".to_string(), "smoke".to_string()];
        let label_mapping = HashMap::from([("0".to_string(), "火焰".to_string())]);
        let thresholds = HashMap::from([("0".to_string(), 0.7f64)]);
        let enabled = vec!["0".to_string()];

        let config =
            build_per_class_config(&class_names, &label_mapping, &thresholds, &enabled, 0.6);

        let fire = config.get("火焰").expect("映射后的类名必须有逐类配置");
        assert!((fire.threshold - 0.7).abs() < 1e-6);
        assert!(fire.enabled);
        assert!(
            !config.contains_key("fire"),
            "原始类名不能作为键，否则阈值查不到"
        );
        // enabled 非空但未包含 id=1：smoke 应保持禁用，证明 id 仍按原始索引生效。
        assert!(!config.get("smoke").expect("未映射类别保留原始名").enabled);
    }

    #[test]
    fn per_class_config_falls_back_to_label_ids_without_class_names() {
        // 旧模型/元数据缺失时 class_names 为空，但 label_config 仍能给出类别。
        let label_mapping = HashMap::from([
            ("0".to_string(), "fire".to_string()),
            ("1".to_string(), "smoke".to_string()),
        ]);
        let config = build_per_class_config(&[], &label_mapping, &HashMap::new(), &[], 0.5);
        assert_eq!(config.len(), 2);
        assert!((config["fire"].threshold - 0.5).abs() < 1e-6);
        assert!(config["smoke"].enabled);
    }

    #[test]
    fn swapping_keeps_old_snapshot_and_activates_new() {
        let old = Arc::new(RunPlans::new(
            vec![plan("model-a")],
            json!({ "global_threshold": 0.6 }),
            1,
        ));
        let next = RunPlans::new(vec![plan("model-b")], json!({}), 2).bumped(old.generation);
        assert_eq!(next.generation, old.generation + 1);

        // 交换后旧快照仍可安全读取（旧计划继续可用），新快照生效。
        let current = Arc::new(next);
        assert_eq!(old.plans[0].model_id, "model-a");
        assert_eq!(current.plans[0].model_id, "model-b");
        assert_eq!(current.config_version, 2);
        assert_eq!(current.model_ids(), "model-b");
    }

    #[test]
    fn unchanged_config_version_does_not_rebuild() {
        assert!(!version_changed(3, 3), "版本未变不得重建计划");
        assert!(version_changed(3, 4), "版本变化必须重建");
        assert!(version_changed(4, 3), "版本回退（库被重置）同样需要重建");
    }

    #[test]
    fn run_plans_derives_fusion_params_from_plans() {
        let mut p = plan("m");
        p.threshold = 0.7;
        p.fusion_iou = 0.4;
        let run = RunPlans::new(vec![p], json!({}), 0);
        assert_eq!(run.fusion_threshold, 0.7);
        assert_eq!(run.fusion_iou, 0.4);
        assert_eq!(run.provenance.modality, "rgb");
    }
}
