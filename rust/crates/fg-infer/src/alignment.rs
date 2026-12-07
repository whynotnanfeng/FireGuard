//! 事件候选的时间/空间对齐与证据合成（开发计划 4.4 第二层：异构融合）。
//!
//! 对齐是纯函数：输入跨模态候选与对齐配置，输出按置信度降序、时间升序排列的
//! [`AlignedEvent`]。本模块不接触数据库、媒体管线或推理会话。
//!
//! 规则概览：
//! - 只在同一 `what.class_name` 内合并，不同类别永不合并；
//! - 时间：时间窗相交或间隔 ≤ `max_skew_ms` 视为同一次事件，簇窗口按并集生长，
//!   因此 A-B、B-C 相接时 A 与 C 也会被链式合并；
//! - 空间：双方都声明 `SpatialRef` 时，必须都允许融合（已配准或空间类型为 none）
//!   且坐标类型一致；任一方未配准默认拒绝合并，配置放开后降级为按时间合并并写入
//!   [`EvidenceKind::AlignmentNote`] 说明；
//! - 证据：按 `kind + payload + score` 近似去重，全部 `sources` 保留；
//! - 冲突：同类候选置信度相差悬殊时事件置信度取最大值，候选数如实计数。

use std::cmp::Ordering;
use std::collections::BTreeMap;

use fg_domain::candidate::{
    AlignedEvent, AlignmentConfig, EventCandidate, EventEvidence, EventWindow, EvidenceKind,
    StandardizedTarget,
};
use fg_domain::{Provenance, SpatialKind, SpatialRef};

/// 证据去重时判定分数“近似相等”的阈值。
const EVIDENCE_SCORE_EPSILON: f32 = 1e-3;

/// 未配准空间降级合并时写入证据的说明文本。
const UNREGISTERED_SPATIAL_NOTE: &str = "unregistered_spatial_merged_by_time";

/// 判断两路帧的 PTS 是否落在同一对齐窗口内。
///
/// 这是原媒体链路硬编码 `IR_MAX_SKEW_MS = 500` 的泛化入口：默认值来自
/// [`AlignmentConfig::default`]，需要按模态放宽/收紧时由调用方注入配置。
pub fn frames_within_skew(
    primary_pts_ms: i64,
    secondary_pts_ms: i64,
    config: &AlignmentConfig,
) -> bool {
    (primary_pts_ms - secondary_pts_ms).abs() <= config.max_skew_ms
}

/// 把跨模态候选对齐成事件。
///
/// 参数：
/// - `candidates`：已归一化的候选列表，顺序不影响结果；
/// - `config`：时间容忍窗口与配准要求。
///
/// 返回按置信度降序、时间升序稳定排序的事件列表；空输入返回空列表。
pub fn align_candidates(
    candidates: &[EventCandidate],
    config: &AlignmentConfig,
) -> Vec<AlignedEvent> {
    if candidates.is_empty() {
        return Vec::new();
    }

    // BTreeMap 保证类别分组顺序固定，输出排序仍以置信度为准。
    let mut groups: BTreeMap<&str, Vec<&EventCandidate>> = BTreeMap::new();
    for candidate in candidates {
        groups
            .entry(candidate.what.class_name.as_str())
            .or_default()
            .push(candidate);
    }

    let mut clusters: Vec<Cluster> = Vec::new();
    for mut group in groups.into_values() {
        group.sort_by(|a, b| candidate_order(a, b));
        for candidate in group {
            // 先收集所有可接纳该候选的簇；一个候选可桥接多个簇（链式时间窗）。
            let mut matched: Vec<(usize, Option<&'static str>)> = Vec::new();
            for (index, cluster) in clusters.iter().enumerate() {
                match candidate_join_decision(cluster, candidate, config) {
                    JoinDecision::Blocked => {}
                    JoinDecision::Join => matched.push((index, None)),
                    JoinDecision::JoinWithNote(note) => matched.push((index, Some(note))),
                }
            }

            let Some(&(first_index, first_note)) = matched.first() else {
                clusters.push(Cluster::from_candidate(candidate));
                continue;
            };
            clusters[first_index].absorb(candidate, first_note);

            // 从后往前合并被该候选桥接的其它簇，避免删除导致索引失效；
            // 只有空间仍兼容时才合并，防止桥接候选把不同坐标系混进同一事件。
            for &(index, note) in matched[1..].iter().rev() {
                let bridge_note =
                    match cluster_join_decision(&clusters[first_index], &clusters[index], config) {
                        JoinDecision::Blocked => continue,
                        JoinDecision::Join => None,
                        JoinDecision::JoinWithNote(note) => Some(note),
                    };
                let other = clusters.remove(index);
                clusters[first_index].merge_cluster(other, bridge_note.or(note));
            }
        }
    }

    let mut events: Vec<AlignedEvent> = clusters.into_iter().map(Cluster::into_event).collect();
    events.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.when.start_ms.cmp(&b.when.start_ms))
            .then_with(|| a.when.end_ms.cmp(&b.when.end_ms))
            .then_with(|| a.what.class_name.cmp(&b.what.class_name))
    });
    events
}

