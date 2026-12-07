//! 对象存储端口：基本读写、列举、分片上传、生命周期与预签名。
//!
//! 便携版实现是本地文件系统，中心版是 MinIO/S3。生命周期与预签名在本地实现中
//! 可以返回 `Unsupported`，但语义必须显式（不得静默成功）。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 对象元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobMeta {
    pub key: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub content_type: Option<String>,
    /// 最后写入时间（UTC epoch ms）。
    #[serde(default)]
    pub updated_at_ms: Option<i64>,
}

/// 已创建的分片上传会话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartUpload {
    pub upload_id: String,
    pub key: String,
    pub created_at_ms: i64,
}

/// 单个已上传分片。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartInfo {
    pub part_number: u32,
    pub size_bytes: u64,
    /// 分片校验标识；由实现决定算法（S3 为 MD5 十六进制）。
    pub etag: String,
}

/// 预签名访问地址。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresignedUrl {
    pub url: String,
    pub expires_at_ms: i64,
}

/// 生命周期规则：前缀 + 保留天数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleRule {
    pub prefix: String,
    pub expire_after_days: u32,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum BlobStoreError {
    #[error("对象不存在：{0}")]
    NotFound(String),
    #[error("不支持的操作：{0}")]
    Unsupported(&'static str),
    #[error("分片非法：{0}")]
    InvalidPart(String),
    #[error("存储后端错误：{0}")]
    Backend(String),
}

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobMeta, BlobStoreError>;
    async fn get(&self, key: &str) -> Result<Vec<u8>, BlobStoreError>;
    async fn delete(&self, key: &str) -> Result<(), BlobStoreError>;
    /// 列出给定前缀下的对象。
    async fn list(&self, prefix: &str) -> Result<Vec<BlobMeta>, BlobStoreError>;

    async fn create_multipart(&self, key: &str) -> Result<MultipartUpload, BlobStoreError>;
    async fn upload_part(
        &self,
        upload_id: &str,
        part_number: u32,
        bytes: &[u8],
    ) -> Result<PartInfo, BlobStoreError>;
    /// 合并分片并生成最终对象；分片编号不连续时返回 `InvalidPart`。
    async fn complete_multipart(&self, upload_id: &str) -> Result<BlobMeta, BlobStoreError>;

    /// 设置生命周期规则。本地文件系统实现返回 `Unsupported`，
    /// 由存储保洁线程按保留策略清理。
    async fn set_lifecycle(&self, _rule: LifecycleRule) -> Result<(), BlobStoreError> {
        Err(BlobStoreError::Unsupported("lifecycle"))
    }

    /// 生成预签名读取地址。本地实现可返回受鉴权保护的相对路径，
    /// 无签名能力时必须返回 `Unsupported`，调用方据此回退到带 token 的下载接口。
    async fn presign_get(
        &self,
        _key: &str,
        _ttl_seconds: u64,
    ) -> Result<PresignedUrl, BlobStoreError> {
        Err(BlobStoreError::Unsupported("presign"))
    }
}
