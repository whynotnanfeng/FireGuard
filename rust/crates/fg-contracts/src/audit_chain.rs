//! 审计哈希链（M5-04）：不可篡改审计记录的最小契约。
//!
//! 字段口径（与 `audit_logs` 一一对应，见 `fg-store::audit::AuditEntry`）：
//! `id`、`occurred_at_ms`、`user_id`、`username`、`action`、`resource`、`detail`、
//! `ip`、`result`。条目先按 `AUDIT_FIELDS` 的固定顺序序列化为规范 JSON，再做
//! SHA-256，保证同一内容在任何键序/平台下摘要一致。
//!
//! 哈希域分隔：所有摘要都混入 [`HASH_DOMAIN`]（`fg-audit-v1`）与用途标签
//! （`entry` / `link`），避免同字节串在不同用途间发生碰撞。
//!
//! 迁移建议：`audit_logs` 增加可空列 `seq`（链内序号，从 0 开始）、`prev_hash`、
//! `hash`；新记录写链，历史记录可批量补链（按 `occurred_at_ms, id` 排序）后标记
//! `chain_version`。校验时按 `seq` 升序取连续区间。
//!
//! 与保留期 / GDPR 的关系：审计留存按等保常见 ≥180 天配置，清理只能从链尾按整段
//! 删除并保留最后一条的 `hash` 作为新的锚点（或把锚点写到独立的只追加存储）；
//! 禁止从中间删除记录，否则链断裂。GDPR 的删除请求应通过"加密粉碎"（每用户密钥
//! 删除）实现，哈希链与序号保留，既满足可验证性又不泄露个人信息。
//!
//! 本模块不依赖 `fg-store`：调用方把审计条目映射为 [`AuditEntryLike`]（内置
//! `serde_json::Value` 实现）。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 哈希域分隔前缀，防止与其他 SHA-256 用途发生碰撞。
pub const HASH_DOMAIN: &str = "fg-audit-v1";

/// 创世前序哈希（全 0，64 个十六进制字符）。
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// 审计条目参与哈希的字段及固定顺序。
pub const AUDIT_FIELDS: [&str; 9] = [
    "id",
    "occurred_at_ms",
    "user_id",
    "username",
    "action",
    "resource",
    "detail",
    "ip",
    "result",
];

/// 审计条目可进入哈希链的最小视图。
pub trait AuditEntryLike {
    /// 按固定字段顺序返回规范化 JSON（缺字段补 `null`）。
    fn canonical_json(&self) -> String;
}

/// 链上一条记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLink {
    /// 链内序号，从 0 开始且连续。
    pub seq: u64,
    /// 上一条记录的 `hash`；创世记录为 [`GENESIS_HASH`]。
    pub prev_hash: String,
    /// 本条记录的哈希。
    pub hash: String,
    /// 审计条目规范化后的 SHA-256。
    pub entry_digest: String,
    pub occurred_at_ms: i64,
}

/// 链校验错误，`index` 为从 0 开始的链内位置。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChainError {
    #[error("链序号不连续：位置 {index} 期望 {expected}，实际 {actual}")]
    NonContiguousSeq {
        index: usize,
        expected: u64,
        actual: u64,
    },
    #[error("前序哈希不匹配：位置 {index}")]
    PrevHashMismatch { index: usize },
    #[error("哈希重算不一致：位置 {index}")]
    HashMismatch { index: usize },
}

impl ChainError {
    /// 出错位置。
    pub fn index(&self) -> usize {
        match self {
            ChainError::NonContiguousSeq { index, .. }
            | ChainError::PrevHashMismatch { index }
            | ChainError::HashMismatch { index } => *index,
        }
    }
}

/// 按固定字段顺序生成规范 JSON；缺字段补 `null`，多余字段忽略。
pub fn canonical_entry_json(entry: &serde_json::Value) -> String {
    let mut out = String::with_capacity(256);
    out.push('{');
    for (position, field) in AUDIT_FIELDS.iter().enumerate() {
        if position > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(field).unwrap_or_else(|_| format!("\"{field}\"")));
        out.push(':');
        let value = entry
            .get(*field)
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        out.push_str(&serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string()));
    }
    out.push('}');
    out
}