/// 单次合并的空间判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinDecision {
    /// 空间不兼容或未满足配准要求，拒绝合并。
    Blocked,
    /// 可以合并，无需附加说明。
    Join,
    /// 可以合并，但需要写入该说明（未配准空间降级）。
    JoinWithNote(&'static str),
}

/// 候选与已有簇能否合并。
fn candidate_join_decision(
    cluster: &Cluster,
    candidate: &EventCandidate,
    config: &AlignmentConfig,
) -> JoinDecision {
    // 不同类别永不合并，即使时间与空间完全一致。
    if cluster.what.class_name != candidate.what.class_name {
        return JoinDecision::Blocked;
    }
    if cluster.when.gap_ms(&candidate.when) > config.max_skew_ms {
        return JoinDecision::Blocked;
    }
    spatial_decision(cluster.where_.as_ref(), candidate.where_.as_ref(), config)
}

/// 两个簇能否合并（用于桥接候选触发的链式合并）。
fn cluster_join_decision(
    left: &Cluster,
    right: &Cluster,
    config: &AlignmentConfig,
) -> JoinDecision {
    if left.what.class_name != right.what.class_name {
        return JoinDecision::Blocked;
    }
    if left.when.gap_ms(&right.when) > config.max_skew_ms {
        return JoinDecision::Blocked;
    }
    spatial_decision(left.where_.as_ref(), right.where_.as_ref(), config)
}

/// 空间合并判定。
///
/// 只有双方都声明空间引用时才需要校验配准与坐标类型；缺少空间信息的候选
/// （音频、传感器、纯分类）不携带坐标，不构成跨模态坐标冲突。
fn spatial_decision(
    left: Option<&SpatialRef>,
    right: Option<&SpatialRef>,
    config: &AlignmentConfig,
) -> JoinDecision {
    let (Some(left), Some(right)) = (left, right) else {
        return JoinDecision::Join;
    };
    // 空间类型为 none 表示“无空间信息”，不参与坐标对齐，也不受配准约束。
    if left.kind == SpatialKind::None || right.kind == SpatialKind::None {
        return JoinDecision::Join;
    }
    if left.allows_fusion() && right.allows_fusion() {
        return if left.kind == right.kind {
            JoinDecision::Join
        } else {
            // 不同坐标系需要显式变换矩阵，当前不自动投影，拒绝合并。
            JoinDecision::Blocked
        };
    }
    if config.require_registered_spatial {
        JoinDecision::Blocked
    } else {
        JoinDecision::JoinWithNote(UNREGISTERED_SPATIAL_NOTE)
    }
}

