//! 时间基回归：迁移自 `docs/reference/test-scenarios-migration.md` 的 `test_time_base.py`（5 个场景）。
//!
//! 本文件放在 `fg-media/tests` 下，但被测对象是 fg-media 的依赖 `fg-domain::time`
//! （媒体时间基与 API 时间输出的唯一实现）。只使用公开函数，不依赖数据库/FFmpeg/ONNX。
//!
//! 覆盖状态：
//! - `test_legacy_naive_time_is_interpreted_as_beijing`：已迁移
//! - `test_abs_ms_wins_over_detected_at`：**未覆盖**。优先级判定在 `fg-server` 的
//!   `record_abs_ms`（`pub(crate)`），不在本 crate 的公开面上；需在 fg-server 侧补测试。
//! - `test_iso_always_carries_explicit_offset`：已迁移
//! - `test_iso_from_abs_ms_round_trips`：已迁移
//! - `test_media_pts_is_preserved_for_frame_alignment`：已迁移（序列化往返）

use chrono::{DateTime, Utc};

use fg_domain::time::{
    epoch_ms_to_beijing_naive, fmt_db, ms_to_iso, naive_to_epoch_ms, parse_dt, TimeAnchor,
};

/// 2026-01-01T14:23:00+08:00 对应的 UTC epoch 毫秒（06:23:00Z）。
const BEIJING_1423_MS: i64 = 1_767_248_580_000;

#[test]
fn legacy_naive_time_is_interpreted_as_beijing() {
    // 旧库把时间存成无时区的北京墙上时间，解析时必须固定按 +08:00 解释，
    // 不能受宿主时区影响。
    let naive = parse_dt("2026-01-01 14:23:00").expect("旧格式必须可解析");
    let ms = naive_to_epoch_ms(naive);
    assert_eq!(ms, BEIJING_1423_MS);

    let utc = DateTime::<Utc>::from_timestamp_millis(ms).expect("epoch 合法");
    assert_eq!(
        utc.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "2026-01-01T06:23:00Z"
    );
    // 回写数据库仍是北京时间墙上时间。
    assert_eq!(
        fmt_db(epoch_ms_to_beijing_naive(ms)),
        "2026-01-01 14:23:00.000000"
    );
}

#[test]
fn iso_always_carries_explicit_offset() {
    for ms in [0, BEIJING_1423_MS, 1_700_000_000_123] {
        let iso = ms_to_iso(ms);
        assert!(
            iso.ends_with("+08:00"),
            "ISO 必须带显式 +08:00 偏移（避免换时区机器后漂移）: {iso}"
        );
    }
}

#[test]
fn iso_from_abs_ms_round_trips() {
    let ms = BEIJING_1423_MS + 123;
    let iso = ms_to_iso(ms);
    let parsed = DateTime::parse_from_rfc3339(&iso).expect("ISO 必须可被标准解析器读取");
    assert_eq!(parsed.timestamp_millis(), ms);
    assert_eq!(parsed.offset().local_minus_utc(), 8 * 3600);

    // 无毫秒的整秒也要保留秒级精度。
    let whole = ms_to_iso(1_700_000_000_000);
    let parsed = DateTime::parse_from_rfc3339(&whole).expect("ISO 必须可解析");
    assert_eq!(parsed.timestamp_millis(), 1_700_000_000_000);
}

#[test]
fn media_pts_is_preserved_for_frame_alignment() {
    let anchor = TimeAnchor {
        media_pts_ms: 1_234,
        abs_ms: BEIJING_1423_MS,
        sample_rate_hz: None,
        window_ms: None,
    };
    let json = serde_json::to_string(&anchor).expect("序列化失败");
    let back: TimeAnchor = serde_json::from_str(&json).expect("反序列化失败");
    assert_eq!(back.media_pts_ms, 1_234, "历史回放依赖 media_pts_ms 对齐");
    assert_eq!(back.abs_ms, BEIJING_1423_MS);

    // 旧数据可能只有时间锚点两个必填字段，缺省可选字段必须可读。
    let legacy: TimeAnchor =
        serde_json::from_str(r#"{"media_pts_ms": 777, "abs_ms": 1767248580000}"#)
            .expect("缺省字段必须可读");
    assert_eq!(legacy.media_pts_ms, 777);
    assert_eq!(legacy.sample_rate_hz, None);
}
