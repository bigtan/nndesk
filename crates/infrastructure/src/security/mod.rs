//! 安全与凭据存储模块：系统密钥环优先的本地加密 `SecretVault`、Ed25519 节点身份种子与 Argon2id 无人值守密码管理。
//!
//! @author kongweiguang

pub mod identity;
pub mod key_provider;
pub mod vault;

pub use identity::{
    Argon2Params, NODE_IDENTITY_SEED_KEY, NodeIdentityStore, UNATTENDED_PASSWORD_HASH_KEY,
    UnattendedPasswordStore, hash_password_argon2id, seed_fingerprint, verify_password_argon2id,
};
pub use key_provider::{
    HybridMasterKeyProvider, LocalSealedKeyFileProvider, MasterKeyProvider,
    MemoryMasterKeyProvider, PassphraseKeyFileProvider, SystemKeyringMasterKeyProvider,
};
pub use vault::{EncryptedSecretVault, VAULT_SCHEMA_VERSION};
