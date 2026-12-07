//! P-A08：JWT 签名密钥的安全托管。
//!
//! 目标：`instance.json` 中不再出现明文密钥，支持轮换，并能把旧版明文密钥
//! 平滑迁移成密文。
//!
//! - Windows：用 DPAPI（`CryptProtectData`）加密，密钥与当前用户账户绑定；
//!   不落明文，也不需要额外的密钥文件。
//! - 其他平台（当前 Linux 目标）：退化为"0600 权限的本地密钥文件 + SHA-256
//!   密钥流 + 完整性标签"的密文容器。**这是验收期的过渡方案**：密钥和密文
//!   放在同一目录，只能防"随手翻文件"，不能防有权限的攻击者。生产 Linux
//!   应接 KMS / keyring（计划 M1），届时替换本模块的加解密实现即可，文件
//!   格式与调用方不变。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use rand::RngCore;
use serde_json::{json, Value};

/// 实例文件（与历史版本同名，保持兼容）。
pub const INSTANCE_FILE: &str = "instance.json";
/// 文件格式版本。旧版只有 `secret_key`（明文），没有该字段。
const INSTANCE_VERSION: u64 = 2;
/// 生成的 JWT 密钥字节数（与旧版一致：48 字节 → base64url 无填充）。
const SECRET_BYTES: usize = 48;
/// 非 Windows 平台的本地密钥文件（0600）。
#[cfg(not(windows))]
const LOCAL_KEY_FILE: &str = "instance.key";
#[cfg(not(windows))]
const LOCAL_KEY_BYTES: usize = 32;
#[cfg(not(windows))]
const NONCE_BYTES: usize = 16;
#[cfg(not(windows))]
const TAG_BYTES: usize = 16;
/// 非 Windows 密文容器的 scheme 标识。
#[cfg(not(windows))]
const LOCAL_SCHEME: &str = "sha256-keystream";

/// 密钥存取错误。
#[derive(Debug)]
pub enum SecretError {
    Io(PathBuf, std::io::Error),
    Malformed(String),
    Crypto(String),
    Unsupported(String),
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(path, err) => write!(f, "无法读写 {}：{err}", path.display()),
            Self::Malformed(msg) => write!(f, "instance.json 格式错误：{msg}"),
            Self::Crypto(msg) => write!(f, "密钥加解密失败：{msg}"),
            Self::Unsupported(msg) => write!(f, "不支持的密钥存储方式：{msg}"),
        }
    }
}

impl std::error::Error for SecretError {}

/// `load_or_create` 的处理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretStatus {
    /// 复用已存在的密文密钥。
    Existing,
    /// 从旧版明文密钥迁移（已加密重写）。
    Migrated,
    /// 首次启动，生成并落盘新密钥。
    Generated,
    /// 由环境变量 `SECRET_KEY` 显式指定，不落盘。
    Explicit,
}

/// 读取/创建密钥的结果。
#[derive(Debug, Clone)]
pub struct SecretOutcome {
    pub secret: String,
    pub status: SecretStatus,
}

/// 轮换结果。
#[derive(Debug, Clone)]
pub struct RotationOutcome {
    pub secret: String,
    /// 是否保留了上一代密钥密文（只保留一代，供回滚恢复）。
    pub previous_retained: bool,
}

