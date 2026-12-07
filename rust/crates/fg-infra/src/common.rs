//! 三个后端共享的纯逻辑：对象键规范化、Stream 命名、Offset 映射与 DLQ 判定。
//!
//! 这些函数不依赖任何可选后端，因此默认构建（无 feature）也能被单元测试覆盖；
//! 涉及外部服务的集成测试统一用 `#[ignore]` + 环境变量门控。

use fg_contracts::ports::event_bus::Offset;

/// 规范化对象存储键。
///
/// 只接受相对路径形式的段（`a/b/c`），据此拒绝绝对路径、盘符与 `..` 越界；
/// 空段与 `.` 会被折叠，保证同一对象只有一种规范键。
pub fn normalize_object_key(key: &str) -> Result<String, String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err("对象键不能为空".to_string());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(format!("拒绝绝对路径: {key}"));
    }
    // Windows 盘符（如 `C:`）同样视为绝对路径，避免在跨平台装配时逃逸桶前缀。
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        return Err(format!("拒绝盘符路径: {key}"));
    }

    let mut segments: Vec<&str> = Vec::new();
    for segment in trimmed.split(['/', '\\']) {
        match segment {
            "" | "." => continue,
            ".." => return Err(format!("拒绝越界路径: {key}")),
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return Err("对象键不能为空".to_string());
    }
    Ok(segments.join("/"))
}

/// 主题名是否可作为 Redis Stream 键的一部分。
pub fn is_valid_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ':' | '/'))
}

/// 事件主题对应的 Stream 键：`{prefix}{topic}`。
pub fn stream_key(prefix: &str, topic: &str) -> String {
    format!("{prefix}{topic}")
}

/// 发布侧自增 offset 的计数键：`{prefix}offset.{topic}`。
pub fn offset_key(prefix: &str, topic: &str) -> String {
    format!("{prefix}offset.{topic}")
}

/// 死信 Stream 键：`{prefix}dlq.{topic}`。
pub fn dlq_key(prefix: &str, topic: &str) -> String {
    format!("{prefix}dlq.{topic}")
}

/// 消费者组名。
///
/// 显式传入时使用 `{prefix}{group}`；未指定时按主题生成稳定的默认组，
/// 避免每次订阅都创建新组导致重放起点漂移。
pub fn group_name(prefix: &str, topic: &str, group: Option<&str>) -> String {
    match group.map(str::trim).filter(|value| !value.is_empty()) {
        Some(name) => format!("{prefix}{name}"),
        None => format!("{prefix}{topic}.default"),
    }
}

/// 把端口 `Offset` 映射为 Redis Stream ID：`{offset}-0`。
///
/// 发布侧用 INCR 生成 offset 并显式指定该 ID，因此 Stream ID 的毫秒段
/// 就是端口 offset，重放时可直接按 ID 定位，无需额外的索引结构。
pub fn stream_id_for_offset(offset: u64) -> String {
    format!("{offset}-0")
}

/// 重放起点：`Offset(0)` 表示从头读取，否则使用开前缀 `(` 排除起点本身。
pub fn replay_start_id(from: Offset) -> String {
    if from.0 == 0 {
        "-".to_string()
    } else {
        format!("({}-0", from.0)
    }
}

/// 投递尝试次数是否已超过上限（超过才进入 DLQ）。
///
/// `max_deliveries == 0` 表示不启用死信，永远返回 `false`。
pub fn should_dead_letter(attempts: u32, max_deliveries: u32) -> bool {
    max_deliveries > 0 && attempts > max_deliveries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_key_normalizes_and_collapses() {
        assert_eq!(normalize_object_key("a//b/./c").unwrap(), "a/b/c");
        assert_eq!(normalize_object_key("a\\b\\c").unwrap(), "a/b/c");
        assert_eq!(normalize_object_key("  key.txt ").unwrap(), "key.txt");
    }

    #[test]
    fn object_key_rejects_escape() {
        assert!(normalize_object_key("").is_err());
        assert!(normalize_object_key("   ").is_err());
        assert!(normalize_object_key("/etc/passwd").is_err());
        assert!(normalize_object_key("../secret").is_err());
        assert!(normalize_object_key("a/../../b").is_err());
        assert!(normalize_object_key("C:/Windows").is_err());
    }

    #[test]
    fn stream_and_dlq_keys_are_namespaced() {
        assert_eq!(stream_key("fg:", "task.1.status"), "fg:task.1.status");
        assert_eq!(dlq_key("fg:", "task.1.status"), "fg:dlq.task.1.status");
        assert_eq!(
            offset_key("fg:", "task.1.status"),
            "fg:offset.task.1.status"
        );
        assert_eq!(
            group_name("fg:", "task.1.status", Some("workers")),
            "fg:workers"
        );
        assert_eq!(
            group_name("fg:", "task.1.status", None),
            "fg:task.1.status.default"
        );
    }

    #[test]
    fn offset_maps_to_stream_id() {
        assert_eq!(stream_id_for_offset(42), "42-0");
        assert_eq!(replay_start_id(Offset(0)), "-");
        assert_eq!(replay_start_id(Offset(7)), "(7-0");
    }

    #[test]
    fn dead_letter_threshold() {
        assert!(!should_dead_letter(1, 0));
        assert!(!should_dead_letter(5, 5));
        assert!(should_dead_letter(6, 5));
    }

    #[test]
    fn topic_validation_rejects_whitespace() {
        assert!(is_valid_topic("task.1.status"));
        assert!(!is_valid_topic(""));
        assert!(!is_valid_topic("task 1"));
    }
}
