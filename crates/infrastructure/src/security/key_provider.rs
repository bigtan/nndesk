//! 主密钥提供者抽象及多后端实现：系统密钥环优先、口令派生加密文件、本地受限文件与测试内存后端。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    error::InfraError,
    storage::atomic::{atomic_write_secret_file, ensure_regular_or_missing},
};

/// 主密钥固定字节长度（256 bit）。
pub(crate) const MASTER_KEY_BYTES: usize = 32;

const VAULT_KEY_SCHEMA_VERSION: u32 = 1;
const VAULT_ALGORITHM: &str = "xchacha20poly1305";
const KEYRING_SERVICE_NAME: &str = "com.nndesk.secret-vault";
const KEYRING_ACCOUNT_NAME: &str = "master-key-v1";
const XNONCE_BYTES: usize = 24;
const SALT_BYTES: usize = 16;
const MAX_KEY_FILE_BYTES: u64 = 128 * 1024;
const MAX_KDF_MEMORY_KIB: u32 = 256 * 1024;
const MAX_KDF_ITERATIONS: u32 = 32;
const MAX_KDF_PARALLELISM: u32 = 16;
const KEY_WRAP_AAD: &[u8] = b"nndesk:master-key-wrap:v1";

/// 主密钥存储后端抽象：支持系统密钥环优先、口令派生加密文件、本地受限文件及测试内存隔离实现。
pub trait MasterKeyProvider: Send + Sync {
    /// 读取已持久化的 32 字节主密钥；尚未初始化时返回 `Ok(None)`。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError>;

    /// 持久化 32 字节主密钥。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError>;

    /// 删除已持久化的主密钥；不存在时按幂等成功处理。
    fn delete_master_key(&self) -> Result<(), InfraError>;

    /// 返回当前后端标识名，仅用于脱敏诊断日志。
    fn provider_name(&self) -> &'static str;
}

/// 基于 `keyring 4.2.0` 的操作系统密钥环主密钥后端（Windows Credential Manager / macOS Keychain / Linux Secret Service）。
#[derive(Clone, Debug)]
pub struct SystemKeyringMasterKeyProvider {
    service: String,
    account: String,
}

impl SystemKeyringMasterKeyProvider {
    /// 使用 NNDesk 默认服务名与账号标识创建系统密钥环后端。
    pub fn default_nndesk() -> Self {
        Self::new(KEYRING_SERVICE_NAME, KEYRING_ACCOUNT_NAME)
    }

    /// 使用自定义服务名与账号标识创建系统密钥环后端（便于多实例或独立隔离测试）。
    pub fn new(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            account: account.into(),
        }
    }

    /// 构造底层的 `keyring::Entry` 实例。
    fn entry(&self) -> Result<keyring::Entry, InfraError> {
        keyring::Entry::new(&self.service, &self.account).map_err(|err| InfraError::Keyring {
            reason: err.to_string(),
        })
    }
}

impl MasterKeyProvider for SystemKeyringMasterKeyProvider {
    /// 从系统密钥环读取 32 字节主密钥并立即装入 `Zeroizing` 容器。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        let entry = self.entry()?;
        match entry.get_secret() {
            Ok(raw) => {
                let raw = Zeroizing::new(raw);
                Ok(Some(bytes_to_master_key(&raw)?))
            }
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(InfraError::Keyring {
                reason: err.to_string(),
            }),
        }
    }

    /// 将 32 字节主密钥写入系统密钥环。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        let entry = self.entry()?;
        entry.set_secret(key).map_err(|err| InfraError::Keyring {
            reason: err.to_string(),
        })
    }

    /// 从系统密钥环删除主密钥；条目不存在时幂等返回成功。
    fn delete_master_key(&self) -> Result<(), InfraError> {
        let entry = self.entry()?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(InfraError::Keyring {
                reason: err.to_string(),
            }),
        }
    }

    fn provider_name(&self) -> &'static str {
        "os-keyring"
    }
}

