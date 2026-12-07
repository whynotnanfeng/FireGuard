//! 规则引擎（M5-01）：类别/置信度/区域约束、持续时长、计数、组合条件、去抖与升级。
//!
//! ## 规则来源
//! 规则由任务配置（`detection_config.rules`）或 Recipe 下发，本模块只负责求值，
//! 不读取配置、不访问数据库。[`RuleEngine::set_rules`] 支持热更：替换规则后，
//! 已被删除规则的内部去抖/升级状态会被一并清理。
//!
//! ## 与融合的关系
//! 规则引擎位于融合第三层（决策层），输入是**跟踪器确认后的目标快照**
//! （[`DetectionSnapshot`]，通常由 `fg-infer` 的 `Tracker::snapshot` 构造）。
//! 上游的事件级融合（`fg_domain::AlignedEvent`）只提供跨模态候选，调用方可按需
//! 把它折算成快照目标；本模块刻意只做纯同步、确定性的时序判断，不依赖 IO。
//!
//! ## 当前边界
//! 尚无持久化：规则与命中都不落库，后续由 store / API wave 接管（见开发计划 M5-02）。

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use fg_contracts::events::Severity;

/// 多边形区域（像素或归一化坐标均可，由调用方保证与目标中心同一坐标系）。
///
/// 使用射线法判断点是否落在多边形内；少于 3 个顶点视为退化多边形，永不命中。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Polygon {
    pub points: Vec<(f32, f32)>,
}

impl Polygon {
    /// 构造多边形；不校验顶点顺序（支持凹多边形）。
    pub fn new(points: Vec<(f32, f32)>) -> Self {
        Self { points }
    }

    /// 点是否在多边形内部（不包含边界的严格判定）。
    pub fn contains(&self, point: (f32, f32)) -> bool {
        if self.points.len() < 3 {
            return false;
        }
        let (x, y) = point;
        let mut inside = false;
        let mut previous = self.points.len() - 1;
        for (current, &(x1, y1)) in self.points.iter().enumerate() {
            let (x2, y2) = self.points[previous];
            // 只有边跨越射线时才计一次交点；`y1 != y2` 由条件保证，除法安全。
            if (y1 > y) != (y2 > y) && x < (x2 - x1) * (y - y1) / (y2 - y1) + x1 {
                inside = !inside;
            }
            previous = current;
        }
        inside
    }
}

/// 单条组合条件：约束类别、最低置信度，可选要求目标中心在规则区域内。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Condition {
    pub class_name: String,
    #[serde(default)]
    pub min_confidence: f32,
    #[serde(default)]
    pub in_region: bool,
}

impl Condition {
    /// 构造只约束类别与最低置信度的条件。
    pub fn new(class_name: impl Into<String>, min_confidence: f32) -> Self {
        Self {
            class_name: class_name.into(),
            min_confidence,
            in_region: false,
        }
    }
}

/// 组合条件逻辑。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionLogic {
    /// 每条条件都必须被至少一个目标满足（可由不同目标满足）。
    #[default]
    All,
    /// 任意一条条件被满足即可。
    Any,
}

/// 一条可配置规则。
///
/// `target_classes` 为空表示不限制类别；置信度门槛只在 `conditions` 中声明，
/// 没有条件时不额外过滤置信度。所有时间单位均为毫秒。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleDefinition {
    pub id: String,
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub target_classes: Vec<String>,
    #[serde(default)]
    pub region: Option<Polygon>,
    #[serde(default)]
    pub min_duration_ms: Option<i64>,
    #[serde(default)]
    pub min_count: Option<u32>,
    #[serde(default)]
    pub count_window_ms: Option<i64>,
    #[serde(default)]
    pub conditions: Vec<Condition>,
    #[serde(default)]
    pub condition_logic: ConditionLogic,
    #[serde(default)]
    pub debounce_ms: i64,
    #[serde(default)]
    pub escalate_after_ms: Option<i64>,
    pub severity: Severity,
}

fn default_enabled() -> bool {
    true
}

