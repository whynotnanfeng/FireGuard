//! S3 / MinIO 对象存储（中心版）。
//!
//! 契约映射：
//! - `put/get/delete/list` 直接映射到 S3 对象操作；`delete` 与 S3 语义一致，
//!   对象不存在也返回成功；
//! - 端口的 `upload_part` / `complete_multipart` 只带 `upload_id`，因此分片会话
//!   （对象键与分片列表）保存在进程内；进程重启后未完成的分片上传需要重新发起；
//! - `set_lifecycle` 只记录规则并告警，实际过期由桶策略执行（本文件不修改桶配置）；
//! - `presign_get` 使用 SDK 的 SigV4 预签名，凭据只在内存中使用，不写日志。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use aws_sdk_s3::{Client, Config as S3ClientConfig};
use fg_contracts::ports::blob_store::{
    BlobMeta, BlobStore, BlobStoreError, LifecycleRule, MultipartUpload, PartInfo, PresignedUrl,
};
use fg_domain::time::now_epoch_ms;

use crate::common::normalize_object_key;

/// S3 / MinIO 配置。
///
/// 手写 `Debug` 以隐藏访问凭据；错误与日志只能输出非敏感字段。
#[derive(Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub access_key: String,
    pub secret_key: String,
    pub bucket: String,
    pub region: String,
}

impl S3Config {
    pub fn new(
        endpoint: impl Into<String>,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
        bucket: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            access_key: access_key.into(),
            secret_key: secret_key.into(),
            bucket: bucket.into(),
            region: "us-east-1".to_string(),
        }
    }

    /// 从 `FIREGUARD_S3_*` 环境变量读取配置；`region` 缺省为 `us-east-1`。
    pub fn from_env() -> Result<Self, BlobStoreError> {
        let endpoint = env_required("FIREGUARD_S3_ENDPOINT")?;
        let access_key = env_required("FIREGUARD_S3_ACCESS_KEY")?;
        let secret_key = env_required("FIREGUARD_S3_SECRET_KEY")?;
        let bucket = env_required("FIREGUARD_S3_BUCKET")?;
        let region =
            std::env::var("FIREGUARD_S3_REGION").unwrap_or_else(|_| "us-east-1".to_string());
        Ok(Self {
            endpoint,
            access_key,
            secret_key,
            bucket,
            region,
        })
    }
}

impl fmt::Debug for S3Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("access_key", &"<redacted>")
            .field("secret_key", &"<redacted>")
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .finish()
    }
}

fn env_required(name: &str) -> Result<String, BlobStoreError> {
    std::env::var(name).map_err(|_| BlobStoreError::Backend(format!("未设置环境变量 {name}")))
}

