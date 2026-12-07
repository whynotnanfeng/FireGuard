//! 规则 → 告警 → 持久化 的端到端管线测试（M5-01 / M5-02）。
//!
//! 不依赖 HTTP 与媒体链路：用临时 SQLite 装配仓储，验证规则从库中读取、
//! 求值命中、告警去重合并、升级/自动解决后能原样回读。

use fg_app::alerts::{Alert, AlertAction, AlertConfig, AlertManager};
use fg_app::rules::{DetectionSnapshot, RuleDefinition, RuleEngine, SnapshotTarget};
use fg_contracts::events::Severity;
use fg_store::repo::{AlertRecord, AlertRepository, RuleRecord, RuleRepository};

async fn temp_pool(dir: &tempfile::TempDir) -> fg_store::DbPool {
    fg_store::db::init_pool(&dir.path().join("pipeline.db"))
        .await
        .expect("初始化测试数据库")
}

fn rule() -> RuleDefinition {
    RuleDefinition {
        id: "r-fire".into(),
        name: "火焰告警".into(),
        enabled: true,
        min_count: Some(1),
        debounce_ms: 5_000,
        escalate_after_ms: Some(1_000),
        severity: Severity::Warning,
        ..RuleDefinition::default()
    }
}

fn snapshot(at_ms: i64) -> DetectionSnapshot {
    DetectionSnapshot::new(
        "task-1",
        at_ms,
        vec![SnapshotTarget::new(1, "fire", 0.9, (10.0, 10.0), 0, at_ms)],
    )
}

/// 与 `engine::stream::alert_record` 保持同口径的持久化映射。
fn to_record(alert: &Alert) -> AlertRecord {
    AlertRecord {
        id: alert.id.clone(),
        dedupe_key: alert.dedupe_key.clone(),
        rule_id: alert.rule_id.clone(),
        task_id: alert.task_id.clone(),
        severity: match alert.severity {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Critical => "critical",
        }
        .to_string(),
        status: match alert.status {
            fg_app::alerts::AlertStatus::New => "new",
            fg_app::alerts::AlertStatus::Acked => "acked",
            fg_app::alerts::AlertStatus::Investigating => "investigating",
            fg_app::alerts::AlertStatus::Resolved => "resolved",
        }
        .to_string(),
        created_at_ms: alert.created_at_ms,
        updated_at_ms: alert.updated_at_ms,
        escalation_level: i64::from(alert.escalation_level),
        hit_count: alert.hit_count as i64,
        evidence_json: serde_json::to_string(&alert.evidence).expect("证据可序列化"),
        acked_by: alert.acked_by.clone().unwrap_or_default(),
        resolved_at_ms: alert.resolved_at_ms.unwrap_or(0),
    }
}

#[tokio::test]
async fn rule_hit_becomes_persisted_alert() {
    let dir = tempfile::tempdir().expect("创建临时目录");
    let pool = temp_pool(&dir).await;
    let rules = RuleRepository::new(pool.clone());
    let alerts = AlertRepository::new(pool);

    let definition = rule();
    let config_json = serde_json::to_string(&definition).expect("规则可序列化");
    rules
        .upsert(&RuleRecord {
            id: &definition.id,
            name: &definition.name,
            enabled: true,
            config_json: &config_json,
        })
        .await
        .expect("写入规则");

    // 从库中读回规则并构建引擎，模拟流会话启动时的加载路径。
    let rows = rules.list(true).await.expect("读取启用规则");
    assert_eq!(rows.len(), 1);
    let loaded: RuleDefinition =
        serde_json::from_str(&rows[0].config_json).expect("规则可反序列化");
    let mut engine = RuleEngine::new(vec![loaded]);
    let mut manager = AlertManager::new(AlertConfig::default());

    let hits = engine.evaluate(&snapshot(1_000));
    assert_eq!(hits.len(), 1, "第一次命中应触发生效规则");
    let created = match manager.ingest(&hits[0], 1_000) {
        AlertAction::Created(alert) => alert,
        other => panic!("应新建告警: {other:?}"),
    };
    assert_eq!(created.status, fg_app::alerts::AlertStatus::New);
    alerts
        .upsert(&to_record(&created))
        .await
        .expect("持久化新建告警");

    // 去抖窗口内再次命中：合并 hit_count，不新建。
    let hits = engine.evaluate(&snapshot(2_000));
    assert!(hits.is_empty(), "去抖窗口内不应重复命中");
    // 直接合并一次验证 hit_count 更新与覆盖写入。
    match manager.ingest(&hits_for_merge(), 2_500) {
        AlertAction::Merged(alert) => {
            assert_eq!(alert.id, created.id);
            assert_eq!(alert.hit_count, 2);
            alerts.upsert(&to_record(&alert)).await.expect("更新告警");
        }
        other => panic!("应合并到同一告警: {other:?}"),
    }

    let stored = alerts
        .get(&created.id)
        .await
        .expect("读取告警")
        .expect("告警存在");
    assert_eq!(stored.hit_count, 2);
    assert_eq!(stored.status, "new");
    assert_eq!(stored.severity, "warning");
    assert_eq!(stored.created_at_ms, 1_000, "创建时间保持首值");
    assert_eq!(stored.updated_at_ms, 2_500);

    // 升级：60s 后提升一级并持久化。
    let escalated = manager.escalate(70_000);
    assert_eq!(escalated.len(), 1);
    for action in escalated {
        alerts
            .upsert(&to_record(action.alert()))
            .await
            .expect("持久化升级");
    }
    let stored = alerts.get(&created.id).await.expect("读取告警").unwrap();
    assert_eq!(stored.escalation_level, 1);
    assert_eq!(stored.severity, "critical");

    // 自动解决：目标消失后写入原因并持久化。
    let resolved = manager
        .resolve_with_reason(&created.id, "目标已消失 60s", 130_000)
        .expect("自动解决");
    alerts
        .upsert(&to_record(&resolved))
        .await
        .expect("持久化解决");
    let stored = alerts.get(&created.id).await.expect("读取告警").unwrap();
    assert_eq!(stored.status, "resolved");
    assert_eq!(stored.resolved_at_ms, 130_000);
    assert!(stored.evidence_json.contains("auto_resolve"));
}

/// 构造一次不再被去抖抑制的命中，用于合并计数。
fn hits_for_merge() -> fg_app::rules::RuleHit {
    fg_app::rules::RuleHit {
        rule_id: "r-fire".into(),
        rule_name: "火焰告警".into(),
        task_id: "task-1".into(),
        at_ms: 2_500,
        severity: Severity::Warning,
        escalated: false,
        classes: vec!["fire".into()],
        track_ids: vec![1],
        evidence: vec!["track=1 class=fire".into()],
    }
}