/// 本地文件主密钥后端（用于无桌面密钥环的纯服务环境降级）；文件以 `0o600` 原子写入。
#[derive(Clone, Debug)]
pub struct LocalSealedKeyFileProvider {
    key_path: PathBuf,
}

impl LocalSealedKeyFileProvider {
    /// 绑定指定路径的本地主密钥文件（典型为 `<root>/vault.key`）。
    pub fn new(key_path: impl Into<PathBuf>) -> Self {
        Self {
            key_path: key_path.into(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalKeyFileDto {
    schema_version: u32,
    algorithm: String,
    created_at: String,
    master_key_b64: String,
}

impl MasterKeyProvider for LocalSealedKeyFileProvider {
    /// 读取并验证本地 `vault.key`，将解码后的 32 字节密钥立即放入 `Zeroizing`。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        let Some(raw) = read_bounded_key_file(&self.key_path)? else {
            return Ok(None);
        };
        let dto: LocalKeyFileDto = toml::from_str(&raw).map_err(|_| InfraError::VaultCorrupt {
            reason: "本地主密钥文件 TOML 结构无效".to_owned(),
        })?;
        if dto.schema_version != VAULT_KEY_SCHEMA_VERSION || dto.algorithm != VAULT_ALGORITHM {
            return Err(InfraError::VaultCorrupt {
                reason: format!(
                    "本地主密钥文件版本或算法不受支持（v{}, {}）",
                    dto.schema_version, dto.algorithm
                ),
            });
        }
        let decoded = Zeroizing::new(BASE64.decode(&dto.master_key_b64).map_err(|_| {
            InfraError::VaultCorrupt {
                reason: "本地主密钥 Base64 编码损坏".to_owned(),
            }
        })?);
        Ok(Some(bytes_to_master_key(&decoded)?))
    }

    /// 以原子替换与所有者私有权限保存本地主密钥文件。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        let dto = LocalKeyFileDto {
            schema_version: VAULT_KEY_SCHEMA_VERSION,
            algorithm: VAULT_ALGORITHM.to_owned(),
            created_at: Utc::now().to_rfc3339(),
            master_key_b64: BASE64.encode(key),
        };
        let encoded =
            Zeroizing::new(
                toml::to_string_pretty(&dto).map_err(|err| InfraError::Crypto {
                    reason: format!("序列化本地主密钥文件失败：{err}"),
                })?,
            );
        atomic_write_secret_file(&self.key_path, encoded.as_bytes())
    }

    /// 删除本地主密钥文件；不存在时幂等成功。
    fn delete_master_key(&self) -> Result<(), InfraError> {
        match fs::remove_file(&self.key_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(InfraError::storage_io("删除本地主密钥文件", err)),
        }
    }

    fn provider_name(&self) -> &'static str {
        "local-key-file"
    }
}

/// 口令派生加密主密钥文件后端：使用 Argon2id 派生包装密钥，再以 XChaCha20-Poly1305 加密封装主密钥落盘。
pub struct PassphraseKeyFileProvider {
    key_path: PathBuf,
    passphrase: Zeroizing<Vec<u8>>,
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WrappedKeyFileDto {
    schema_version: u32,
    kdf: String,
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
    salt_b64: String,
    nonce_b64: String,
    wrapped_key_b64: String,
}

impl PassphraseKeyFileProvider {
    /// 构造口令保护的加密主密钥文件后端，默认采用 OWASP 推荐 Argon2id 参数。
    pub fn new(
        key_path: impl Into<PathBuf>,
        passphrase: impl AsRef<[u8]>,
    ) -> Result<Self, InfraError> {
        Self::with_params(key_path, passphrase, 19_456, 2, 1)
    }