/// 读取或创建 JWT 密钥。
///
/// 优先级：已存在的密文 > 旧版明文（迁移为密文）> 新生成。
/// 明文迁移会移除 `secret_key` 字段，保证文件中不再有明文。
pub fn load_or_create(data_dir: &Path) -> Result<SecretOutcome, SecretError> {
    let path = data_dir.join(INSTANCE_FILE);
    let mut doc = match fs::read_to_string(&path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => Value::Object(map),
            // 文件存在但不是合法对象：按"没有可用密钥"处理，重新生成并覆盖，
            // 与旧版遇到坏 JSON 时的行为一致。
            _ => return create_new(data_dir, &path),
        },
        Err(_) => return create_new(data_dir, &path),
    };

    if let Some(secret_obj) = doc.get("secret").filter(|value| !value.is_null()).cloned() {
        let plain = decrypt_secret(&secret_obj, data_dir)?;
        let secret = String::from_utf8(plain)
            .map_err(|_| SecretError::Malformed("解密后的密钥不是合法 UTF-8".to_string()))?;
        if secret.is_empty() {
            return Err(SecretError::Malformed(
                "instance.json 中的密钥为空".to_string(),
            ));
        }
        return Ok(SecretOutcome {
            secret,
            status: SecretStatus::Existing,
        });
    }

    if let Some(plain) = doc
        .get("secret_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
    {
        let encrypted = encrypt_secret(plain.as_bytes(), data_dir)?;
        let obj = doc.as_object_mut().expect("doc 已确认为 JSON 对象");
        obj.remove("secret_key");
        obj.insert("version".to_string(), json!(INSTANCE_VERSION));
        obj.insert("secret".to_string(), encrypted);
        write_instance(&path, &doc)?;
        return Ok(SecretOutcome {
            secret: plain,
            status: SecretStatus::Migrated,
        });
    }

    create_new(data_dir, &path)
}

/// 与 [`load_or_create`] 相同，但允许用显式密钥覆盖（`SECRET_KEY` 环境变量）。
///
/// 覆盖时既不读取也不写入实例文件，保证"显式指定永远优先"的既有语义。
pub fn load_or_create_with_override(
    data_dir: &Path,
    explicit: Option<&str>,
) -> Result<SecretOutcome, SecretError> {
    if let Some(key) = explicit.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(SecretOutcome {
            secret: key.to_string(),
            status: SecretStatus::Explicit,
        });
    }
    load_or_create(data_dir)
}

/// 轮换密钥：生成新密钥并把上一代密文保留在 `previous`（只保留一代）。
///
/// **失效策略**：当前服务只读取主密钥，轮换后已签发的令牌会立即失效；
/// `previous` 仅用于人工回滚恢复，不参与在线校验。
pub fn rotate_secret(data_dir: &Path) -> Result<RotationOutcome, SecretError> {
    let path = data_dir.join(INSTANCE_FILE);
    // 先规范化：旧版明文在这里被加密迁移，避免 previous 中出现明文。
    load_or_create(data_dir)?;

    let mut doc = read_document(&path)?;
    if !doc.is_object() {
        doc = Value::Object(Default::default());
    }
    let previous = doc.get("secret").cloned();
    let new_secret = generate_secret();
    let encrypted = encrypt_secret(new_secret.as_bytes(), data_dir)?;

    let obj = doc.as_object_mut().expect("doc 已确认或重置为 JSON 对象");
    obj.insert("version".to_string(), json!(INSTANCE_VERSION));
    obj.insert("secret".to_string(), encrypted);
    let previous_retained = match previous {
        Some(old) => {
            obj.insert("previous".to_string(), json!([old]));
            true
        }
        None => {
            obj.remove("previous");
            false
        }
    };
    write_instance(&path, &doc)?;

    Ok(RotationOutcome {
        secret: new_secret,
        previous_retained,
    })
}

fn read_document(path: &Path) -> Result<Value, SecretError> {
    let raw = fs::read_to_string(path).map_err(|err| SecretError::Io(path.to_path_buf(), err))?;
    serde_json::from_str::<Value>(&raw)
        .map_err(|err| SecretError::Malformed(format!("{}：{err}", path.display())))
}

fn create_new(data_dir: &Path, path: &Path) -> Result<SecretOutcome, SecretError> {
    let secret = generate_secret();
    let encrypted = encrypt_secret(secret.as_bytes(), data_dir)?;
    let doc = json!({
        "version": INSTANCE_VERSION,
        "secret": encrypted,
        "ports": {},
    });
    write_instance(path, &doc)?;
    Ok(SecretOutcome {
        secret,
        status: SecretStatus::Generated,
    })
}

fn write_instance(path: &Path, doc: &Value) -> Result<(), SecretError> {
    let bytes =
        serde_json::to_vec_pretty(doc).map_err(|err| SecretError::Malformed(err.to_string()))?;
    write_private(path, &bytes)
}