fn backend_error(err: impl fmt::Display) -> BlobStoreError {
    BlobStoreError::Backend(err.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn last_modified_ms(datetime: &aws_sdk_s3::primitives::DateTime) -> i64 {
    datetime
        .secs()
        .saturating_mul(1000)
        .saturating_add(i64::from(datetime.subsec_nanos()) / 1_000_000)
}

/// 分片号必须从 1 开始连续；不连续时 S3 合并会失败，提前拒绝给出明确错误。
fn validate_part_numbers(numbers: &[u32]) -> Result<(), String> {
    if numbers.is_empty() {
        return Err("没有已上传分片".to_string());
    }
    let mut sorted = numbers.to_vec();
    sorted.sort_unstable();
    for (index, number) in sorted.iter().enumerate() {
        let expected = index as u32 + 1;
        if *number != expected {
            return Err(format!("分片号不连续：期望 {expected}，实际 {number}"));
        }
    }
    Ok(())
}

#[derive(Clone)]
struct MultipartSession {
    key: String,
    parts: Vec<(u32, String, u64)>,
}

/// S3 对象存储实现。
pub struct S3BlobStore {
    client: Client,
    bucket: String,
    sessions: Mutex<HashMap<String, MultipartSession>>,
    lifecycle: Mutex<Vec<LifecycleRule>>,
}

impl S3BlobStore {
    /// 用静态凭据构造客户端；`force_path_style` 让 MinIO 的虚拟主机模式也能工作。
    pub fn new(config: S3Config) -> Self {
        let credentials = Credentials::new(
            config.access_key,
            config.secret_key,
            None,
            None,
            "fg-infra-static",
        );
        let client_config = S3ClientConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(config.region))
            .endpoint_url(config.endpoint)
            .credentials_provider(credentials)
            .force_path_style(true)
            .build();
        Self {
            client: Client::from_conf(client_config),
            bucket: config.bucket,
            sessions: Mutex::new(HashMap::new()),
            lifecycle: Mutex::new(Vec::new()),
        }
    }

    pub fn from_env() -> Result<Self, BlobStoreError> {
        Ok(Self::new(S3Config::from_env()?))
    }

    /// 已记录的生命周期规则（仅进程内，便于运维核对；实际过期由桶策略执行）。
    pub fn lifecycle_rules(&self) -> Vec<LifecycleRule> {
        lock(&self.lifecycle).clone()
    }

    fn normalize(&self, key: &str) -> Result<String, BlobStoreError> {
        normalize_object_key(key).map_err(BlobStoreError::Backend)
    }
}

#[async_trait]
impl BlobStore for S3BlobStore {
    async fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobMeta, BlobStoreError> {
        let key = self.normalize(key)?;
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(&key)
            .body(ByteStream::from(bytes.to_vec()))
            .send()
            .await
            .map_err(backend_error)?;
        Ok(BlobMeta {
            key,
            size_bytes: bytes.len() as u64,
            content_type: None,
            updated_at_ms: Some(now_epoch_ms()),
        })
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>, BlobStoreError> {
        let key = self.normalize(key)?;
        match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(&key)
            .send()
            .await
        {
            Ok(output) => {
                let bytes = output
                    .body
                    .collect()
                    .await
                    .map_err(backend_error)?
                    .into_bytes();
                Ok(bytes.to_vec())
            }
            Err(err) => {
                if let Some(service_err) = err.as_service_error() {
                    if service_err.is_no_such_key() {
                        return Err(BlobStoreError::NotFound(key));
                    }
                }
                Err(backend_error(err))
            }
        }
    }

    async fn delete(&self, key: &str) -> Result<(), BlobStoreError> {
        let key = self.normalize(key)?;
        // S3 删除是幂等操作：对象不存在同样视为成功。
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(&key)
            .send()
            .await
            .map_err(backend_error)?;
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<BlobMeta>, BlobStoreError> {
        let prefix = if prefix.trim().is_empty() {
            String::new()
        } else {
            self.normalize(prefix)?
        };
        let mut items = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let mut request = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(&prefix);
            if let Some(token) = continuation.take() {
                request = request.continuation_token(token);
            }
            let output = request.send().await.map_err(backend_error)?;
            for object in output.contents() {
                let Some(key) = object.key() else {
                    continue;
                };
                items.push(BlobMeta {
                    key: key.to_string(),
                    size_bytes: object
                        .size()
                        .and_then(|size| u64::try_from(size).ok())
                        .unwrap_or(0),
                    content_type: None,
                    updated_at_ms: object.last_modified().map(last_modified_ms),
                });
            }
            if output.is_truncated().unwrap_or(false) {
                continuation = output.next_continuation_token().map(str::to_string);
                if continuation.is_none() {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(items)
    }

    async fn create_multipart(&self, key: &str) -> Result<MultipartUpload, BlobStoreError> {
        let key = self.normalize(key)?;
        let output = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(&key)
            .send()
            .await
            .map_err(backend_error)?;
        let upload_id = output
            .upload_id()
            .ok_or_else(|| BlobStoreError::Backend("S3 未返回 upload_id".to_string()))?
            .to_string();
        lock(&self.sessions).insert(
            upload_id.clone(),
            MultipartSession {
                key: key.clone(),
                parts: Vec::new(),
            },
        );
        Ok(MultipartUpload {
            upload_id,
            key,
            created_at_ms: now_epoch_ms(),
        })
    }

    async fn upload_part(
        &self,
        upload_id: &str,
        part_number: u32,
        bytes: &[u8],
    ) -> Result<PartInfo, BlobStoreError> {
        if part_number == 0 {
            return Err(BlobStoreError::InvalidPart(
                "分片号必须从 1 开始".to_string(),
            ));
        }
        let part_number_i32 = i32::try_from(part_number)
            .map_err(|_| BlobStoreError::InvalidPart("分片号超出 S3 上限".to_string()))?;
        let key = {
            let sessions = lock(&self.sessions);
            sessions
                .get(upload_id)
                .map(|session| session.key.clone())
                .ok_or_else(|| BlobStoreError::NotFound(upload_id.to_string()))?
        };
        let output = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(&key)
            .upload_id(upload_id)
            .part_number(part_number_i32)
            .body(ByteStream::from(bytes.to_vec()))
            .send()
            .await
            .map_err(backend_error)?;
        let etag = output.e_tag().unwrap_or_default().to_string();
        let size = bytes.len() as u64;

        let mut sessions = lock(&self.sessions);
        if let Some(session) = sessions.get_mut(upload_id) {
            // 同一分片号重传时覆盖旧记录，避免 CompleteMultipartUpload 出现重复分片。
            if let Some(existing) = session
                .parts
                .iter_mut()
                .find(|(number, _, _)| *number == part_number)
            {
                *existing = (part_number, etag.clone(), size);
            } else {
                session.parts.push((part_number, etag.clone(), size));
            }
        }
        Ok(PartInfo {
            part_number,
            size_bytes: size,
            etag,
        })
    }

    async fn complete_multipart(&self, upload_id: &str) -> Result<BlobMeta, BlobStoreError> {
        let session = {
            let sessions = lock(&self.sessions);
            sessions
                .get(upload_id)
                .cloned()
                .ok_or_else(|| BlobStoreError::NotFound(upload_id.to_string()))?
        };
        let numbers: Vec<u32> = session.parts.iter().map(|(number, _, _)| *number).collect();
        validate_part_numbers(&numbers).map_err(BlobStoreError::InvalidPart)?;

        let mut ordered = session.parts.clone();
        ordered.sort_by_key(|(number, _, _)| *number);
        let completed_parts: Vec<CompletedPart> = ordered
            .iter()
            .map(|(number, etag, _)| {
                CompletedPart::builder()
                    .part_number(*number as i32)
                    .e_tag(etag)
                    .build()
            })
            .collect();
        let upload = CompletedMultipartUpload::builder()
            .set_parts(Some(completed_parts))
            .build();
        self.client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(&session.key)
            .upload_id(upload_id)
            .multipart_upload(upload)
            .send()
            .await
            .map_err(backend_error)?;

        lock(&self.sessions).remove(upload_id);
        let size_bytes = ordered.iter().map(|(_, _, size)| *size).sum();
        Ok(BlobMeta {
            key: session.key,
            size_bytes,
            content_type: None,
            updated_at_ms: Some(now_epoch_ms()),
        })
    }

    async fn set_lifecycle(&self, rule: LifecycleRule) -> Result<(), BlobStoreError> {
        let mut rules = lock(&self.lifecycle);
        rules.retain(|existing| existing.prefix != rule.prefix);
        rules.push(rule);
        tracing::warn!(
            "[S3] 生命周期规则只记录在进程内；实际过期由桶生命周期策略执行，请勿依赖本调用"
        );
        Ok(())
    }

    async fn presign_get(
        &self,
        key: &str,
        ttl_seconds: u64,
    ) -> Result<PresignedUrl, BlobStoreError> {
        let key = self.normalize(key)?;
        // S3 预签名有效期必须大于 0，避免调用方传 0 得到立即失效的链接。
        let ttl = ttl_seconds.max(1);
        let config =
            PresigningConfig::expires_in(Duration::from_secs(ttl)).map_err(backend_error)?;
        let request = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(&key)
            .presigned(config)
            .await
            .map_err(backend_error)?;
        let ttl_ms = i64::try_from(ttl)
            .unwrap_or(i64::MAX / 1000)
            .saturating_mul(1000);
        Ok(PresignedUrl {
            url: request.uri().to_string(),
            expires_at_ms: now_epoch_ms().saturating_add(ttl_ms),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_debug_redacts_credentials() {
        let config = S3Config::new(
            "http://127.0.0.1:9000",
            "AKIA-EXAMPLE",
            "super-secret",
            "bucket",
        );
        let debug = format!("{config:?}");
        assert!(!debug.contains("AKIA-EXAMPLE"));
        assert!(!debug.contains("super-secret"));
        assert!(debug.contains("bucket"));
    }

    #[test]
    fn part_numbers_must_be_contiguous() {
        assert!(validate_part_numbers(&[1, 2, 3]).is_ok());
        assert!(validate_part_numbers(&[3, 1, 2]).is_ok());
        assert!(validate_part_numbers(&[]).is_err());
        assert!(validate_part_numbers(&[1, 3]).is_err());
        assert!(validate_part_numbers(&[2, 3]).is_err());
    }

    #[test]
    fn object_key_normalization_is_enforced() {
        let store = S3BlobStore::new(S3Config::new("http://127.0.0.1:9000", "ak", "sk", "bucket"));
        assert_eq!(store.normalize("a//b/./c.txt").unwrap(), "a/b/c.txt");
        assert!(store.normalize("../escape").is_err());
        assert!(store.normalize("/absolute").is_err());
    }

    #[test]
    fn lifecycle_rules_are_recorded_in_process() {
        let store = S3BlobStore::new(S3Config::new("http://127.0.0.1:9000", "ak", "sk", "bucket"));
        let rule = LifecycleRule {
            prefix: "videos/".to_string(),
            expire_after_days: 7,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("创建测试运行时");
        runtime
            .block_on(store.set_lifecycle(rule.clone()))
            .expect("记录生命周期规则失败");
        assert_eq!(store.lifecycle_rules(), vec![rule]);
    }

    #[tokio::test]
    #[ignore = "需要设置 FIREGUARD_TEST_S3_* 指向可用 MinIO/S3"]
    async fn s3_blob_store_roundtrip() {
        let Ok(endpoint) = std::env::var("FIREGUARD_TEST_S3_ENDPOINT") else {
            eprintln!("未设置 FIREGUARD_TEST_S3_ENDPOINT，跳过集成测试");
            return;
        };
        let access_key =
            std::env::var("FIREGUARD_TEST_S3_ACCESS_KEY").expect("缺少 TEST S3 ACCESS KEY");
        let secret_key =
            std::env::var("FIREGUARD_TEST_S3_SECRET_KEY").expect("缺少 TEST S3 SECRET KEY");
        let bucket = std::env::var("FIREGUARD_TEST_S3_BUCKET").expect("缺少 TEST S3 BUCKET");

        let store = S3BlobStore::new(S3Config::new(
            endpoint,
            access_key,
            secret_key,
            bucket.clone(),
        ));
        // 集成测试环境通常是一个空 MinIO；桶已存在时忽略创建错误。
        let _ = store.client.create_bucket().bucket(&bucket).send().await;

        let key = format!("fg-test/{}/hello.txt", uuid::Uuid::new_v4());
        let meta = store.put(&key, b"hello").await.expect("上传失败");
        assert_eq!(meta.key, key);
        assert_eq!(meta.size_bytes, 5);
        assert_eq!(store.get(&key).await.expect("下载失败"), b"hello".to_vec());

        let listed = store.list("fg-test/").await.expect("列举失败");
        assert!(listed.iter().any(|item| item.key == key));

        let presigned = store.presign_get(&key, 60).await.expect("预签名失败");
        assert!(presigned.url.contains("fg-test/"));

        store.delete(&key).await.expect("删除失败");
        assert!(matches!(
            store.get(&key).await,
            Err(BlobStoreError::NotFound(_))
        ));
    }
}