impl Default for RuleDefinition {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            target_classes: Vec::new(),
            region: None,
            min_duration_ms: None,
            min_count: None,
            count_window_ms: None,
            conditions: Vec::new(),
            condition_logic: ConditionLogic::All,
            debounce_ms: 0,
            escalate_after_ms: None,
            severity: Severity::Warning,
        }
    }
}

/// 快照中的单个目标（来自跟踪器确认后的轨迹）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotTarget {
    pub track_id: u32,
    pub class_name: String,
    pub confidence: f32,
    pub bbox_center: (f32, f32),
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
}

impl SnapshotTarget {
    /// 用跟踪轨迹的生命周期信息构造快照目标。
    pub fn new(
        track_id: u32,
        class_name: impl Into<String>,
        confidence: f32,
        bbox_center: (f32, f32),
        first_seen_ms: i64,
        last_seen_ms: i64,
    ) -> Self {
        Self {
            track_id,
            class_name: class_name.into(),
            confidence,
            bbox_center,
            first_seen_ms,
            last_seen_ms,
        }
    }
}

/// 某一时刻某任务的确认目标全集。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectionSnapshot {
    pub task_id: String,
    pub at_ms: i64,
    pub targets: Vec<SnapshotTarget>,
}

impl DetectionSnapshot {
    pub fn new(task_id: impl Into<String>, at_ms: i64, targets: Vec<SnapshotTarget>) -> Self {
        Self {
            task_id: task_id.into(),
            at_ms,
            targets,
        }
    }
}

/// 一次规则命中；同一规则在单个快照内最多产生一条（聚合所有命中目标）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleHit {
    pub rule_id: String,
    pub rule_name: String,
    pub task_id: String,
    pub at_ms: i64,
    pub severity: Severity,
    /// 是否有目标持续命中达到规则的升级阈值。
    pub escalated: bool,
    /// 命中目标涉及的类别（去重并排序，保证输入顺序无关）。
    pub classes: Vec<String>,
    /// 命中目标的轨迹 ID（去重并排序）。
    pub track_ids: Vec<u32>,
    /// 证据链：每个目标的类别、置信度与观测区间。
    pub evidence: Vec<String>,
}

impl RuleHit {
    /// 告警去重键：规则 + 任务 + 命中类别集合。
    ///
    /// 区域约束已包含在规则定义中，因此不需要额外拼接多边形。
    pub fn dedupe_key(&self) -> String {
        let mut classes = self.classes.clone();
        classes.sort();
        classes.dedup();
        format!("{}|{}|{}", self.rule_id, self.task_id, classes.join(","))
    }

    /// 命中目标数量。
    pub fn target_count(&self) -> usize {
        self.track_ids.len()
    }
}

/// 去抖与升级状态键：轨迹 ID 只在任务内唯一，必须带上 `task_id`。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HitKey {
    task_id: String,
    rule_id: String,
    track_id: u32,
}

#[derive(Debug, Clone, Copy)]
struct TrackState {
    first_hit_ms: i64,
    last_hit_ms: i64,
}

/// 规则引擎。
///
/// 内部状态只有去抖时间与首次命中时间，按 `(task, rule, track)` 记录；
/// 不持有 DB、网络或全局锁，可在采集线程里同步调用。
pub struct RuleEngine {
    rules: Vec<RuleDefinition>,
    state: HashMap<HitKey, TrackState>,
}

impl RuleEngine {
    pub fn new(rules: Vec<RuleDefinition>) -> Self {
        Self {
            rules,
            state: HashMap::new(),
        }
    }

    /// 当前规则列表。
    pub fn rules(&self) -> &[RuleDefinition] {
        &self.rules
    }

    /// 热更规则：替换规则集并清理已删除规则的内部状态。
    pub fn set_rules(&mut self, rules: Vec<RuleDefinition>) {
        let ids: BTreeSet<String> = rules.iter().map(|rule| rule.id.clone()).collect();
        self.state.retain(|key, _| ids.contains(&key.rule_id));
        self.rules = rules;
    }

    /// 清空所有去抖/升级状态（重启任务或规则全量替换时使用）。
    pub fn reset(&mut self) {
        self.state.clear();
    }

    /// 任务删除时释放该任务的全部状态，避免长期运行后状态表只增不减。
    pub fn forget_task(&mut self, task_id: &str) {
        self.state.retain(|key, _| key.task_id != task_id);
    }