/// 排序键：时间升序 → 置信度降序 → 类别索引 → 空间类型，保证输入顺序无关。
fn candidate_order(a: &EventCandidate, b: &EventCandidate) -> Ordering {
    a.when
        .start_ms
        .cmp(&b.when.start_ms)
        .then_with(|| a.when.end_ms.cmp(&b.when.end_ms))
        .then_with(|| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| a.what.class_id.cmp(&b.what.class_id))
        .then_with(|| spatial_rank(a.where_.as_ref()).cmp(&spatial_rank(b.where_.as_ref())))
}

/// 空间引用的稳定排序键：类型 → 是否配准 → 宽 → 高；缺省空间排最后。
fn spatial_rank(spatial: Option<&SpatialRef>) -> (u8, u8, u32, u32) {
    match spatial {
        None => (u8::MAX, 0, 0, 0),
        Some(spatial) => {
            let kind = match spatial.kind {
                SpatialKind::ImagePx => 0,
                SpatialKind::Normalized => 1,
                SpatialKind::World => 2,
                SpatialKind::None => 3,
            };
            (
                kind,
                u8::from(spatial.is_registered()),
                spatial.width.unwrap_or(0),
                spatial.height.unwrap_or(0),
            )
        }
    }
}

/// 对齐过程中的候选簇。
struct Cluster {
    what: StandardizedTarget,
    when: EventWindow,
    where_: Option<SpatialRef>,
    confidence: f32,
    evidence: Vec<EventEvidence>,
    sources: Vec<Provenance>,
    candidate_count: u32,
}

impl Cluster {
    fn from_candidate(candidate: &EventCandidate) -> Self {
        Self {
            what: candidate.what.clone(),
            when: candidate.when,
            where_: candidate.where_.clone(),
            confidence: candidate.confidence,
            evidence: candidate.evidence.clone(),
            sources: candidate.sources.clone(),
            candidate_count: 1,
        }
    }

    /// 吸收一个候选；`note` 为空间降级说明（如有）。
    fn absorb(&mut self, candidate: &EventCandidate, note: Option<&'static str>) {
        self.when = self.when.union(&candidate.when);
        // 类别索引只在已知时补齐，不覆盖已有的确定值。
        if self.what.class_id.is_none() {
            self.what.class_id = candidate.what.class_id;
        }
        if self.where_.is_none() {
            self.where_ = candidate.where_.clone();
        }
        self.confidence = self.confidence.max(candidate.confidence);
        self.evidence.extend(candidate.evidence.iter().cloned());
        self.sources.extend(candidate.sources.iter().cloned());
        self.candidate_count += 1;
        if let Some(note) = note {
            self.push_note(note);
        }
    }

    /// 合并另一个簇；候选数累加，置信度取最大值。
    fn merge_cluster(&mut self, other: Cluster, note: Option<&'static str>) {
        self.when = self.when.union(&other.when);
        if self.what.class_id.is_none() {
            self.what.class_id = other.what.class_id;
        }
        if self.where_.is_none() {
            self.where_ = other.where_;
        }
        self.confidence = self.confidence.max(other.confidence);
        self.evidence.extend(other.evidence);
        self.sources.extend(other.sources);
        self.candidate_count += other.candidate_count;
        if let Some(note) = note {
            self.push_note(note);
        }
    }

    fn push_note(&mut self, note: &'static str) {
        self.evidence.push(EventEvidence {
            kind: EvidenceKind::AlignmentNote,
            score: 1.0,
            payload: Some(note.to_string()),
        });
    }

    fn into_event(self) -> AlignedEvent {
        AlignedEvent {
            what: self.what,
            when: self.when,
            where_: self.where_,
            confidence: self.confidence,
            evidence: dedup_evidence(self.evidence),
            sources: sorted_sources(self.sources),
            candidate_count: self.candidate_count,
        }
    }
}

/// 证据按 kind/payload/score 近似去重；先排序保证输出与输入顺序无关。
fn dedup_evidence(mut items: Vec<EventEvidence>) -> Vec<EventEvidence> {
    items.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.payload.cmp(&b.payload))
            .then_with(|| a.score.partial_cmp(&b.score).unwrap_or(Ordering::Equal))
    });
    let mut deduped: Vec<EventEvidence> = Vec::with_capacity(items.len());
    for item in items {
        let duplicate = deduped.last().is_some_and(|prev| {
            prev.kind == item.kind
                && prev.payload == item.payload
                && (prev.score - item.score).abs() < EVIDENCE_SCORE_EPSILON
        });
        if !duplicate {
            deduped.push(item);
        }
    }
    deduped
}