    /// 允许按场景配置 Argon2id 参数（须满足安全下限）构造口令保护主密钥后端。
    pub fn with_params(
        key_path: impl Into<PathBuf>,
        passphrase: impl AsRef<[u8]>,
        memory_kib: u32,
        iterations: u32,
        parallelism: u32,
    ) -> Result<Self, InfraError> {
        if passphrase.as_ref().is_empty() {
            return Err(InfraError::invalid_input(
                "passphrase",
                "加密保险库口令不能为空",
            ));
        }
        validate_kdf_params(memory_kib, iterations, parallelism)?;
        Ok(Self {
            key_path: key_path.into(),
            passphrase: Zeroizing::new(passphrase.as_ref().to_vec()),
            memory_kib,
            iterations,
            parallelism,
        })
    }
}

impl MasterKeyProvider for PassphraseKeyFileProvider {
    /// 使用 Argon2id 重新派生包装密钥并解封本地加密主密钥文件；口令错误时返回 `VaultKeyMismatch`。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        let Some(raw) = read_bounded_key_file(&self.key_path)? else {
            return Ok(None);
        };
        let dto: WrappedKeyFileDto =
            toml::from_str(&raw).map_err(|_| InfraError::VaultCorrupt {
                reason: "口令保护主密钥文件格式损坏".to_owned(),
            })?;
        if dto.schema_version != VAULT_KEY_SCHEMA_VERSION || dto.kdf != "argon2id-v19" {
            return Err(InfraError::VaultCorrupt {
                reason: "不支持的口令保护主密钥版本或 KDF".to_owned(),
            });
        }
        let salt = BASE64
            .decode(&dto.salt_b64)
            .map_err(|_| InfraError::VaultCorrupt {
                reason: "主密钥盐值 Base64 无效".to_owned(),
            })?;
        let nonce_bytes = BASE64
            .decode(&dto.nonce_b64)
            .map_err(|_| InfraError::VaultCorrupt {
                reason: "主密钥 nonce Base64 无效".to_owned(),
            })?;
        let nonce: [u8; XNONCE_BYTES] =
            nonce_bytes
                .try_into()
                .map_err(|_| InfraError::VaultCorrupt {
                    reason: "主密钥 nonce 长度无效".to_owned(),
                })?;
        let wrapped =
            BASE64
                .decode(&dto.wrapped_key_b64)
                .map_err(|_| InfraError::VaultCorrupt {
                    reason: "主密钥密文 Base64 无效".to_owned(),
                })?;

        let kek = derive_kek_argon2id(
            &self.passphrase,
            &salt,
            dto.memory_kib,
            dto.iterations,
            dto.parallelism,
        )?;
        let cipher =
            XChaCha20Poly1305::new_from_slice(kek.as_slice()).map_err(|_| InfraError::Crypto {
                reason: "初始化主密钥解封密码器失败".to_owned(),
            })?;
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(
                    &XNonce::from(nonce),
                    Payload {
                        msg: wrapped.as_slice(),
                        aad: KEY_WRAP_AAD,
                    },
                )
                .map_err(|_| InfraError::VaultKeyMismatch {
                    reason: "口令错误或主密钥文件已被篡改".to_owned(),
                })?,
        );
        Ok(Some(bytes_to_master_key(&plaintext)?))
    }

    /// 使用随机盐值与 Argon2id 派生包装密钥，将 32 字节主密钥以 XChaCha20-Poly1305 封装后原子落盘。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        let mut salt = [0u8; SALT_BYTES];
        getrandom::fill(&mut salt).map_err(|err| InfraError::Crypto {
            reason: format!("生成 KDF 随机盐值失败：{err}"),
        })?;
        let mut nonce = [0u8; XNONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(|err| InfraError::Crypto {
            reason: format!("生成封装随机 nonce 失败：{err}"),
        })?;
        let kek = derive_kek_argon2id(
            &self.passphrase,
            &salt,
            self.memory_kib,
            self.iterations,
            self.parallelism,
        )?;
        let cipher =
            XChaCha20Poly1305::new_from_slice(kek.as_slice()).map_err(|_| InfraError::Crypto {
                reason: "初始化主密钥封装密码器失败".to_owned(),
            })?;
        let wrapped = cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: key.as_slice(),
                    aad: KEY_WRAP_AAD,
                },
            )
            .map_err(|_| InfraError::Crypto {
                reason: "加密封装主密钥失败".to_owned(),
            })?;

        let dto = WrappedKeyFileDto {
            schema_version: VAULT_KEY_SCHEMA_VERSION,
            kdf: "argon2id-v19".to_owned(),
            memory_kib: self.memory_kib,
            iterations: self.iterations,
            parallelism: self.parallelism,
            salt_b64: BASE64.encode(salt),
            nonce_b64: BASE64.encode(nonce),
            wrapped_key_b64: BASE64.encode(wrapped),
        };
        let encoded = toml::to_string_pretty(&dto).map_err(|err| InfraError::Crypto {
            reason: format!("序列化加密主密钥文件失败：{err}"),
        })?;
        atomic_write_secret_file(&self.key_path, encoded.as_bytes())
    }

    /// 删除口令保护的主密钥文件。
    fn delete_master_key(&self) -> Result<(), InfraError> {
        match fs::remove_file(&self.key_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(InfraError::storage_io("删除加密主密钥文件", err)),
        }
    }

    fn provider_name(&self) -> &'static str {
        "passphrase-wrapped-key-file"
    }
}