    /// 对快照求值，返回本时刻所有应触发的规则命中。
    ///
    /// 结果按规则定义顺序输出；单条命中内部的类别、轨迹与证据均排序，
    /// 因此同一批目标的输入顺序不影响结果。
    pub fn evaluate(&mut self, snapshot: &DetectionSnapshot) -> Vec<RuleHit> {
        let mut hits = Vec::new();

        for rule in &self.rules {
            if !rule.enabled {
                continue;
            }

            // 第一层：类别、区域与持续时长属于目标级硬约束。
            let candidates: Vec<usize> = snapshot
                .targets
                .iter()
                .enumerate()
                .filter(|(_, target)| target_passes_base(rule, target))
                .map(|(index, _)| index)
                .collect();
            if candidates.is_empty() {
                continue;
            }

            // 第二层：组合条件 All / Any。
            let Some(qualifying) = select_qualifying(rule, snapshot, &candidates) else {
                continue;
            };
            if qualifying.is_empty() {
                continue;
            }

            // 第三层：窗口内不同轨迹计数。
            if let Some(min_count) = rule.min_count {
                let window_start = rule
                    .count_window_ms
                    .map(|window| snapshot.at_ms.saturating_sub(window));
                let counted: BTreeSet<u32> = qualifying
                    .iter()
                    .copied()
                    .filter(|&index| match window_start {
                        Some(start) => snapshot.targets[index].last_seen_ms >= start,
                        None => true,
                    })
                    .map(|index| snapshot.targets[index].track_id)
                    .collect();
                if counted.len() < min_count as usize {
                    continue;
                }
            }

            // 第四层：去抖。同一规则 + 同一轨迹在窗口内只命中一次。
            let mut emitted = Vec::new();
            for &index in &qualifying {
                let target = &snapshot.targets[index];
                let key = HitKey {
                    task_id: snapshot.task_id.clone(),
                    rule_id: rule.id.clone(),
                    track_id: target.track_id,
                };
                let suppressed = self.state.get(&key).is_some_and(|state| {
                    rule.debounce_ms > 0
                        && snapshot.at_ms.saturating_sub(state.last_hit_ms) < rule.debounce_ms
                });
                if !suppressed {
                    emitted.push(index);
                }
            }
            if emitted.is_empty() {
                continue;
            }

            // 第五层：升级。首次命中时间用于判断持续时长是否超过升级阈值。
            let mut escalated = false;
            for &index in &emitted {
                let target = &snapshot.targets[index];
                let key = HitKey {
                    task_id: snapshot.task_id.clone(),
                    rule_id: rule.id.clone(),
                    track_id: target.track_id,
                };
                let state = self.state.entry(key).or_insert(TrackState {
                    first_hit_ms: snapshot.at_ms,
                    last_hit_ms: snapshot.at_ms,
                });
                if rule.escalate_after_ms.is_some_and(|threshold| {
                    snapshot.at_ms.saturating_sub(state.first_hit_ms) >= threshold
                }) {
                    escalated = true;
                }
                state.last_hit_ms = snapshot.at_ms;
            }

            hits.push(build_hit(rule, snapshot, &emitted, escalated));
        }

        hits
    }
}

/// 目标级基础约束：类别白名单、区域中心点、持续时长。
fn target_passes_base(rule: &RuleDefinition, target: &SnapshotTarget) -> bool {
    if !rule.target_classes.is_empty()
        && !rule
            .target_classes
            .iter()
            .any(|class| class == &target.class_name)
    {
        return false;
    }
    if rule
        .region
        .as_ref()
        .is_some_and(|region| !region.contains(target.bbox_center))
    {
        return false;
    }
    if rule
        .min_duration_ms
        .is_some_and(|min| target.last_seen_ms.saturating_sub(target.first_seen_ms) < min)
    {
        return false;
    }
    true
}

