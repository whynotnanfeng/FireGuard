//! 时间工具。
//!
//! 存储统一为 UTC epoch 毫秒（`i64`），API 输出统一为带 `+08:00` 与毫秒的
//! ISO8601（[`ms_to_iso`]）。旧库里的"无偏移北京时间"字符串只在迁移
//! （[`parse_dt`]）与内部日志中使用，不再作为 API 格式。

use chrono::{Duration, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

pub fn beijing_offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).unwrap()
}

/// 北京时间（naive），仅用于把旧字符串/日志时间转成展示值。
pub fn now_beijing() -> NaiveDateTime {
    Utc::now().naive_utc() + Duration::hours(8)
}

/// 旧库时间列格式（`YYYY-MM-DD HH:MM:SS.ffffff`）。
///
/// 迁移元数据（`schema_migrations.applied_at`）仍是 TEXT；业务时间列已改为
/// INTEGER epoch 毫秒，新代码应优先使用 [`now_epoch_ms`]。
pub fn fmt_db(dt: NaiveDateTime) -> String {
    dt.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

/// 把北京时间的 naive 值格式化为统一 API 格式（带 `+08:00` 与毫秒）。
///
/// 保留该函数是为了兼容仍持有 `NaiveDateTime` 的调用方；新代码应直接用
/// [`ms_to_iso`]。它不再输出"无偏移"的旧格式，因此不会造成两种 ISO 并存。
pub fn fmt_iso(dt: NaiveDateTime) -> String {
    ms_to_iso(naive_to_epoch_ms(dt))
}

/// 解析旧库时间字符串，兼容空格/`T` 分隔与不带毫秒的旧数据。
pub fn parse_dt(raw: &str) -> Option<NaiveDateTime> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let cleaned = text.trim_end_matches('Z');
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        // 带时区偏移的字符串先截断到秒之前的本地部分
        let candidate = if let Some(idx) = cleaned.rfind(['+', 'Z']) {
            if idx > 10 {
                &cleaned[..idx]
            } else {
                cleaned
            }
        } else {
            cleaned
        };
        if let Ok(dt) = NaiveDateTime::parse_from_str(candidate, fmt) {
            return Some(dt);
        }
    }
    None
}

pub fn ms_to_iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000) as u32;
    match Utc.timestamp_opt(secs, millis * 1_000_000) {
        chrono::LocalResult::Single(dt) => dt
            .with_timezone(&beijing_offset())
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, false),
        _ => String::new(),
    }
}

pub fn now_epoch_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub fn naive_to_epoch_ms(dt: NaiveDateTime) -> i64 {
    beijing_offset()
        .from_local_datetime(&dt)
        .single()
        .map(|d| d.timestamp_millis())
        .unwrap_or_else(now_epoch_ms)
}

pub fn epoch_ms_to_beijing_naive(ms: i64) -> NaiveDateTime {
    match Utc.timestamp_opt(
        ms.div_euclid(1000),
        (ms.rem_euclid(1000) * 1_000_000) as u32,
    ) {
        chrono::LocalResult::Single(dt) => dt.naive_utc() + Duration::hours(8),
        _ => now_beijing(),
    }
}

/// 把 API 查询参数里的时间统一解析为 epoch 毫秒。
///
/// 支持：
/// - epoch 毫秒（13 位）或 epoch 秒（10 位，自动 ×1000）；
/// - RFC3339 / ISO8601（`2026-01-01T00:00:00Z`、`+08:00`）；
/// - 旧的无偏移北京时间字符串（按 `+08:00` 解释）。
///
/// 空串或非法值返回 `None`，由调用方决定是否忽略该过滤条件。
pub fn parse_epoch_ms(raw: &str) -> Option<i64> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(value) = text.parse::<i64>() {
        // 10 位秒与 13 位毫秒都接受；负数按毫秒处理。
        return Some(if value.abs() < 1_000_000_000_000 {
            value.saturating_mul(1000)
        } else {
            value
        });
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(dt.timestamp_millis());
    }
    parse_dt(text).map(naive_to_epoch_ms)
}

/// 推理结果的时间锚点。
///
/// `media_pts_ms` 与 `abs_ms` 必须来自同一条媒体时间线：前者是会话内位置，
/// 后者是首帧锚定的 UTC epoch 毫秒。历史回放按 `media_pts_ms` 对齐，
/// 跨进程审计按 `abs_ms` 对齐，两者不得混用。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TimeAnchor {
    pub media_pts_ms: i64,
    pub abs_ms: i64,
    /// 数据采样率（音频 16000、传感器 1 等）；视频帧可缺省。
    #[serde(default)]
    pub sample_rate_hz: Option<f64>,
    /// 该结果覆盖的时间窗长度（毫秒），用于跨采样率对齐。
    #[serde(default)]
    pub window_ms: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sqlite_and_iso_formats() {
        assert!(parse_dt("2026-11-10 18:00:00.123456").is_some());
        assert!(parse_dt("2026-11-10T18:00:00.123456").is_some());
        assert!(parse_dt("2026-11-10 18:00:00").is_some());
        assert!(parse_dt("").is_none());
    }

    #[test]
    fn epoch_roundtrip_is_stable() {
        let dt = now_beijing();
        let ms = naive_to_epoch_ms(dt);
        let back = epoch_ms_to_beijing_naive(ms);
        assert!((dt - back).num_milliseconds().abs() <= 1);
    }

    #[test]
    fn ms_to_iso_uses_plus_eight() {
        let iso = ms_to_iso(naive_to_epoch_ms(
            parse_dt("2026-11-10 18:00:00.000000").unwrap(),
        ));
        assert!(iso.ends_with("+08:00"), "unexpected iso: {iso}");
    }

    #[test]
    fn parse_epoch_ms_accepts_ms_rfc3339_and_legacy() {
        // 旧的无偏移北京时间：2026-01-01 08:00:00 +08:00 == 2026-01-01T00:00:00Z
        assert_eq!(
            parse_epoch_ms("2026-01-01 08:00:00"),
            Some(1_767_225_600_000)
        );
        assert_eq!(
            parse_epoch_ms("2026-01-01T00:00:00.000Z"),
            Some(1_767_225_600_000)
        );
        assert_eq!(
            parse_epoch_ms("2026-01-01T08:00:00.000+08:00"),
            Some(1_767_225_600_000)
        );
        assert_eq!(parse_epoch_ms("1767225600000"), Some(1_767_225_600_000));
        assert_eq!(parse_epoch_ms("1767225600"), Some(1_767_225_600_000));
        assert_eq!(parse_epoch_ms(""), None);
        assert_eq!(parse_epoch_ms("not-a-time"), None);
    }

    #[test]
    fn fmt_iso_is_canonical_with_offset() {
        let dt = parse_dt("2026-11-10 18:00:00").unwrap();
        assert_eq!(fmt_iso(dt), ms_to_iso(naive_to_epoch_ms(dt)));
        assert!(fmt_iso(dt).ends_with("+08:00"));
    }
}