/// 混合主密钥提供者：优先使用系统密钥环，仅在密钥环不可用时安全降级至本地文件后端。
pub struct HybridMasterKeyProvider {
    primary: Arc<dyn MasterKeyProvider>,
    fallback: Arc<dyn MasterKeyProvider>,
}

impl HybridMasterKeyProvider {
    /// 组合主后端（系统密钥环）与降级后端（本地加密或受限密钥文件）。
    pub fn new(primary: Arc<dyn MasterKeyProvider>, fallback: Arc<dyn MasterKeyProvider>) -> Self {
        Self { primary, fallback }
    }
}

impl MasterKeyProvider for HybridMasterKeyProvider {
    /// 优先从系统密钥环读取主密钥；若密钥环不可用或未命中则回退检查降级后端。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        match self.primary.load_master_key() {
            Ok(Some(key)) => Ok(Some(key)),
            Ok(None) => self.fallback.load_master_key(),
            Err(err) => {
                tracing::warn!(
                    primary = self.primary.provider_name(),
                    fallback = self.fallback.provider_name(),
                    error = %err,
                    "系统密钥环读取不可用，降级检查本地主密钥后端"
                );
                self.fallback.load_master_key()
            }
        }
    }

    /// 优先写入系统密钥环；仅当密钥环不可用时降级写入本地后端。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        match self.primary.store_master_key(key) {
            Ok(()) => Ok(()),
            Err(err) => {
                tracing::warn!(
                    primary = self.primary.provider_name(),
                    fallback = self.fallback.provider_name(),
                    error = %err,
                    "系统密钥环写入不可用，降级写入本地主密钥后端"
                );
                self.fallback.store_master_key(key)
            }
        }
    }

    /// 清理两个后端中残留的主密钥；若主后端仍残留密钥却删除失败，显式向上报错。
    fn delete_master_key(&self) -> Result<(), InfraError> {
        let primary_res = self.primary.delete_master_key();
        self.fallback.delete_master_key()?;
        if let Err(primary_err) = primary_res {
            if matches!(self.primary.load_master_key(), Ok(Some(_))) {
                return Err(primary_err);
            }
            tracing::warn!(
                primary = self.primary.provider_name(),
                error = %primary_err,
                "系统密钥环删除跳过（密钥环不可用或无残留条目）"
            );
        }
        Ok(())
    }

    fn provider_name(&self) -> &'static str {
        "hybrid-keyring-with-file-fallback"
    }
}

/// 纯内存主密钥提供者，供隔离测试与无盘运行使用，绝不触碰操作系统凭据管理器。
#[derive(Default)]
pub struct MemoryMasterKeyProvider {
    key: Mutex<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>>,
}

impl MemoryMasterKeyProvider {
    /// 创建空白内存主密钥提供者。
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用预置 32 字节主密钥初始化（用于测试密钥不匹配与重开解密场景）。
    pub fn with_key(key: [u8; MASTER_KEY_BYTES]) -> Self {
        Self {
            key: Mutex::new(Some(Zeroizing::new(key))),
        }
    }
}