/// 写文件；Unix 下强制 0600，避免同机其他用户读取密文/密钥文件。
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), SecretError> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|err| SecretError::Io(path.to_path_buf(), err))?;
        file.write_all(bytes)
            .map_err(|err| SecretError::Io(path.to_path_buf(), err))?;
        // 覆盖已有文件时 mode 不会重新生效，补一次权限收敛。
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes).map_err(|err| SecretError::Io(path.to_path_buf(), err))
    }
}

fn generate_secret() -> String {
    let mut bytes = [0u8; SECRET_BYTES];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64_url(&bytes)
}

fn decode_ciphertext(object: &Value) -> Result<Vec<u8>, SecretError> {
    let encoded = object
        .get("ciphertext")
        .and_then(Value::as_str)
        .ok_or_else(|| SecretError::Malformed("缺少 secret.ciphertext".to_string()))?;
    B64.decode(encoded)
        .map_err(|err| SecretError::Crypto(format!("密文不是合法 base64：{err}")))
}

// ---------------------------------------------------------------- Windows: DPAPI

#[cfg(windows)]
fn encrypt_secret(plain: &[u8], _data_dir: &Path) -> Result<Value, SecretError> {
    let ciphertext = dpapi_protect(plain)?;
    Ok(json!({
        "scheme": "dpapi",
        "ciphertext": B64.encode(ciphertext),
    }))
}

#[cfg(windows)]
fn decrypt_secret(object: &Value, _data_dir: &Path) -> Result<Vec<u8>, SecretError> {
    let scheme = object.get("scheme").and_then(Value::as_str).unwrap_or("");
    let ciphertext = decode_ciphertext(object)?;
    match scheme {
        "dpapi" => dpapi_unprotect(&ciphertext),
        other => Err(SecretError::Unsupported(format!(
            "Windows 平台只支持 dpapi，实例文件里的 scheme 是 \"{other}\""
        ))),
    }
}

#[cfg(windows)]
fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, SecretError> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: plain.len() as u32,
            pbData: plain.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        let ok = CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            return Err(SecretError::Crypto(format!(
                "CryptProtectData 失败：{}",
                std::io::Error::last_os_error()
            )));
        }
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(output.pbData as *mut core::ffi::c_void);
        Ok(bytes)
    }
}

#[cfg(windows)]
fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, SecretError> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: ciphertext.len() as u32,
            pbData: ciphertext.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        let ok = CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            return Err(SecretError::Crypto(format!(
                "CryptUnprotectData 失败：{}（instance.json 可能由其他 Windows 账户或电脑生成）",
                std::io::Error::last_os_error()
            )));
        }
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(output.pbData as *mut core::ffi::c_void);
        Ok(bytes)
    }
}

// ------------------------------------------------- 非 Windows: 0600 密文容器

#[cfg(not(windows))]
fn encrypt_secret(plain: &[u8], data_dir: &Path) -> Result<Value, SecretError> {
    let key = local_key(data_dir)?;
    let mut nonce = [0u8; NONCE_BYTES];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ciphertext = xor_keystream(&key, &nonce, plain);
    let tag = integrity_tag(&key, &nonce, &ciphertext);

    let mut blob = Vec::with_capacity(NONCE_BYTES + ciphertext.len() + TAG_BYTES);
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&ciphertext);
    blob.extend_from_slice(&tag);
    Ok(json!({
        "scheme": LOCAL_SCHEME,
        "ciphertext": B64.encode(blob),
    }))
}

#[cfg(not(windows))]
fn decrypt_secret(object: &Value, data_dir: &Path) -> Result<Vec<u8>, SecretError> {
    let scheme = object.get("scheme").and_then(Value::as_str).unwrap_or("");
    let blob = decode_ciphertext(object)?;
    match scheme {
        LOCAL_SCHEME => {
            if blob.len() < NONCE_BYTES + TAG_BYTES {
                return Err(SecretError::Malformed("密文容器长度不足".to_string()));
            }
            let key = local_key(data_dir)?;
            let (nonce, rest) = blob.split_at(NONCE_BYTES);
            let (ciphertext, tag) = rest.split_at(rest.len() - TAG_BYTES);
            let expected = integrity_tag(&key, nonce, ciphertext);
            if expected.as_slice() != tag {
                return Err(SecretError::Crypto(
                    "密文完整性校验失败（instance.key 不匹配或文件被篡改）".to_string(),
                ));
            }
            Ok(xor_keystream(&key, nonce, ciphertext))
        }
        other => Err(SecretError::Unsupported(format!(
            "当前平台只支持 {LOCAL_SCHEME}，实例文件里的 scheme 是 \"{other}\""
        ))),
    }
}