impl AuditEntryLike for serde_json::Value {
    fn canonical_json(&self) -> String {
        canonical_entry_json(self)
    }
}

/// 审计条目摘要：`SHA-256(domain, "entry", canonical_json)`。
pub fn entry_digest<E: AuditEntryLike + ?Sized>(entry: &E) -> String {
    hash_parts(&["entry", &entry.canonical_json()])
}

/// 生成下一条链记录；`prev` 为空表示创世记录。
pub fn next_link<E: AuditEntryLike + ?Sized>(
    prev: Option<&AuditLink>,
    seq: u64,
    occurred_at_ms: i64,
    entry: &E,
) -> AuditLink {
    let prev_hash = prev
        .map(|link| link.hash.clone())
        .unwrap_or_else(|| GENESIS_HASH.to_string());
    let digest = entry_digest(entry);
    let hash = link_hash(seq, &prev_hash, &digest, occurred_at_ms);
    AuditLink {
        seq,
        prev_hash,
        hash,
        entry_digest: digest,
        occurred_at_ms,
    }
}

/// 校验整条链：seq 连续（从 0 开始）、prev_hash 衔接、hash 重算一致。
pub fn verify_chain(links: &[AuditLink]) -> Result<(), ChainError> {
    match first_inconsistency(links) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// 返回首个不一致位置；链完整时为空。
pub fn tamper_evidence(links: &[AuditLink]) -> Vec<usize> {
    first_inconsistency(links)
        .map(|error| vec![error.index()])
        .unwrap_or_default()
}

fn first_inconsistency(links: &[AuditLink]) -> Option<ChainError> {
    for (index, link) in links.iter().enumerate() {
        let expected_seq = index as u64;
        if link.seq != expected_seq {
            return Some(ChainError::NonContiguousSeq {
                index,
                expected: expected_seq,
                actual: link.seq,
            });
        }
        let expected_prev = if index == 0 {
            GENESIS_HASH
        } else {
            links[index - 1].hash.as_str()
        };
        if link.prev_hash != expected_prev {
            return Some(ChainError::PrevHashMismatch { index });
        }
        let recomputed = link_hash(
            link.seq,
            &link.prev_hash,
            &link.entry_digest,
            link.occurred_at_ms,
        );
        if link.hash != recomputed {
            return Some(ChainError::HashMismatch { index });
        }
    }
    None
}

fn link_hash(seq: u64, prev_hash: &str, entry_digest: &str, occurred_at_ms: i64) -> String {
    hash_parts(&[
        "link",
        &seq.to_string(),
        prev_hash,
        entry_digest,
        &occurred_at_ms.to_string(),
    ])
}

/// `SHA-256(domain || 0x00 || part || 0x00 || part ...)` 的十六进制小写表示。
fn hash_parts(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(HASH_DOMAIN.as_bytes());
    for part in parts {
        hasher.update([0u8]);
        hasher.update(part.as_bytes());
    }
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, detail: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "occurred_at_ms": 1_700_000_000_000_i64,
            "user_id": "u1",
            "username": "alice",
            "action": "login",
            "resource": "session",
            "detail": detail,
            "ip": "127.0.0.1",
            "result": "success",
        })
    }

    fn build_chain(length: usize) -> Vec<AuditLink> {
        let mut links: Vec<AuditLink> = Vec::with_capacity(length);
        for index in 0..length {
            let payload = entry(&format!("e{index}"), "ok");
            let link = next_link(
                links.last(),
                index as u64,
                1_700_000_000_000 + index as i64,
                &payload,
            );
            links.push(link);
        }
        links
    }

    #[test]
    fn canonical_json_is_field_ordered_and_null_filled() {
        let value = serde_json::json!({
            "result": "success",
            "detail": "",
            "ip": "127.0.0.1",
            "resource": "session",
            "action": "login",
            "username": "alice",
            "user_id": "u1",
            "occurred_at_ms": 100,
            "id": "a",
            "extra": "ignored",
        });
        assert_eq!(
            canonical_entry_json(&value),
            concat!(
                r#"{"id":"a","occurred_at_ms":100,"user_id":"u1","username":"alice","#,
                r#""action":"login","resource":"session","detail":"","ip":"127.0.0.1","result":"success"}"#
            )
        );

        let partial = serde_json::json!({"id": "x"});
        assert_eq!(
            canonical_entry_json(&partial),
            r#"{"id":"x","occurred_at_ms":null,"user_id":null,"username":null,"action":null,"resource":null,"detail":null,"ip":null,"result":null}"#
        );
    }

    #[test]
    fn entry_digest_is_deterministic_and_sensitive() {
        let first = entry("a", "ok");
        let same = entry("a", "ok");
        let mutated = entry("a", "changed");
        let missing_detail = serde_json::json!({"id": "a"});

        assert_eq!(entry_digest(&first), entry_digest(&same));
        assert_ne!(entry_digest(&first), entry_digest(&mutated));
        assert_ne!(entry_digest(&first), entry_digest(&missing_detail));
        assert_eq!(entry_digest(&first).len(), 64);
    }

    #[test]
    fn digest_uses_domain_separation() {
        let payload = entry("a", "ok");
        let canonical = canonical_entry_json(&payload);
        let naive = hex_lower(&Sha256::digest(canonical.as_bytes()));
        assert_ne!(entry_digest(&payload), naive);
    }

    #[test]
    fn genesis_link_uses_zero_prev_hash() {
        let link = next_link(None, 0, 123, &entry("a", "ok"));
        assert_eq!(link.seq, 0);
        assert_eq!(link.prev_hash, GENESIS_HASH);
        assert_eq!(link.hash.len(), 64);
        assert_eq!(link.entry_digest.len(), 64);
        assert_ne!(link.hash, link.entry_digest);
    }

    #[test]
    fn verify_accepts_built_chain() {
        let links = build_chain(5);
        assert_eq!(verify_chain(&links), Ok(()));
        assert!(tamper_evidence(&links).is_empty());
        for pair in links.windows(2) {
            assert_eq!(pair[1].prev_hash, pair[0].hash);
        }
    }

    #[test]
    fn empty_chain_is_valid() {
        assert_eq!(verify_chain(&[]), Ok(()));
        assert!(tamper_evidence(&[]).is_empty());
    }

    #[test]
    fn detects_tampered_entry_digest() {
        let mut links = build_chain(4);
        links[2].entry_digest = entry_digest(&entry("forged", "ok"));
        assert_eq!(
            verify_chain(&links),
            Err(ChainError::HashMismatch { index: 2 })
        );
        assert_eq!(tamper_evidence(&links), vec![2]);
    }

    #[test]
    fn detects_tampered_hash() {
        let mut links = build_chain(4);
        links[1].hash = "deadbeef".to_string();
        assert_eq!(
            verify_chain(&links),
            Err(ChainError::HashMismatch { index: 1 })
        );
        assert_eq!(tamper_evidence(&links), vec![1]);
    }

    #[test]
    fn detects_tampered_seq() {
        let mut links = build_chain(4);
        links[2].seq = 99;
        assert_eq!(
            verify_chain(&links),
            Err(ChainError::NonContiguousSeq {
                index: 2,
                expected: 2,
                actual: 99,
            })
        );
        assert_eq!(tamper_evidence(&links), vec![2]);
    }

    #[test]
    fn detects_tampered_prev_hash() {
        let mut links = build_chain(4);
        links[3].prev_hash = GENESIS_HASH.to_string();
        assert_eq!(
            verify_chain(&links),
            Err(ChainError::PrevHashMismatch { index: 3 })
        );
        assert_eq!(tamper_evidence(&links), vec![3]);
    }

    #[test]
    fn detects_removed_link() {
        let mut links = build_chain(5);
        links.remove(2);
        assert_eq!(
            verify_chain(&links),
            Err(ChainError::NonContiguousSeq {
                index: 2,
                expected: 2,
                actual: 3,
            })
        );
        assert_eq!(tamper_evidence(&links), vec![2]);
    }

    #[test]
    fn detects_modified_occurred_at() {
        let mut links = build_chain(3);
        links[1].occurred_at_ms += 1;
        assert_eq!(
            verify_chain(&links),
            Err(ChainError::HashMismatch { index: 1 })
        );
    }

    #[test]
    fn long_chain_verifies() {
        let links = build_chain(1_000);
        assert_eq!(verify_chain(&links), Ok(()));
        assert_eq!(links.last().map(|link| link.seq), Some(999));
    }
}