impl MasterKeyProvider for MemoryMasterKeyProvider {
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        let guard = self.key.lock().map_err(|_| InfraError::Crypto {
            reason: "内存主密钥锁已中毒".to_owned(),
        })?;
        Ok(guard.as_ref().map(|item| Zeroizing::new(**item)))
    }

    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        let mut guard = self.key.lock().map_err(|_| InfraError::Crypto {
            reason: "内存主密钥锁已中毒".to_owned(),
        })?;
        *guard = Some(Zeroizing::new(*key));
        Ok(())
    }

    fn delete_master_key(&self) -> Result<(), InfraError> {
        let mut guard = self.key.lock().map_err(|_| InfraError::Crypto {
            reason: "内存主密钥锁已中毒".to_owned(),
        })?;
        *guard = None;
        Ok(())
    }

    fn provider_name(&self) -> &'static str {
        "memory"
    }
}

/// 读取并校验大小受限的普通主密钥文件，防止异常超大文件或符号链接触发 OOM。
fn read_bounded_key_file(path: &std::path::Path) -> Result<Option<Zeroizing<String>>, InfraError> {
    ensure_regular_or_missing(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.len() > MAX_KEY_FILE_BYTES => {
            return Err(InfraError::VaultCorrupt {
                reason: format!(
                    "主密钥文件大小（{} 字节）超过安全上限（{MAX_KEY_FILE_BYTES} 字节）",
                    meta.len()
                ),
            });
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(InfraError::storage_io("检查主密钥文件大小", err)),
    }
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(Zeroizing::new(text))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(InfraError::storage_io("读取主密钥文件", err)),
    }
}

/// 统一校验 Argon2id KDF 代价上限，防止恶意篡改密钥文件触发巨额内存分配 DoS。
fn validate_kdf_params(
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
) -> Result<Params, InfraError> {
    if memory_kib > MAX_KDF_MEMORY_KIB
        || iterations > MAX_KDF_ITERATIONS
        || parallelism > MAX_KDF_PARALLELISM
    {
        return Err(InfraError::VaultCorrupt {
            reason: format!(
                "主密钥 Argon2id 代价参数超出安全上限（m={memory_kib}, t={iterations}, p={parallelism}）"
            ),
        });
    }
    Params::new(memory_kib, iterations, parallelism, Some(MASTER_KEY_BYTES)).map_err(|err| {
        InfraError::VaultCorrupt {
            reason: format!("主密钥 Argon2id 参数无效：{err}"),
        }
    })
}

/// 使用 Argon2id v19 从口令与盐值派生 32 字节密钥封装密钥（KEK）。
fn derive_kek_argon2id(
    passphrase: &[u8],
    salt: &[u8],
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
) -> Result<Zeroizing<[u8; MASTER_KEY_BYTES]>, InfraError> {
    if salt.len() < 8 || salt.len() > 64 {
        return Err(InfraError::VaultCorrupt {
            reason: format!("主密钥 KDF 盐值长度非法（{} 字节）", salt.len()),
        });
    }
    let params = validate_kdf_params(memory_kib, iterations, parallelism)?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut kek = Zeroizing::new([0u8; MASTER_KEY_BYTES]);
    argon2
        .hash_password_into(passphrase, salt, kek.as_mut_slice())
        .map_err(|err| InfraError::Crypto {
            reason: format!("Argon2id 密钥派生失败：{err}"),
        })?;
    Ok(kek)
}

/// 将原始字节切片转换为定长 32 字节受 `Zeroizing` 保护的主密钥。
fn bytes_to_master_key(raw: &[u8]) -> Result<Zeroizing<[u8; MASTER_KEY_BYTES]>, InfraError> {
    let array: [u8; MASTER_KEY_BYTES] = raw.try_into().map_err(|_| InfraError::VaultCorrupt {
        reason: format!(
            "主密钥长度非法：期望 {MASTER_KEY_BYTES} 字节，实际 {} 字节",
            raw.len()
        ),
    })?;
    Ok(Zeroizing::new(array))
}