/// 溯源全部保留，仅按稳定键排序以便审计与测试。
fn sorted_sources(mut sources: Vec<Provenance>) -> Vec<Provenance> {
    sources.sort_by(|a, b| {
        a.model_id
            .cmp(&b.model_id)
            .then_with(|| a.run_id.cmp(&b.run_id))
            .then_with(|| a.model_version.cmp(&b.model_version))
            .then_with(|| a.modality.cmp(&b.modality))
    });
    sources
}

#[cfg(test)]
mod tests {
    use super::*;
    use fg_domain::candidate::DEFAULT_MAX_SKEW_MS;
    use fg_domain::provenance::BackendKind;
    use fg_domain::spatial::{Registration, RegistrationInfo};

    fn registered_px() -> SpatialRef {
        SpatialRef {
            kind: SpatialKind::ImagePx,
            width: Some(640),
            height: Some(480),
            registration: Some(Registration::Calibrated(RegistrationInfo {
                method: "manual_homography".to_string(),
                transform: None,
                residual_px: Some(1.0),
                calibrated_at_ms: None,
            })),
        }
    }

    fn unregistered_px() -> SpatialRef {
        SpatialRef {
            kind: SpatialKind::ImagePx,
            width: Some(640),
            height: Some(480),
            registration: Some(Registration::Unregistered),
        }
    }

    fn registered_world() -> SpatialRef {
        SpatialRef {
            kind: SpatialKind::World,
            width: None,
            height: None,
            registration: Some(Registration::Calibrated(RegistrationInfo {
                method: "ground_truth".to_string(),
                transform: None,
                residual_px: None,
                calibrated_at_ms: None,
            })),
        }
    }

    fn provenance(model: &str, modality: &str, run: &str) -> Provenance {
        Provenance {
            model_id: model.to_string(),
            model_version: "1.0".to_string(),
            modality: modality.to_string(),
            backend: BackendKind::InProcess,
            run_id: run.to_string(),
            latency_ms: 1.0,
            worker_id: None,
        }
    }

    fn candidate(class_name: &str, start_ms: i64, end_ms: i64, confidence: f32) -> EventCandidate {
        EventCandidate::new(
            StandardizedTarget::new(class_name),
            EventWindow::new(start_ms, end_ms),
            confidence,
        )
    }

    fn with_spatial(mut candidate: EventCandidate, spatial: SpatialRef) -> EventCandidate {
        candidate.where_ = Some(spatial);
        candidate
    }

    #[test]
    fn different_sampling_rates_merge_within_skew() {
        // 视频 15fps ≈ 66.7ms、音频 16kHz ≈ 0.0625ms、传感器 1Hz = 1000ms。
        let video = with_spatial(candidate("fire", 0, 66, 0.8), registered_px());
        let audio = with_spatial(candidate("fire", 66, 67, 0.5), registered_px());
        let sensor = EventCandidate {
            evidence: vec![EventEvidence {
                kind: EvidenceKind::SensorReading,
                score: 0.6,
                payload: Some("temp=45.2".to_string()),
            }],
            ..candidate("fire", 500, 1500, 0.6)
        };

        let events = align_candidates(&[video, audio, sensor], &AlignmentConfig::default());
        assert_eq!(events.len(), 1, "间隔 433ms ≤ 500ms 应链式合并");
        assert_eq!(events[0].candidate_count, 3);
        assert_eq!(events[0].when, EventWindow::new(0, 1500));
    }