/// 读取（或首次生成）本地密钥文件。文件权限 0600。
#[cfg(not(windows))]
fn local_key(data_dir: &Path) -> Result<[u8; LOCAL_KEY_BYTES], SecretError> {
    let path = data_dir.join(LOCAL_KEY_FILE);
    if let Ok(bytes) = fs::read(&path) {
        if bytes.len() == LOCAL_KEY_BYTES {
            let mut key = [0u8; LOCAL_KEY_BYTES];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
    }
    let mut key = [0u8; LOCAL_KEY_BYTES];
    rand::thread_rng().fill_bytes(&mut key);
    write_private(&path, &key)?;
    Ok(key)
}

#[cfg(not(windows))]
fn xor_keystream(key: &[u8; LOCAL_KEY_BYTES], nonce: &[u8], data: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};

    let mut out = Vec::with_capacity(data.len());
    let mut counter: u64 = 0;
    while out.len() < data.len() {
        let mut hasher = Sha256::new();
        hasher.update(b"FireGuard/instance-secret/v1");
        hasher.update(key);
        hasher.update(nonce);
        hasher.update(counter.to_le_bytes());
        let block = hasher.finalize();

        let offset = out.len();
        let take = (data.len() - offset).min(block.len());
        for i in 0..take {
            out.push(data[offset + i] ^ block[i]);
        }
        counter += 1;
    }
    out
}

#[cfg(not(windows))]
fn integrity_tag(key: &[u8; LOCAL_KEY_BYTES], nonce: &[u8], ciphertext: &[u8]) -> [u8; TAG_BYTES] {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(b"FireGuard/instance-secret/tag/v1");
    hasher.update(key);
    hasher.update(nonce);
    hasher.update(ciphertext);
    let digest = hasher.finalize();

    let mut tag = [0u8; TAG_BYTES];
    tag.copy_from_slice(&digest[..TAG_BYTES]);
    tag
}

// ---------------------------------------------------------------- 通用工具