/// 组合条件筛选；`None` 表示 `All` 逻辑下有条件完全未被满足。
fn select_qualifying(
    rule: &RuleDefinition,
    snapshot: &DetectionSnapshot,
    candidates: &[usize],
) -> Option<Vec<usize>> {
    if rule.conditions.is_empty() {
        return Some(candidates.to_vec());
    }

    let mut union = BTreeSet::new();
    for condition in &rule.conditions {
        let mut matched_any = false;
        for &index in candidates {
            if condition_matches(rule, condition, &snapshot.targets[index]) {
                matched_any = true;
                union.insert(index);
            }
        }
        if rule.condition_logic == ConditionLogic::All && !matched_any {
            return None;
        }
    }
    Some(union.into_iter().collect())
}

fn condition_matches(
    rule: &RuleDefinition,
    condition: &Condition,
    target: &SnapshotTarget,
) -> bool {
    if condition.class_name != target.class_name || target.confidence < condition.min_confidence {
        return false;
    }
    if condition.in_region {
        return rule
            .region
            .as_ref()
            .is_none_or(|region| region.contains(target.bbox_center));
    }
    true
}

fn build_hit(
    rule: &RuleDefinition,
    snapshot: &DetectionSnapshot,
    emitted: &[usize],
    escalated: bool,
) -> RuleHit {
    let mut track_ids: Vec<u32> = emitted
        .iter()
        .map(|&index| snapshot.targets[index].track_id)
        .collect();
    track_ids.sort_unstable();
    track_ids.dedup();

    let mut classes: Vec<String> = emitted
        .iter()
        .map(|&index| snapshot.targets[index].class_name.clone())
        .collect();
    classes.sort();
    classes.dedup();

    let mut evidence: Vec<String> = emitted
        .iter()
        .map(|&index| {
            let target = &snapshot.targets[index];
            format!(
                "track={} class={} conf={:.3} center=({:.1},{:.1}) seen={}..{}ms",
                target.track_id,
                target.class_name,
                target.confidence,
                target.bbox_center.0,
                target.bbox_center.1,
                target.first_seen_ms,
                target.last_seen_ms
            )
        })
        .collect();
    evidence.sort();

    RuleHit {
        rule_id: rule.id.clone(),
        rule_name: rule.name.clone(),
        task_id: snapshot.task_id.clone(),
        at_ms: snapshot.at_ms,
        severity: rule.severity,
        escalated,
        classes,
        track_ids,
        evidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(id: &str) -> RuleDefinition {
        RuleDefinition {
            id: id.into(),
            name: id.into(),
            severity: Severity::Warning,
            ..RuleDefinition::default()
        }
    }

    fn target(
        track_id: u32,
        class_name: &str,
        confidence: f32,
        center: (f32, f32),
        first_seen_ms: i64,
        last_seen_ms: i64,
    ) -> SnapshotTarget {
        SnapshotTarget::new(
            track_id,
            class_name,
            confidence,
            center,
            first_seen_ms,
            last_seen_ms,
        )
    }

    fn snapshot(at_ms: i64, targets: Vec<SnapshotTarget>) -> DetectionSnapshot {
        DetectionSnapshot::new("task-1", at_ms, targets)
    }

    #[test]
    fn class_and_confidence_condition_filters_targets() {
        let mut definition = rule("r1");
        definition.conditions = vec![Condition::new("fire", 0.8)];
        let mut engine = RuleEngine::new(vec![definition]);

        let hits = engine.evaluate(&snapshot(
            1000,
            vec![target(1, "fire", 0.9, (10.0, 10.0), 0, 1000)],
        ));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].track_ids, vec![1]);

        let low = engine.evaluate(&snapshot(
            1000,
            vec![target(2, "fire", 0.5, (10.0, 10.0), 0, 1000)],
        ));
        assert!(low.is_empty(), "低于条件置信度不能命中");
    }

    #[test]
    fn empty_target_classes_matches_any_class() {
        let mut engine = RuleEngine::new(vec![rule("r1")]);
        let hits = engine.evaluate(&snapshot(
            1000,
            vec![target(3, "smoke", 0.4, (5.0, 5.0), 0, 1000)],
        ));
        assert_eq!(hits[0].classes, vec!["smoke".to_string()]);
    }

    #[test]
    fn region_uses_bbox_center() {
        let mut definition = rule("r1");
        definition.region = Some(Polygon::new(vec![
            (0.0, 0.0),
            (100.0, 0.0),
            (100.0, 100.0),
            (0.0, 100.0),
        ]));
        let mut engine = RuleEngine::new(vec![definition]);

        let inside = engine.evaluate(&snapshot(
            1000,
            vec![target(1, "fire", 0.9, (50.0, 50.0), 0, 1000)],
        ));
        assert_eq!(inside.len(), 1);

        let outside = engine.evaluate(&snapshot(
            1000,
            vec![target(2, "fire", 0.9, (150.0, 50.0), 0, 1000)],
        ));
        assert!(outside.is_empty(), "中心点在区域外不能命中");
    }

    #[test]
    fn min_duration_requires_sustained_target() {
        let mut definition = rule("r1");
        definition.min_duration_ms = Some(1000);
        let mut engine = RuleEngine::new(vec![definition]);

        assert!(engine
            .evaluate(&snapshot(
                1000,
                vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 500)]
            ))
            .is_empty());

        let hits = engine.evaluate(&snapshot(
            2000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1000)],
        ));
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn min_count_requires_distinct_tracks() {
        let mut definition = rule("r1");
        definition.min_count = Some(2);
        let mut engine = RuleEngine::new(vec![definition]);

        assert!(engine
            .evaluate(&snapshot(
                1000,
                vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1000)]
            ))
            .is_empty());

        let hits = engine.evaluate(&snapshot(
            1000,
            vec![
                target(1, "fire", 0.9, (0.0, 0.0), 0, 1000),
                target(2, "fire", 0.8, (10.0, 10.0), 0, 1000),
            ],
        ));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].track_ids, vec![1, 2]);
    }

    #[test]
    fn count_window_excludes_stale_tracks() {
        let mut definition = rule("r1");
        definition.min_count = Some(1);
        definition.count_window_ms = Some(5000);
        let mut engine = RuleEngine::new(vec![definition]);

        // 目标仍挂在快照上，但最后观测时间早于窗口，不应计数。
        assert!(engine
            .evaluate(&snapshot(
                10_000,
                vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 100)]
            ))
            .is_empty());

        let hits = engine.evaluate(&snapshot(
            10_000,
            vec![target(2, "fire", 0.9, (0.0, 0.0), 0, 9000)],
        ));
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn all_logic_requires_each_condition() {
        let mut definition = rule("r1");
        definition.condition_logic = ConditionLogic::All;
        definition.conditions = vec![Condition::new("fire", 0.5), Condition::new("smoke", 0.5)];
        let mut engine = RuleEngine::new(vec![definition]);

        let only_fire = engine.evaluate(&snapshot(
            1000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1000)],
        ));
        assert!(only_fire.is_empty());

        let both = engine.evaluate(&snapshot(
            1000,
            vec![
                target(1, "fire", 0.9, (0.0, 0.0), 0, 1000),
                target(2, "smoke", 0.8, (5.0, 5.0), 0, 1000),
            ],
        ));
        assert_eq!(both.len(), 1);
        assert_eq!(
            both[0].classes,
            vec!["fire".to_string(), "smoke".to_string()]
        );
    }

    #[test]
    fn any_logic_matches_single_condition() {
        let mut definition = rule("r1");
        definition.condition_logic = ConditionLogic::Any;
        definition.conditions = vec![Condition::new("fire", 0.5), Condition::new("smoke", 0.5)];
        let mut engine = RuleEngine::new(vec![definition]);

        let hits = engine.evaluate(&snapshot(
            1000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1000)],
        ));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].classes, vec!["fire".to_string()]);
    }

    #[test]
    fn debounce_suppresses_same_track_within_window() {
        let mut definition = rule("r1");
        definition.debounce_ms = 5000;
        let mut engine = RuleEngine::new(vec![definition]);

        let first = engine.evaluate(&snapshot(
            1000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1000)],
        ));
        assert_eq!(first.len(), 1);

        let suppressed = engine.evaluate(&snapshot(
            2000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 2000)],
        ));
        assert!(suppressed.is_empty());

        let after = engine.evaluate(&snapshot(
            7000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 7000)],
        ));
        assert_eq!(after.len(), 1, "超出窗口后应再次命中");
    }

    #[test]
    fn debounce_is_per_track() {
        let mut definition = rule("r1");
        definition.debounce_ms = 5000;
        let mut engine = RuleEngine::new(vec![definition]);

        engine.evaluate(&snapshot(
            1000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1000)],
        ));
        let hits = engine.evaluate(&snapshot(
            2000,
            vec![
                target(1, "fire", 0.9, (0.0, 0.0), 0, 2000),
                target(2, "fire", 0.8, (10.0, 10.0), 0, 2000),
            ],
        ));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].track_ids, vec![2], "只应保留未被去抖的新目标");
    }

    #[test]
    fn escalation_marks_hit_after_threshold() {
        let mut definition = rule("r1");
        definition.escalate_after_ms = Some(1000);
        let mut engine = RuleEngine::new(vec![definition]);

        let first = engine.evaluate(&snapshot(
            1000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1000)],
        ));
        assert!(!first[0].escalated);

        let second = engine.evaluate(&snapshot(
            2000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 2000)],
        ));
        assert!(second[0].escalated);
    }

    #[test]
    fn escalation_not_before_threshold() {
        let mut definition = rule("r1");
        definition.escalate_after_ms = Some(1000);
        let mut engine = RuleEngine::new(vec![definition]);

        engine.evaluate(&snapshot(
            1000,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1000)],
        ));
        let hits = engine.evaluate(&snapshot(
            1500,
            vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1500)],
        ));
        assert!(!hits[0].escalated);
    }

    #[test]
    fn multiple_targets_are_aggregated_deterministically() {
        let mut engine = RuleEngine::new(vec![rule("r1")]);
        let hits = engine.evaluate(&snapshot(
            1000,
            vec![
                target(5, "smoke", 0.7, (1.0, 1.0), 0, 1000),
                target(2, "fire", 0.9, (2.0, 2.0), 0, 1000),
            ],
        ));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].track_ids, vec![2, 5]);
        assert_eq!(
            hits[0].classes,
            vec!["fire".to_string(), "smoke".to_string()]
        );
    }

    #[test]
    fn input_order_does_not_change_result() {
        let targets_a = vec![
            target(3, "fire", 0.9, (0.0, 0.0), 0, 1000),
            target(1, "smoke", 0.8, (5.0, 5.0), 0, 1000),
        ];
        let mut targets_b = targets_a.clone();
        targets_b.reverse();

        let mut engine_a = RuleEngine::new(vec![rule("r1")]);
        let mut engine_b = RuleEngine::new(vec![rule("r1")]);

        let hits_a = engine_a.evaluate(&snapshot(1000, targets_a));
        let hits_b = engine_b.evaluate(&snapshot(1000, targets_b));
        assert_eq!(hits_a, hits_b);
    }

    #[test]
    fn disabled_rule_is_ignored() {
        let mut definition = rule("r1");
        definition.enabled = false;
        let mut engine = RuleEngine::new(vec![definition]);
        assert!(engine
            .evaluate(&snapshot(
                1000,
                vec![target(1, "fire", 0.9, (0.0, 0.0), 0, 1000)]
            ))
            .is_empty());
    }

    #[test]
    fn degenerate_polygon_never_contains() {
        let polygon = Polygon::new(vec![(0.0, 0.0), (10.0, 10.0)]);
        assert!(!polygon.contains((5.0, 5.0)));
    }

    #[test]
    fn rule_definition_serde_roundtrip() {
        let definition = RuleDefinition {
            id: "r1".into(),
            name: "火焰告警".into(),
            target_classes: vec!["fire".into()],
            region: Some(Polygon::new(vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0)])),
            min_duration_ms: Some(500),
            min_count: Some(1),
            count_window_ms: Some(3000),
            conditions: vec![Condition::new("fire", 0.7)],
            condition_logic: ConditionLogic::Any,
            debounce_ms: 1000,
            escalate_after_ms: Some(5000),
            severity: Severity::Critical,
            ..RuleDefinition::default()
        };
        let json = serde_json::to_string(&definition).expect("规则应可序列化");
        let decoded: RuleDefinition = serde_json::from_str(&json).expect("规则应可反序列化");
        assert_eq!(decoded, definition);
    }
}