    #[test]
    fn different_sampling_rates_beyond_skew_are_rejected() {
        let video = candidate("fire", 0, 66, 0.8);
        let audio = candidate("fire", 600, 601, 0.5); // 间隔 534ms > 500ms
        let sensor = candidate("fire", 2000, 3000, 0.6); // 间隔 1399ms
        let events = align_candidates(&[video, audio, sensor], &AlignmentConfig::default());
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|event| event.candidate_count == 1));
    }

    #[test]
    fn chain_windows_merge_into_single_event() {
        let config = AlignmentConfig::new(5, true);
        let a = candidate("fire", 0, 100, 0.7);
        let b = candidate("fire", 95, 200, 0.8);
        let c = candidate("fire", 190, 300, 0.6);
        let events = align_candidates(&[c, a, b], &config);
        assert_eq!(events.len(), 1, "A-B、B-C 相接应链式合并");
        assert_eq!(events[0].candidate_count, 3);
        assert_eq!(events[0].when, EventWindow::new(0, 300));

        // 去掉中间候选后 A 与 C 间隔 90ms > 5ms，必须保持两个事件。
        let a_only = candidate("fire", 0, 100, 0.7);
        let c_only = candidate("fire", 190, 300, 0.6);
        assert_eq!(align_candidates(&[a_only, c_only], &config).len(), 2);
    }

    #[test]
    fn unregistered_spatial_is_rejected_by_default() {
        let left = with_spatial(candidate("fire", 0, 100, 0.8), unregistered_px());
        let right = with_spatial(candidate("fire", 0, 100, 0.7), unregistered_px());
        let events = align_candidates(&[left, right], &AlignmentConfig::default());
        assert_eq!(events.len(), 2, "未配准空间默认不得合并");
    }

    #[test]
    fn unregistered_spatial_merges_by_time_when_relaxed() {
        let left = with_spatial(candidate("fire", 0, 100, 0.8), unregistered_px());
        let right = with_spatial(candidate("fire", 0, 100, 0.7), unregistered_px());
        let config = AlignmentConfig::new(DEFAULT_MAX_SKEW_MS, false);
        let events = align_candidates(&[left, right], &config);

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].candidate_count, 2);
        assert!(
            events[0].evidence.iter().any(|evidence| {
                evidence.kind == EvidenceKind::AlignmentNote
                    && evidence.payload.as_deref() == Some(UNREGISTERED_SPATIAL_NOTE)
            }),
            "降级合并必须留下说明性证据"
        );
    }

    #[test]
    fn registered_same_kind_spatial_merges() {
        let left = with_spatial(candidate("fire", 0, 100, 0.8), registered_px());
        let right = with_spatial(candidate("fire", 50, 150, 0.7), registered_px());
        let events = align_candidates(&[left, right], &AlignmentConfig::default());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].candidate_count, 2);
    }

    #[test]
    fn incompatible_spatial_kinds_stay_separate() {
        let image = with_spatial(candidate("fire", 0, 100, 0.8), registered_px());
        let world = with_spatial(candidate("fire", 0, 100, 0.7), registered_world());
        let events = align_candidates(&[image, world], &AlignmentConfig::default());
        assert_eq!(events.len(), 2, "像素与世界坐标需显式变换，不得直接合并");
    }

    #[test]
    fn missing_spatial_side_merges_by_time() {
        let image = with_spatial(candidate("fire", 0, 100, 0.8), registered_px());
        let audio = candidate("fire", 60, 120, 0.6);
        let events = align_candidates(&[image, audio], &AlignmentConfig::default());
        assert_eq!(events.len(), 1);
        assert!(events[0].where_.is_some(), "应保留已有的空间引用");
    }

    #[test]
    fn evidence_is_deduplicated_and_all_sources_kept() {
        let mut left = with_spatial(candidate("fire", 0, 100, 0.8), registered_px());
        left.evidence.push(EventEvidence {
            kind: EvidenceKind::ModelScore,
            score: 0.8,
            payload: Some("yolo:fire".to_string()),
        });
        left.sources.push(provenance("model-a", "rgb", "run-1"));

        let mut right = with_spatial(candidate("fire", 0, 100, 0.7), registered_px());
        right.evidence.push(EventEvidence {
            kind: EvidenceKind::ModelScore,
            score: 0.8,
            payload: Some("yolo:fire".to_string()),
        });
        right.evidence.push(EventEvidence {
            kind: EvidenceKind::DetectionBox,
            score: 0.7,
            payload: Some("0,0,10,10".to_string()),
        });
        right.sources.push(provenance("model-b", "ir", "run-2"));

        let events = align_candidates(&[left, right], &AlignmentConfig::default());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].candidate_count, 2);
        assert_eq!(events[0].evidence.len(), 2, "完全相同的证据应去重");
        assert_eq!(events[0].sources.len(), 2, "sources 必须全部保留");
        assert_eq!(events[0].sources[0].model_id, "model-a");
        assert_eq!(events[0].sources[1].model_id, "model-b");
    }

    #[test]
    fn different_classes_never_merge() {
        let fire = with_spatial(candidate("fire", 0, 100, 0.8), registered_px());
        let smoke = with_spatial(candidate("smoke", 0, 100, 0.7), registered_px());
        let events = align_candidates(&[fire, smoke], &AlignmentConfig::default());
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn confidence_conflict_keeps_max_and_counts_all() {
        let strong = with_spatial(candidate("fire", 0, 100, 0.95), registered_px());
        let weak = with_spatial(candidate("fire", 10, 110, 0.2), registered_px());
        let events = align_candidates(&[weak, strong], &AlignmentConfig::default());
        assert_eq!(events.len(), 1);
        assert!((events[0].confidence - 0.95).abs() < 1e-6);
        assert_eq!(events[0].candidate_count, 2, "低置信候选也要如实计数");
    }

    #[test]
    fn output_sorted_by_confidence_then_time() {
        let low = with_spatial(candidate("fire", 0, 100, 0.5), registered_px());
        let high = with_spatial(candidate("smoke", 2000, 2100, 0.9), registered_px());
        let mid = with_spatial(candidate("fire", 1000, 1100, 0.7), registered_px());
        let events = align_candidates(&[low, high, mid], &AlignmentConfig::default());

        let ordered: Vec<(&str, i64)> = events
            .iter()
            .map(|event| (event.what.class_name.as_str(), event.when.start_ms))
            .collect();
        assert_eq!(ordered, vec![("smoke", 2000), ("fire", 1000), ("fire", 0)]);
    }

    #[test]
    fn alignment_is_deterministic_under_input_shuffle() {
        let mut first = with_spatial(candidate("fire", 0, 100, 0.6), registered_px());
        first
            .evidence
            .push(EventEvidence::new(EvidenceKind::ModelScore, 0.6));
        first.sources.push(provenance("model-a", "rgb", "run-1"));

        let mut second = with_spatial(candidate("fire", 90, 200, 0.8), registered_px());
        second
            .evidence
            .push(EventEvidence::new(EvidenceKind::ModelScore, 0.8));
        second.sources.push(provenance("model-b", "ir", "run-2"));

        let smoke = with_spatial(candidate("smoke", 0, 100, 0.9), registered_px());
        let far = with_spatial(candidate("fire", 5000, 5100, 0.5), registered_px());

        let forward = align_candidates(
            &[first.clone(), second.clone(), smoke.clone(), far.clone()],
            &AlignmentConfig::default(),
        );
        let reversed = align_candidates(&[far, smoke, second, first], &AlignmentConfig::default());
        assert_eq!(forward, reversed, "结果不得依赖输入顺序");
    }

    #[test]
    fn frames_within_skew_uses_injected_config() {
        let default = AlignmentConfig::default();
        assert!(frames_within_skew(1000, 1500, &default));
        assert!(!frames_within_skew(1000, 1501, &default));

        let relaxed = AlignmentConfig::new(1000, true);
        assert!(frames_within_skew(1000, 2000, &relaxed));
        assert!(!frames_within_skew(2000, 1000 - 1, &relaxed));
    }
}