/// base64url（无填充）。与旧版 `config.rs` 的实现逐字节一致，保证密钥不变。
fn base64_url(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[n as usize & 63] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个测试独占一个临时目录，结束后删除。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "fg-platform-secret-{}-{}-{}",
                tag,
                std::process::id(),
                rand::random::<u32>()
            ));
            fs::create_dir_all(&path).expect("创建临时目录");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read_instance(dir: &Path) -> Value {
        let raw = fs::read_to_string(dir.join(INSTANCE_FILE)).expect("读取 instance.json");
        serde_json::from_str(&raw).expect("解析 instance.json")
    }

    #[test]
    fn generates_then_reuses_same_secret() {
        let dir = TempDir::new("generate");
        let first = load_or_create(dir.path()).expect("首次生成");
        assert_eq!(first.status, SecretStatus::Generated);
        assert!(!first.secret.is_empty());

        let second = load_or_create(dir.path()).expect("再次读取");
        assert_eq!(second.status, SecretStatus::Existing);
        assert_eq!(first.secret, second.secret);

        let doc = read_instance(dir.path());
        assert_eq!(doc["version"], json!(INSTANCE_VERSION));
        assert!(doc.get("secret_key").is_none(), "不得再写明文密钥");
        assert!(doc["secret"]["ciphertext"].as_str().is_some());
    }

    #[test]
    fn migrates_legacy_plaintext_without_leaking_it() {
        let dir = TempDir::new("migrate");
        let legacy = json!({ "secret_key": "legacy-plaintext-key", "ports": {} });
        fs::write(
            dir.path().join(INSTANCE_FILE),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();

        let outcome = load_or_create(dir.path()).expect("迁移旧密钥");
        assert_eq!(outcome.status, SecretStatus::Migrated);
        assert_eq!(outcome.secret, "legacy-plaintext-key");

        let raw = fs::read_to_string(dir.path().join(INSTANCE_FILE)).unwrap();
        assert!(!raw.contains("legacy-plaintext-key"), "文件中不得残留明文");
        let doc = read_instance(dir.path());
        assert_eq!(doc["version"], json!(INSTANCE_VERSION));
        assert!(doc.get("secret_key").is_none());
        assert!(doc["secret"]["ciphertext"].as_str().is_some());

        // 迁移后再次读取应得到同一密钥。
        let again = load_or_create(dir.path()).expect("迁移后读取");
        assert_eq!(again.status, SecretStatus::Existing);
        assert_eq!(again.secret, "legacy-plaintext-key");
    }

    #[test]
    fn rotate_replaces_secret_and_keeps_one_previous_generation() {
        let dir = TempDir::new("rotate");
        let before = load_or_create(dir.path()).expect("初始密钥");

        let rotated = rotate_secret(dir.path()).expect("轮换");
        assert!(rotated.previous_retained);
        assert_ne!(before.secret, rotated.secret);

        let doc = read_instance(dir.path());
        let previous = doc["previous"].as_array().expect("保留上一代密文");
        assert_eq!(previous.len(), 1);
        assert!(previous[0]["ciphertext"].as_str().is_some());

        let reloaded = load_or_create(dir.path()).expect("轮换后读取");
        assert_eq!(reloaded.status, SecretStatus::Existing);
        assert_eq!(reloaded.secret, rotated.secret);

        // 再轮换一次：previous 仍然只有一代。
        let second = rotate_secret(dir.path()).expect("再次轮换");
        assert!(second.previous_retained);
        let doc = read_instance(dir.path());
        assert_eq!(doc["previous"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn corrupt_json_is_regenerated() {
        let dir = TempDir::new("corrupt");
        fs::write(dir.path().join(INSTANCE_FILE), b"not-json").unwrap();
        let outcome = load_or_create(dir.path()).expect("坏文件应重新生成");
        assert_eq!(outcome.status, SecretStatus::Generated);

        let doc = read_instance(dir.path());
        assert!(doc["secret"]["ciphertext"].as_str().is_some());
    }

    #[test]
    fn explicit_override_wins_and_does_not_touch_disk() {
        let dir = TempDir::new("override");
        let outcome =
            load_or_create_with_override(dir.path(), Some("  env-secret  ")).expect("显式密钥");
        assert_eq!(outcome.status, SecretStatus::Explicit);
        assert_eq!(outcome.secret, "env-secret");
        assert!(
            !dir.path().join(INSTANCE_FILE).exists(),
            "显式指定时不得写入实例文件"
        );

        // 空字符串等同于未指定。
        let fallback = load_or_create_with_override(dir.path(), Some("   ")).expect("回退到生成");
        assert_eq!(fallback.status, SecretStatus::Generated);
    }

    #[test]
    fn unsupported_scheme_is_reported() {
        let dir = TempDir::new("scheme");
        let doc = json!({
            "version": INSTANCE_VERSION,
            "secret": { "scheme": "unknown-scheme", "ciphertext": "AAAA" }
        });
        fs::write(
            dir.path().join(INSTANCE_FILE),
            serde_json::to_vec(&doc).unwrap(),
        )
        .unwrap();

        let err = load_or_create(dir.path()).expect_err("未知 scheme 必须失败");
        assert!(matches!(err, SecretError::Unsupported(_)));
    }

    #[cfg(not(windows))]
    #[test]
    fn tampered_ciphertext_is_rejected() {
        let dir = TempDir::new("tamper");
        load_or_create(dir.path()).expect("初始密钥");

        let mut doc = read_instance(dir.path());
        let encoded = doc["secret"]["ciphertext"].as_str().unwrap().to_string();
        let mut blob = B64.decode(encoded).unwrap();
        // 翻转密文段的一个字节（跳过 nonce）。
        blob[NONCE_BYTES] ^= 0xff;
        doc["secret"]["ciphertext"] = json!(B64.encode(blob));
        fs::write(
            dir.path().join(INSTANCE_FILE),
            serde_json::to_vec(&doc).unwrap(),
        )
        .unwrap();

        let err = load_or_create(dir.path()).expect_err("被篡改的密文必须失败");
        assert!(matches!(err, SecretError::Crypto(_)));
    }
}
