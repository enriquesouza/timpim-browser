/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): encrypted storage for the password manager.
//!
//! Credentials live in a redb database (`password-vault.redb`) in the profile
//! directory, one record per (origin, username). When built with the optional
//! `legacy-sqlite-migration` feature, a legacy SQLite vault
//! (`password-vault.sqlite3`) found next to it is migrated automatically on
//! first open and left untouched on disk. Passwords are encrypted with
//! XChaCha20-Poly1305 under a random 32-byte vault key; plaintext passwords
//! never touch the disk. The vault key itself comes from a [`KeyProvider`]:
//!
//! * on macOS, [`KeychainKeyProvider`] keeps it in the login Keychain
//!   (generated on first use), so the database file alone is useless;
//! * elsewhere, and in tests, [`FileKeyProvider`] keeps it in a
//!   owner-only file next to the database. That protects against casual
//!   disclosure - backups of just the database, sync of the profile
//!   folder - but not against an attacker who can read the whole profile.
//!
//! This crate is only the storage layer. Form detection, the save prompt,
//! autofill and `navigator.credentials` wiring live in servoshell/script.

use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use redb::{
    Database, DatabaseError, ReadableDatabase, ReadableTable, StorageError, TableDefinition,
};
#[cfg(feature = "legacy-sqlite-migration")]
use rusqlite::Connection;
use url::{Host, Url};
use zeroize::{Zeroize, Zeroizing};

pub mod biometric;
pub mod import_csv;
pub mod totp;

pub use biometric::{authenticate_biometric, is_running_in_app_bundle};
pub use import_csv::PasswordImportSummary;

/// Errors returned by the password vault.
#[derive(Debug)]
pub enum PasswordError {
    /// The vault database could not be opened, queried or written.
    Database(String),
    /// Reading a legacy SQLite vault or migrating it to redb failed.
    Migration(String),
    /// The vault key could not be loaded or created.
    Key(String),
    /// Random bytes could not be generated.
    Random(String),
    /// A stored credential failed to decrypt (wrong key or corrupt row).
    Decrypt,
    /// A stored credential record is malformed.
    Corrupt(String),
    /// Biometric / LocalAuthentication verification failed unexpectedly.
    Biometric(String),
    /// A filesystem operation failed.
    Io(std::io::Error),
}

/// Alias for [`PasswordError`] used by biometric and embedder helpers.
pub type VaultError = PasswordError;

impl std::fmt::Display for PasswordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PasswordError::Database(error) => write!(f, "password database error: {error}"),
            PasswordError::Migration(message) => {
                write!(f, "password vault migration error: {message}")
            },
            PasswordError::Key(message) => write!(f, "password vault key error: {message}"),
            PasswordError::Random(message) => write!(f, "random generation failed: {message}"),
            PasswordError::Decrypt => write!(f, "stored credential could not be decrypted"),
            PasswordError::Corrupt(message) => {
                write!(f, "stored credential is corrupt: {message}")
            },
            PasswordError::Biometric(message) => {
                write!(f, "biometric authentication error: {message}")
            },
            PasswordError::Io(error) => write!(f, "password vault I/O error: {error}"),
        }
    }
}

impl std::error::Error for PasswordError {}

#[cfg(feature = "legacy-sqlite-migration")]
impl From<rusqlite::Error> for PasswordError {
    #[cold]
    fn from(error: rusqlite::Error) -> Self {
        PasswordError::Database(error.to_string())
    }
}

impl From<redb::DatabaseError> for PasswordError {
    #[cold]
    fn from(error: redb::DatabaseError) -> Self {
        PasswordError::Database(error.to_string())
    }
}

impl From<redb::TransactionError> for PasswordError {
    #[cold]
    fn from(error: redb::TransactionError) -> Self {
        PasswordError::Database(error.to_string())
    }
}

impl From<redb::TableError> for PasswordError {
    #[cold]
    fn from(error: redb::TableError) -> Self {
        PasswordError::Database(error.to_string())
    }
}

impl From<redb::StorageError> for PasswordError {
    #[cold]
    fn from(error: redb::StorageError) -> Self {
        PasswordError::Database(error.to_string())
    }
}

impl From<redb::CommitError> for PasswordError {
    #[cold]
    fn from(error: redb::CommitError) -> Self {
        PasswordError::Database(error.to_string())
    }
}

impl From<redb::Error> for PasswordError {
    #[cold]
    fn from(error: redb::Error) -> Self {
        PasswordError::Database(error.to_string())
    }
}

impl From<std::io::Error> for PasswordError {
    #[cold]
    fn from(error: std::io::Error) -> Self {
        PasswordError::Io(error)
    }
}

pub type Result<T> = std::result::Result<T, PasswordError>;

const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 24;

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|error| PasswordError::Random(error.to_string()))?;
    Ok(bytes)
}

/// Supplies the 32-byte vault encryption key, creating it on first use.
pub trait KeyProvider {
    fn vault_key(&self) -> Result<[u8; KEY_LEN]>;
}

/// A key provider with a fixed in-memory key. For tests and embedders
/// that manage the key themselves.
pub struct FixedKeyProvider(pub [u8; KEY_LEN]);

impl KeyProvider for FixedKeyProvider {
    fn vault_key(&self) -> Result<[u8; KEY_LEN]> {
        Ok(self.0)
    }
}

/// Keeps the vault key in a file (raw 32 bytes, owner-only permissions
/// on Unix), generating it on first use.
pub struct FileKeyProvider {
    path: PathBuf,
}

impl FileKeyProvider {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl KeyProvider for FileKeyProvider {
    fn vault_key(&self) -> Result<[u8; KEY_LEN]> {
        match std::fs::read(&self.path) {
            Ok(bytes) => bytes.try_into().map_err(|_| {
                PasswordError::Key(format!(
                    "vault key file {} does not hold {KEY_LEN} bytes",
                    self.path.display()
                ))
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let key = random_bytes::<KEY_LEN>()?;
                if let Some(parent) = self.path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                write_owner_only(&self.path, &key)?;
                Ok(key)
            },
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(unix)]
fn write_owner_only(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    std::io::Write::write_all(&mut file, bytes)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_owner_only(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes)?;
    Ok(())
}

/// Fork (timpim): keeps the vault key in the macOS login Keychain as a
/// generic password item, generating it on first use. The login Keychain
/// is unlocked with the user's session, so no extra prompt is needed in
/// the common case; Touch ID gating is a later slice.
#[cfg(target_os = "macos")]
pub struct KeychainKeyProvider {
    service: String,
    account: String,
}

#[cfg(target_os = "macos")]
impl KeychainKeyProvider {
    pub fn new(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            account: account.into(),
        }
    }

    /// The provider timpim uses for its profile password vault.
    pub fn timpim_default() -> Self {
        Self::new("timpim-password-vault", "vault-key-v1")
    }
}

#[cfg(target_os = "macos")]
impl KeyProvider for KeychainKeyProvider {
    fn vault_key(&self) -> Result<[u8; KEY_LEN]> {
        // Cache the key for the life of the process: every Keychain read can
        // raise a macOS access prompt when the binary is not yet on the
        // item's ACL, so a process must read at most once per item.
        use std::collections::HashMap;
        use std::sync::{Mutex, OnceLock};
        static CACHE: OnceLock<Mutex<HashMap<(String, String), [u8; KEY_LEN]>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let cache_key = (self.service.clone(), self.account.clone());
        if let Ok(guard) = cache.lock() {
            if let Some(key) = guard.get(&cache_key) {
                return Ok(*key);
            }
        }
        let key = self.vault_key_uncached()?;
        if let Ok(mut guard) = cache.lock() {
            guard.insert(cache_key, key);
        }
        Ok(key)
    }
}

#[cfg(target_os = "macos")]
impl KeychainKeyProvider {
    fn vault_key_uncached(&self) -> Result<[u8; KEY_LEN]> {
        use security_framework::passwords::{get_generic_password, set_generic_password};
        // `errSecItemNotFound` from Security.framework.
        const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
        match get_generic_password(&self.service, &self.account) {
            Ok(bytes) => bytes.try_into().map_err(|_| {
                PasswordError::Key("Keychain vault key does not hold 32 bytes".to_owned())
            }),
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => {
                let key = random_bytes::<KEY_LEN>()?;
                set_generic_password(&self.service, &self.account, &key)
                    .map_err(|error| PasswordError::Key(error.to_string()))?;
                Ok(key)
            },
            Err(error) => Err(PasswordError::Key(error.to_string())),
        }
    }
}

/// One stored credential, decrypted.
///
/// `Debug` redacts `password`, `notes`, and `totp_uri` (`"[REDACTED]"`).
/// [`Drop`] zeroizes `password`, `notes`, and `totp_uri`.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    pub origin: String,
    pub username: String,
    pub password: String,
    pub title: Option<String>,
    pub notes: Option<String>,
    pub totp_uri: Option<String>,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("origin", &self.origin)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("title", &self.title)
            .field("notes", &self.notes.as_ref().map(|_| "[REDACTED]"))
            .field("totp_uri", &self.totp_uri.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        self.password.zeroize();
        if let Some(ref mut notes) = self.notes {
            notes.zeroize();
        }
        if let Some(ref mut totp) = self.totp_uri {
            totp.zeroize();
        }
    }
}

/// Unencrypted metadata for a stored credential, returned by
/// [`PasswordVault::list_for_origin`] so an embedder can render an account
/// chooser without decrypting any passwords until one is picked.
///
/// Never contains `password` or `totp_uri`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct StoredCredentialMeta {
    pub origin: String,
    pub username: String,
    pub created_unix_ms: i64,
    pub updated_unix_ms: i64,
    pub title: Option<String>,
    pub has_totp: bool,
}

/// Non-secret summary of a stored website account returned by
/// [`PasswordVault::list_accounts_summary`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct AccountSummary {
    pub origin: String,
    pub username: String,
    pub title: Option<String>,
    pub has_totp: bool,
}

/// Encrypted v2 payload stored inside the AEAD ciphertext.
///
/// New optional fields carry `#[serde(default)]` for forward/backward compatibility.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SecretRecordPayload {
    password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    totp_uri: Option<String>,
}

impl std::fmt::Debug for SecretRecordPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretRecordPayload")
            .field("password", &"[REDACTED]")
            .field("title", &self.title)
            .field("notes", &self.notes.as_ref().map(|_| "[REDACTED]"))
            .field("totp_uri", &self.totp_uri.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Drop for SecretRecordPayload {
    fn drop(&mut self) {
        self.password.zeroize();
        if let Some(ref mut notes) = self.notes {
            notes.zeroize();
        }
        if let Some(ref mut totp) = self.totp_uri {
            totp.zeroize();
        }
    }
}

/// The redb table holding one record per (origin, username).
const CREDENTIALS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("credentials");

/// The redb table tracking origins where `navigator.credentials.preventSilentAccess()`
/// has been called. Presence with a non-zero value marks silent access blocked.
const SILENT_ACCESS_BLOCKED: TableDefinition<&str, u8> =
    TableDefinition::new("silent_access_blocked");

/// Cap redb's in-memory page cache instead of inheriting the 1 GiB default.
/// The password vault stores small encrypted credential records per origin/username.
const VAULT_REDB_CACHE_SIZE: usize = 1024 * 1024;

#[inline]
fn redb_builder() -> redb::Builder {
    let mut builder = Database::builder();
    builder.set_cache_size(VAULT_REDB_CACHE_SIZE);
    builder
}

/// Legacy record format version (ciphertext holds raw UTF-8 password bytes).
const VALUE_VERSION: u8 = 1;
/// Extended record format version (unencrypted non-secret header + AEAD-encrypted JSON payload).
const VALUE_VERSION_V2: u8 = 2;
/// `version` + `nonce` + `created_unix_ms` + `updated_unix_ms`.
const VALUE_HEADER_LEN: usize = 1 + NONCE_LEN + 8 + 8;
/// `VALUE_HEADER_LEN` + `flags` (1) + `header_title_len` (2).
const VALUE_HEADER_LEN_V2: usize = VALUE_HEADER_LEN + 1 + 2;
const V2_FLAG_HAS_TOTP: u8 = 1 << 0;
const V2_FLAG_HAS_TITLE: u8 = 1 << 1;
const MAX_HEADER_TITLE_BYTES: usize = 1024;

/// Inline stack buffer for credential keys/prefixes, avoiding heap allocations for typical
/// origin + username keys up to 128 bytes.
enum KeyBuf {
    Inline { buf: [u8; 128], len: usize },
    Heap(Vec<u8>),
}

impl KeyBuf {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(vec) => vec.as_slice(),
        }
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[inline]
    fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Inline { buf, len } => buf[..len].to_vec(),
            Self::Heap(vec) => vec,
        }
    }
}

/// Stable redb key for a credential: `[origin_len: u64 BE][origin][username]`.
/// The length prefix keeps origins with common prefixes unambiguous and gives
/// `get_for_origin` a contiguous, username-ordered key range to scan.
#[inline]
fn encode_key(origin: &str, username: &str) -> KeyBuf {
    let origin_bytes = origin.as_bytes();
    let username_bytes = username.as_bytes();
    let total_len = 8 + origin_bytes.len() + username_bytes.len();
    let len_bytes = (origin_bytes.len() as u64).to_be_bytes();
    if total_len <= 128 {
        let mut buf = [0u8; 128];
        buf[..8].copy_from_slice(&len_bytes);
        let origin_end = 8 + origin_bytes.len();
        buf[8..origin_end].copy_from_slice(origin_bytes);
        buf[origin_end..total_len].copy_from_slice(username_bytes);
        KeyBuf::Inline {
            buf,
            len: total_len,
        }
    } else {
        let mut key = Vec::with_capacity(total_len);
        key.extend_from_slice(&len_bytes);
        key.extend_from_slice(origin_bytes);
        key.extend_from_slice(username_bytes);
        KeyBuf::Heap(key)
    }
}

/// The key prefix shared by every credential stored for `origin`.
#[inline]
fn encode_origin_prefix(origin: &str) -> KeyBuf {
    let origin_bytes = origin.as_bytes();
    let total_len = 8 + origin_bytes.len();
    let len_bytes = (origin_bytes.len() as u64).to_be_bytes();
    if total_len <= 128 {
        let mut buf = [0u8; 128];
        buf[..8].copy_from_slice(&len_bytes);
        buf[8..total_len].copy_from_slice(origin_bytes);
        KeyBuf::Inline {
            buf,
            len: total_len,
        }
    } else {
        let mut prefix = Vec::with_capacity(total_len);
        prefix.extend_from_slice(&len_bytes);
        prefix.extend_from_slice(origin_bytes);
        KeyBuf::Heap(prefix)
    }
}

/// Byte offset just past the origin part of a record key.
#[inline]
fn origin_end(key: &[u8]) -> Result<usize> {
    if key.len() < 8 {
        return Err(PasswordError::Corrupt(
            "credential key is shorter than its origin length prefix".to_owned(),
        ));
    }
    let mut length_bytes = [0u8; 8];
    length_bytes.copy_from_slice(&key[..8]);
    let origin_len = usize::try_from(u64::from_be_bytes(length_bytes)).map_err(|_| {
        PasswordError::Corrupt("credential key origin length overflows usize".to_owned())
    })?;
    let end = 8usize.checked_add(origin_len).ok_or_else(|| {
        PasswordError::Corrupt("credential key origin length overflows".to_owned())
    })?;
    if end > key.len() {
        return Err(PasswordError::Corrupt(
            "credential key is shorter than its origin length prefix says".to_owned(),
        ));
    }
    Ok(end)
}

#[inline]
fn decode_origin(key: &[u8]) -> Result<String> {
    let end = origin_end(key)?;
    std::str::from_utf8(&key[8..end])
        .map(str::to_owned)
        .map_err(|error| PasswordError::Corrupt(format!("credential origin is not UTF-8: {error}")))
}

#[inline]
fn decode_username(key: &[u8]) -> Result<String> {
    let end = origin_end(key)?;
    std::str::from_utf8(&key[end..])
        .map(str::to_owned)
        .map_err(|error| {
            PasswordError::Corrupt(format!("credential username is not UTF-8: {error}"))
        })
}

/// Legacy v1 record layout (used by legacy SQLite migration and tests):
/// `[version u8 = 1][nonce 24][created_unix_ms i64 BE][updated_unix_ms i64 BE][ciphertext]`.
#[cfg(any(feature = "legacy-sqlite-migration", test))]
fn encode_value(
    nonce: &[u8; NONCE_LEN],
    ciphertext: &[u8],
    created_unix_ms: i64,
    updated_unix_ms: i64,
) -> Vec<u8> {
    let mut value = Vec::with_capacity(VALUE_HEADER_LEN + ciphertext.len());
    value.push(VALUE_VERSION);
    value.extend_from_slice(nonce);
    value.extend_from_slice(&created_unix_ms.to_be_bytes());
    value.extend_from_slice(&updated_unix_ms.to_be_bytes());
    value.extend_from_slice(ciphertext);
    value
}

struct DecodedRecordMeta {
    version: u8,
    nonce: [u8; NONCE_LEN],
    created_unix_ms: i64,
    updated_unix_ms: i64,
    header_len: usize,
    title: Option<String>,
    has_totp: bool,
}

#[inline]
fn decode_value_meta(bytes: &[u8]) -> Result<DecodedRecordMeta> {
    if bytes.is_empty() {
        return Err(PasswordError::Corrupt(
            "credential record is empty".to_owned(),
        ));
    }
    let version = bytes[0];
    match version {
        VALUE_VERSION => {
            if bytes.len() < VALUE_HEADER_LEN {
                return Err(PasswordError::Corrupt(format!(
                    "credential record is {} bytes long, shorter than its {VALUE_HEADER_LEN}-byte header",
                    bytes.len()
                )));
            }
            let mut nonce = [0u8; NONCE_LEN];
            nonce.copy_from_slice(&bytes[1..1 + NONCE_LEN]);
            let mut created_bytes = [0u8; 8];
            created_bytes.copy_from_slice(&bytes[1 + NONCE_LEN..1 + NONCE_LEN + 8]);
            let mut updated_bytes = [0u8; 8];
            updated_bytes.copy_from_slice(&bytes[1 + NONCE_LEN + 8..VALUE_HEADER_LEN]);
            Ok(DecodedRecordMeta {
                version,
                nonce,
                created_unix_ms: i64::from_be_bytes(created_bytes),
                updated_unix_ms: i64::from_be_bytes(updated_bytes),
                header_len: VALUE_HEADER_LEN,
                title: None,
                has_totp: false,
            })
        },
        VALUE_VERSION_V2 => {
            if bytes.len() < VALUE_HEADER_LEN_V2 {
                return Err(PasswordError::Corrupt(format!(
                    "v2 credential record is {} bytes long, shorter than its {VALUE_HEADER_LEN_V2}-byte header",
                    bytes.len()
                )));
            }
            let mut nonce = [0u8; NONCE_LEN];
            nonce.copy_from_slice(&bytes[1..1 + NONCE_LEN]);
            let mut created_bytes = [0u8; 8];
            created_bytes.copy_from_slice(&bytes[1 + NONCE_LEN..1 + NONCE_LEN + 8]);
            let mut updated_bytes = [0u8; 8];
            updated_bytes.copy_from_slice(&bytes[1 + NONCE_LEN + 8..VALUE_HEADER_LEN]);
            let flags = bytes[VALUE_HEADER_LEN];
            let title_len =
                u16::from_be_bytes([bytes[VALUE_HEADER_LEN + 1], bytes[VALUE_HEADER_LEN + 2]])
                    as usize;
            let header_len = VALUE_HEADER_LEN_V2.checked_add(title_len).ok_or_else(|| {
                PasswordError::Corrupt("v2 credential header length overflows".to_owned())
            })?;
            if bytes.len() < header_len {
                return Err(PasswordError::Corrupt(format!(
                    "v2 credential record is {} bytes long, shorter than its {header_len}-byte header",
                    bytes.len()
                )));
            }
            let has_totp = (flags & V2_FLAG_HAS_TOTP) != 0;
            let title = if (flags & V2_FLAG_HAS_TITLE) != 0 || title_len > 0 {
                let raw_title = std::str::from_utf8(&bytes[VALUE_HEADER_LEN_V2..header_len])
                    .map_err(|error| {
                        PasswordError::Corrupt(format!(
                            "v2 credential header title is not UTF-8: {error}"
                        ))
                    })?;
                if raw_title.is_empty() {
                    None
                } else {
                    Some(raw_title.to_owned())
                }
            } else {
                None
            };
            Ok(DecodedRecordMeta {
                version,
                nonce,
                created_unix_ms: i64::from_be_bytes(created_bytes),
                updated_unix_ms: i64::from_be_bytes(updated_bytes),
                header_len,
                title,
                has_totp,
            })
        },
        other => Err(PasswordError::Corrupt(format!(
            "unsupported credential record version {other}"
        ))),
    }
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn normalize_trimmed_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn normalize_notes_opt(value: Option<&str>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty()).map(str::to_owned)
}

fn ensure_schema(db: &Database) -> Result<()> {
    // Fast path: all tables already exist, which is the common case for every
    // open after the first one. Opening a missing table fails in a read
    // transaction, so the write transaction (and its fsync) only runs when a
    // table really has to be created. A table with a mismatched type also
    // fails here and is reported by the write transaction below.
    let read_txn = db.begin_read()?;
    let tables_exist = read_txn.open_table(CREDENTIALS_TABLE).is_ok()
        && read_txn.open_table(SILENT_ACCESS_BLOCKED).is_ok();
    drop(read_txn);
    if tables_exist {
        return Ok(());
    }

    let write_txn = db.begin_write()?;
    {
        write_txn.open_table(CREDENTIALS_TABLE)?;
        write_txn.open_table(SILENT_ACCESS_BLOCKED)?;
    }
    write_txn.commit()?;
    Ok(())
}

fn create_redb(path: &Path) -> Result<Database> {
    let db = redb_builder().create(path)?;
    ensure_schema(&db)?;
    Ok(db)
}

fn open_redb(path: &Path) -> Result<Database> {
    // Verify the file without writing to it. A writable open with
    // `set_check_integrity_on_open(true)` repairs and commits the database
    // (header write + fsync) on every open, even for a cleanly closed vault; a
    // read-only checked open verifies the integrity without modifying the file.
    match redb_builder()
        .set_check_integrity_on_open(true)
        .open_read_only(path)
    {
        Ok(read_only) => drop(read_only),
        Err(error @ DatabaseError::Storage(StorageError::Corrupted(_))) => {
            return Err(PasswordError::Database(format!(
                "redb vault {} is corrupted: {error}",
                path.display()
            )));
        },
        // A database that needs recovery (for example after a crash) is refused
        // read-only; fall through to the writable open below, which repairs it
        // once. Other errors (not a database, locked, I/O) are reported by the
        // writable open without modifying the file.
        Err(_) => {},
    }
    let db = redb_builder().open(path)?;
    ensure_schema(&db)?;
    Ok(db)
}

/// Path of the legacy SQLite vault replaced by `path`, next to it:
/// `password-vault.redb` -> `password-vault.sqlite3`.
fn legacy_sqlite_path(path: &Path) -> PathBuf {
    path.with_extension("sqlite3")
}

/// Temporary file used while migrating so a failed migration never leaves a
/// half-populated redb file at the real path.
#[cfg(feature = "legacy-sqlite-migration")]
fn migration_temp_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".migrating");
    PathBuf::from(os)
}

/// Whether a usable redb vault file exists at `path`. A zero-byte file is
/// treated as absent: a crash between creating the file and writing its
/// header/schema can leave one behind, and redb's `open` rejects an empty file.
fn redb_vault_exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0)
}

/// Whether a legacy SQLite vault worth migrating exists at `path`. A zero-byte
/// file is treated as absent: it cannot hold any credential (the old engine
/// would simply have initialized its schema there), and reading it would fail
/// with "no such table".
fn legacy_vault_exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0)
}

/// One raw row read from the legacy SQLite vault.
#[cfg(feature = "legacy-sqlite-migration")]
struct LegacyRow {
    origin: String,
    username: String,
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
    created_unix_ms: i64,
    updated_unix_ms: i64,
}

/// Run the legacy `SELECT` with the given connection flags. Only issues a
/// `SELECT`; the caller decides which flags to try.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn query_legacy_rows(
    legacy_path: &Path,
    flags: rusqlite::OpenFlags,
) -> std::result::Result<Vec<LegacyRow>, rusqlite::Error> {
    let connection = Connection::open_with_flags(legacy_path, flags)?;
    // Wait briefly for a writer that still holds the legacy database open
    // (for example an older instance) instead of failing right away.
    connection.busy_timeout(std::time::Duration::from_secs(2))?;
    let mut statement = connection.prepare(
        "SELECT origin, username, nonce, ciphertext, created_unix_ms, updated_unix_ms
         FROM credentials
         ORDER BY origin, username",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(LegacyRow {
            origin: row.get(0)?,
            username: row.get(1)?,
            nonce: row.get(2)?,
            ciphertext: row.get(3)?,
            created_unix_ms: row.get(4)?,
            updated_unix_ms: row.get(5)?,
        })
    })?;
    let mut result = Vec::new();
    for row in rows {
        result.push(row?);
    }
    Ok(result)
}

/// Read every credential from the legacy SQLite vault. Only `SELECT` statements
/// are issued and the legacy file is never removed. A read-only open keeps a
/// clean legacy database byte-for-byte untouched; if the read fails (for
/// example a WAL-mode database that still needs its `-wal` file recovered, or
/// one locked by an older instance), retry once with read-write access so
/// SQLite can recover the WAL/lock state while still only reading rows.
/// Returns `(key, value)` pairs encoded for redb.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn read_legacy_rows(legacy_path: &Path) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let read_only_flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let rows = match query_legacy_rows(legacy_path, read_only_flags) {
        Ok(rows) => rows,
        Err(read_only_error) => {
            let read_write_flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            query_legacy_rows(legacy_path, read_write_flags).map_err(|read_write_error| {
                PasswordError::Migration(format!(
                    "could not read legacy SQLite vault {} read-only ({read_only_error}) or read-write ({read_write_error})",
                    legacy_path.display()
                ))
            })?
        },
    };

    let mut encoded = Vec::with_capacity(rows.len());
    for LegacyRow {
        origin,
        username,
        nonce,
        ciphertext,
        created_unix_ms,
        updated_unix_ms,
    } in rows
    {
        let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|nonce: Vec<u8>| {
            PasswordError::Migration(format!(
                "legacy credential for ({origin}, {username}) has a {}-byte nonce instead of {NONCE_LEN}",
                nonce.len()
            ))
        })?;
        encoded.push((
            encode_key(&origin, &username).into_vec(),
            encode_value(&nonce, &ciphertext, created_unix_ms, updated_unix_ms),
        ));
    }
    Ok(encoded)
}

/// Copy the legacy SQLite vault at `legacy_path` into a new redb vault at
/// `redb_path`, atomically: the database is built in a temporary file and
/// renamed into place only after every row is committed. On any failure the
/// temporary file is removed, no file appears at `redb_path`, and the legacy
/// SQLite file is never modified or deleted.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn migrate_legacy_sqlite(legacy_path: &Path, redb_path: &Path) -> Result<Database> {
    // Read the whole legacy vault before touching the redb path so that an
    // unreadable legacy database fails without creating an empty redb file.
    let rows = read_legacy_rows(legacy_path)?;

    let temp_path = migration_temp_path(redb_path);
    match std::fs::remove_file(&temp_path) {
        Ok(()) => {},
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
        Err(error) => {
            return Err(PasswordError::Migration(format!(
                "could not remove stale migration file {}: {error}",
                temp_path.display()
            )));
        },
    }

    let db = redb_builder().create(&temp_path).map_err(|error| {
        PasswordError::Migration(format!(
            "could not create redb vault {}: {error}",
            temp_path.display()
        ))
    })?;
    let fill = (|| -> Result<()> {
        let write_txn = db.begin_write()?;
        {
            let mut table = write_txn.open_table(CREDENTIALS_TABLE)?;
            for (key, value) in &rows {
                table.insert(key.as_slice(), value.as_slice())?;
            }
            write_txn.open_table(SILENT_ACCESS_BLOCKED)?;
        }
        write_txn.commit()?;
        Ok(())
    })();
    if let Err(error) = fill {
        drop(db);
        let _ = std::fs::remove_file(&temp_path);
        return Err(PasswordError::Migration(format!(
            "could not write migrated credentials into {}: {error}",
            redb_path.display()
        )));
    }
    drop(db);
    if let Err(error) = std::fs::rename(&temp_path, redb_path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(PasswordError::Migration(format!(
            "could not move migrated redb vault into {}: {error}",
            redb_path.display()
        )));
    }
    open_redb(redb_path).map_err(|error| {
        PasswordError::Migration(format!(
            "migrated redb vault {} could not be reopened: {error}",
            redb_path.display()
        ))
    })
}

#[cfg(not(feature = "legacy-sqlite-migration"))]
#[cold]
fn migrate_legacy_sqlite(legacy_path: &Path, redb_path: &Path) -> Result<Database> {
    log::warn!(
        "Legacy SQLite password vault {} found without {}, but the `legacy-sqlite-migration` \
         feature is disabled; creating a fresh redb vault and leaving the legacy file untouched.",
        legacy_path.display(),
        redb_path.display()
    );
    create_redb(redb_path)
}

/// The encrypted credential vault.
pub struct PasswordVault {
    db: Database,
    cipher: XChaCha20Poly1305,
}

impl PasswordVault {
    /// Open (creating if needed) the redb vault at `path`, using the key from
    /// `provider`.
    ///
    /// If `path` does not exist yet (or is a zero-byte leftover from an
    /// interrupted creation) and a legacy SQLite vault exists next to it
    /// (`<name>.sqlite3`, e.g. `password-vault.sqlite3` beside
    /// `password-vault.redb`), its credentials are migrated first. The legacy
    /// file is left untouched. A failed migration returns an error and never
    /// creates an empty vault at `path`.
    pub fn open(path: &Path, provider: &dyn KeyProvider) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let has_redb_vault = redb_vault_exists(path);
        let db = if has_redb_vault {
            open_redb(path)?
        } else {
            // A zero-byte file is not a usable vault; remove the leftover so
            // redb can initialize `path` (or the temp+rename migration can
            // publish there on every platform, since rename does not replace an
            // existing file on Windows).
            if path.exists() {
                std::fs::remove_file(path)?;
            }
            let legacy_path = legacy_sqlite_path(path);
            if legacy_vault_exists(&legacy_path) {
                migrate_legacy_sqlite(&legacy_path, path)?
            } else {
                create_redb(path)?
            }
        };
        let key = provider.vault_key()?;
        let cipher = XChaCha20Poly1305::new((&key).into());
        Ok(Self { db, cipher })
    }

    /// Open an in-memory vault. Useful for tests and ephemeral profiles.
    pub fn open_in_memory(provider: &dyn KeyProvider) -> Result<Self> {
        let db = redb_builder().create_with_backend(redb::backends::InMemoryBackend::new())?;
        ensure_schema(&db)?;
        let key = provider.vault_key()?;
        let cipher = XChaCha20Poly1305::new((&key).into());
        Ok(Self { db, cipher })
    }

    /// Store `password` for (`origin`, `username`), replacing any existing
    /// password for the same pair while preserving any existing `title`,
    /// `notes`, `totp_uri`, and `created_unix_ms`.
    ///
    /// Explicitly saving a credential for `origin` also resets its persisted
    /// `preventSilentAccess` flag to `false` in the same transaction.
    pub fn put(&self, origin: &str, username: &str, password: &str) -> Result<()> {
        let now_ms = unix_now_ms();
        let key = encode_key(origin, username);
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(CREDENTIALS_TABLE)?;
            let (created_unix_ms, preserved_title, preserved_notes, preserved_totp_uri) = {
                match table.get(key.as_slice())? {
                    Some(existing) => {
                        let raw = existing.value();
                        let created = decode_value_meta(raw)
                            .map(|meta| meta.created_unix_ms)
                            .unwrap_or(now_ms);
                        let (title, notes, totp_uri) = match self.decrypt_record(
                            key.as_slice(),
                            raw,
                            origin.to_owned(),
                            username.to_owned(),
                        ) {
                            Ok(mut existing_cred) => {
                                existing_cred.password.zeroize();
                                (
                                    existing_cred.title.take(),
                                    existing_cred.notes.take(),
                                    existing_cred.totp_uri.take(),
                                )
                            },
                            Err(_) => (None, None, None),
                        };
                        (created, title, notes, totp_uri)
                    },
                    None => (now_ms, None, None, None),
                }
            };
            let value = self.encode_v2_record(
                key.as_slice(),
                password,
                preserved_title.as_deref(),
                preserved_notes.as_deref(),
                preserved_totp_uri.as_deref(),
                created_unix_ms,
                now_ms,
            )?;
            table.insert(key.as_slice(), value.as_slice())?;
        }
        {
            let mut silent = write_txn.open_table(SILENT_ACCESS_BLOCKED)?;
            silent.remove(origin)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Store a complete credential (`password`, optional `title`, `notes`, and
    /// `totp_uri`) for (`origin`, `username`), encrypting all secrets inside
    /// the same AEAD ciphertext.
    ///
    /// Preserves `created_unix_ms` when overwriting an existing entry and
    /// resets `preventSilentAccess` for `origin`.
    pub fn put_full(
        &self,
        origin: &str,
        username: &str,
        password: &str,
        title: Option<&str>,
        notes: Option<&str>,
        totp_uri: Option<&str>,
    ) -> Result<()> {
        let now_ms = unix_now_ms();
        let key = encode_key(origin, username);
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(CREDENTIALS_TABLE)?;
            let created_unix_ms = match table.get(key.as_slice())? {
                Some(existing) => decode_value_meta(existing.value())
                    .map(|meta| meta.created_unix_ms)
                    .unwrap_or(now_ms),
                None => now_ms,
            };
            let value = self.encode_v2_record(
                key.as_slice(),
                password,
                title,
                notes,
                totp_uri,
                created_unix_ms,
                now_ms,
            )?;
            table.insert(key.as_slice(), value.as_slice())?;
        }
        {
            let mut silent = write_txn.open_table(SILENT_ACCESS_BLOCKED)?;
            silent.remove(origin)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn apply_imported_rows(
        &self,
        rows: &[import_csv::ImportedRow],
        summary: &mut PasswordImportSummary,
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let now_ms = unix_now_ms();
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(CREDENTIALS_TABLE)?;
            let mut silent = write_txn.open_table(SILENT_ACCESS_BLOCKED)?;

            for row in rows {
                let key = encode_key(&row.origin, &row.username);
                let (created_unix_ms, existing_cred, existed) = {
                    match table.get(key.as_slice())? {
                        Some(existing) => {
                            let raw = existing.value();
                            let created = decode_value_meta(raw)
                                .map(|meta| meta.created_unix_ms)
                                .unwrap_or(now_ms);
                            let decrypted = if row.title.is_none()
                                || row.notes.is_none()
                                || row.totp_uri.is_none()
                            {
                                self.decrypt_record(
                                    key.as_slice(),
                                    raw,
                                    row.origin.clone(),
                                    row.username.clone(),
                                )
                                .ok()
                            } else {
                                None
                            };
                            (created, decrypted, true)
                        },
                        None => (now_ms, None, false),
                    }
                };

                let merged_title = row
                    .title
                    .as_deref()
                    .or_else(|| existing_cred.as_ref().and_then(|c| c.title.as_deref()));
                let merged_notes = row
                    .notes
                    .as_deref()
                    .or_else(|| existing_cred.as_ref().and_then(|c| c.notes.as_deref()));
                let merged_totp = row
                    .totp_uri
                    .as_deref()
                    .or_else(|| existing_cred.as_ref().and_then(|c| c.totp_uri.as_deref()));

                let value = self.encode_v2_record(
                    key.as_slice(),
                    &row.password,
                    merged_title,
                    merged_notes,
                    merged_totp,
                    created_unix_ms,
                    now_ms,
                )?;
                table.insert(key.as_slice(), value.as_slice())?;
                silent.remove(row.origin.as_str())?;

                if existed {
                    summary.updated += 1;
                } else {
                    summary.imported += 1;
                }
                if row.totp_uri.is_some() {
                    summary.totp_imported += 1;
                }
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Persist whether silent credential access (`navigator.credentials.get({mediation: "silent"})`)
    /// is blocked for `origin` across browser restarts.
    pub fn set_silent_access_blocked(&self, origin: &str, blocked: bool) -> Result<()> {
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(SILENT_ACCESS_BLOCKED)?;
            if blocked {
                table.insert(origin, 1u8)?;
            } else {
                table.remove(origin)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Whether `origin` has silent credential access blocked (e.g. after calling
    /// `navigator.credentials.preventSilentAccess()`).
    pub fn is_silent_access_blocked(&self, origin: &str) -> Result<bool> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(SILENT_ACCESS_BLOCKED)?;
        Ok(table.get(origin)?.is_some_and(|flag| flag.value() != 0))
    }

    /// Metadata for every credential stored for `origin`, ordered by username,
    /// without decrypting any password. Intended for mediated `get()` account
    /// choosers and management UIs.
    pub fn list_for_origin(&self, origin: &str) -> Result<Vec<StoredCredentialMeta>> {
        let prefix = encode_origin_prefix(origin);
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(CREDENTIALS_TABLE)?;
        let mut entries = Vec::new();
        for entry in table.range(prefix.as_slice()..)? {
            let (key, value) = entry?;
            let key_bytes = key.value();
            if !key_bytes.starts_with(prefix.as_slice()) {
                break;
            }
            let username = decode_username(key_bytes)?;
            let meta = decode_value_meta(value.value())?;
            entries.push(StoredCredentialMeta {
                origin: origin.to_owned(),
                username,
                created_unix_ms: meta.created_unix_ms,
                updated_unix_ms: meta.updated_unix_ms,
                title: meta.title,
                has_totp: meta.has_totp,
            });
        }
        Ok(entries)
    }

    /// All credentials stored for `origin`, decrypted, ordered by username.
    pub fn get_for_origin(&self, origin: &str) -> Result<Vec<Credential>> {
        let prefix = encode_origin_prefix(origin);
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(CREDENTIALS_TABLE)?;
        let mut credentials = Vec::new();
        for entry in table.range(prefix.as_slice()..)? {
            let (key, value) = entry?;
            let key_bytes = key.value();
            if !key_bytes.starts_with(prefix.as_slice()) {
                break;
            }
            let username = decode_username(key_bytes)?;
            credentials.push(self.decrypt_record(
                key_bytes,
                value.value(),
                origin.to_owned(),
                username,
            )?);
        }
        Ok(credentials)
    }

    /// Find all decrypted credentials matching `raw_url`: exact origin matches
    /// first, followed by same-registrable-site sibling subdomains (handling
    /// multi-part TLDs like `.com.br`, `.co.uk`, `.org.br`, `.gov.br`,
    /// `.net.br` without cross-site leaking to public suffixes or IP addresses).
    ///
    /// Never matches non-`http(s)` origins or `*.internal` entries (such as
    /// `https://timpim-ai.internal`).
    pub fn find_credentials_for_url(&self, raw_url: &str) -> Result<Vec<Credential>> {
        let Some(target) = parse_http_origin_details(raw_url) else {
            return Ok(Vec::new());
        };

        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(CREDENTIALS_TABLE)?;
        let mut matched: Vec<((u8, u8, String, String), Credential)> = Vec::new();

        for entry in table.range(..)? {
            let (key, value) = entry?;
            let key_bytes = key.value();
            let stored_origin = decode_origin(key_bytes)?;
            let Some(rank) = match_origin_rank(&target, &stored_origin) else {
                continue;
            };
            let username = decode_username(key_bytes)?;
            let cred = self.decrypt_record(
                key_bytes,
                value.value(),
                stored_origin.clone(),
                username.clone(),
            )?;
            matched.push(((rank.0, rank.1, stored_origin, username), cred));
        }

        matched.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(matched.into_iter().map(|(_, cred)| cred).collect())
    }

    /// List non-secret summaries (`origin`, `username`, `title`, `has_totp`) of
    /// stored `http(s)` website accounts without decrypting passwords or TOTP
    /// secrets. Excludes non-`http(s)` and `*.internal` origins.
    pub fn list_accounts_summary(&self, query: Option<&str>) -> Result<Vec<AccountSummary>> {
        let filter = query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);

        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(CREDENTIALS_TABLE)?;
        let mut accounts = Vec::new();

        for entry in table.range(..)? {
            let (key, value) = entry?;
            let key_bytes = key.value();
            let end = origin_end(key_bytes)?;
            let origin = std::str::from_utf8(&key_bytes[8..end])
                .map(str::to_owned)
                .map_err(|error| {
                    PasswordError::Corrupt(format!("credential origin is not UTF-8: {error}"))
                })?;
            if !is_public_http_origin(&origin) {
                continue;
            }
            let username = std::str::from_utf8(&key_bytes[end..])
                .map(str::to_owned)
                .map_err(|error| {
                    PasswordError::Corrupt(format!("credential username is not UTF-8: {error}"))
                })?;
            let meta = decode_value_meta(value.value())?;

            if let Some(ref q) = filter {
                let matches_query = origin.to_lowercase().contains(q)
                    || username.to_lowercase().contains(q)
                    || meta
                        .title
                        .as_ref()
                        .is_some_and(|title| title.to_lowercase().contains(q));
                if !matches_query {
                    continue;
                }
            }

            accounts.push(AccountSummary {
                origin,
                username,
                title: meta.title,
                has_totp: meta.has_totp,
            });
        }

        accounts.sort_by(|a, b| {
            a.origin
                .cmp(&b.origin)
                .then_with(|| a.username.cmp(&b.username))
        });
        Ok(accounts)
    }

    /// Generate the current RFC 6238 TOTP code for `cred` at `now_unix_secs`
    /// if the credential has a valid `totp_uri` / Base32 secret.
    pub fn generate_totp_for_credential(cred: &Credential, now_unix_secs: u64) -> Option<String> {
        cred.totp_uri
            .as_deref()
            .and_then(|uri| totp::generate_totp_from_uri(uri, now_unix_secs))
    }

    /// The decrypted password for (`origin`, `username`), if one is stored.
    pub fn get_password(&self, origin: &str, username: &str) -> Result<Option<String>> {
        self.get(origin, username)
    }

    /// The password for (`origin`, `username`), if one is stored.
    pub fn get(&self, origin: &str, username: &str) -> Result<Option<String>> {
        let key = encode_key(origin, username);
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(CREDENTIALS_TABLE)?;
        let Some(value) = table.get(key.as_slice())? else {
            return Ok(None);
        };
        let mut cred = self.decrypt_record(
            key.as_slice(),
            value.value(),
            origin.to_owned(),
            username.to_owned(),
        )?;
        let password = std::mem::take(&mut cred.password);
        if let Some(ref mut notes) = cred.notes {
            notes.zeroize();
        }
        if let Some(ref mut totp) = cred.totp_uri {
            totp.zeroize();
        }
        Ok(Some(password))
    }

    /// Remove the credential for (`origin`, `username`). Returns whether
    /// one was stored.
    pub fn remove(&self, origin: &str, username: &str) -> Result<bool> {
        let key = encode_key(origin, username);
        let write_txn = self.db.begin_write()?;
        let removed = {
            let mut table = write_txn.open_table(CREDENTIALS_TABLE)?;
            table.remove(key.as_slice())?.is_some()
        };
        write_txn.commit()?;
        Ok(removed)
    }

    /// Origins that have at least one stored credential, sorted, without
    /// decrypting anything. For management UIs.
    pub fn origins(&self) -> Result<Vec<String>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(CREDENTIALS_TABLE)?;
        let mut origins = std::collections::BTreeSet::new();
        for entry in table.range(..)? {
            let (key, _value) = entry?;
            origins.insert(decode_origin(key.value())?);
        }
        Ok(origins.into_iter().collect())
    }

    /// Every stored `(origin, username)` pair, sorted, without decrypting any
    /// password. For the password-manager UI's list view.
    pub fn list_stored(&self) -> Result<Vec<(String, String)>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(CREDENTIALS_TABLE)?;
        let mut pairs = Vec::new();
        for entry in table.range(..)? {
            let (key, _value) = entry?;
            let key_bytes = key.value();
            let end = origin_end(key_bytes)?;
            let origin = std::str::from_utf8(&key_bytes[8..end])
                .map(str::to_owned)
                .map_err(|error| {
                    PasswordError::Corrupt(format!("credential origin is not UTF-8: {error}"))
                })?;
            let username = std::str::from_utf8(&key_bytes[end..])
                .map(str::to_owned)
                .map_err(|error| {
                    PasswordError::Corrupt(format!("credential username is not UTF-8: {error}"))
                })?;
            pairs.push((origin, username));
        }
        pairs.sort();
        Ok(pairs)
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_v2_record(
        &self,
        key_bytes: &[u8],
        password: &str,
        title: Option<&str>,
        notes: Option<&str>,
        totp_uri: Option<&str>,
        created_unix_ms: i64,
        updated_unix_ms: i64,
    ) -> Result<Vec<u8>> {
        let norm_title = normalize_trimmed_opt(title);
        let norm_notes = normalize_notes_opt(notes);
        let norm_totp = normalize_trimmed_opt(totp_uri);

        let header_title = norm_title
            .as_deref()
            .map(|t| truncate_utf8_prefix(t, MAX_HEADER_TITLE_BYTES))
            .unwrap_or("");
        let header_title_bytes = header_title.as_bytes();
        let flags = (u8::from(norm_totp.is_some()) * V2_FLAG_HAS_TOTP)
            | (u8::from(!header_title_bytes.is_empty()) * V2_FLAG_HAS_TITLE);

        let nonce = random_bytes::<NONCE_LEN>()?;
        let header_len = VALUE_HEADER_LEN_V2 + header_title_bytes.len();
        let mut header = Vec::with_capacity(header_len);
        header.push(VALUE_VERSION_V2);
        header.extend_from_slice(&nonce);
        header.extend_from_slice(&created_unix_ms.to_be_bytes());
        header.extend_from_slice(&updated_unix_ms.to_be_bytes());
        header.push(flags);
        header.extend_from_slice(&(header_title_bytes.len() as u16).to_be_bytes());
        header.extend_from_slice(header_title_bytes);

        let payload = SecretRecordPayload {
            password: password.to_owned(),
            title: norm_title,
            notes: norm_notes,
            totp_uri: norm_totp,
        };
        let plaintext_json = Zeroizing::new(serde_json::to_vec(&payload).map_err(|error| {
            PasswordError::Corrupt(format!("failed to serialize credential payload: {error}"))
        })?);

        let mut aad = Vec::with_capacity(key_bytes.len() + header.len());
        aad.extend_from_slice(key_bytes);
        aad.extend_from_slice(&header);

        let ciphertext = self
            .cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: &plaintext_json,
                    aad: &aad,
                },
            )
            .map_err(|_| PasswordError::Decrypt)?;

        let mut out = header;
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    fn decrypt_record(
        &self,
        key_bytes: &[u8],
        raw_value: &[u8],
        origin: String,
        username: String,
    ) -> Result<Credential> {
        let meta = decode_value_meta(raw_value)?;
        let nonce = XNonce::from(meta.nonce);
        let ciphertext = &raw_value[meta.header_len..];

        match meta.version {
            VALUE_VERSION => {
                let mut plaintext = Zeroizing::new(
                    self.cipher
                        .decrypt(&nonce, ciphertext)
                        .map_err(|_| PasswordError::Decrypt)?,
                );
                let raw_bytes = std::mem::take(&mut *plaintext);
                let password = String::from_utf8(raw_bytes).map_err(|error| {
                    let mut bytes = error.into_bytes();
                    bytes.zeroize();
                    PasswordError::Decrypt
                })?;
                Ok(Credential {
                    origin,
                    username,
                    password,
                    title: None,
                    notes: None,
                    totp_uri: None,
                })
            },
            VALUE_VERSION_V2 => {
                let mut aad = Vec::with_capacity(key_bytes.len() + meta.header_len);
                aad.extend_from_slice(key_bytes);
                aad.extend_from_slice(&raw_value[..meta.header_len]);

                let plaintext = Zeroizing::new(
                    self.cipher
                        .decrypt(
                            &nonce,
                            Payload {
                                msg: ciphertext,
                                aad: &aad,
                            },
                        )
                        .map_err(|_| PasswordError::Decrypt)?,
                );
                let mut payload: SecretRecordPayload =
                    serde_json::from_slice(&plaintext).map_err(|error| {
                        PasswordError::Corrupt(format!(
                            "stored v2 credential payload is malformed: {error}"
                        ))
                    })?;
                Ok(Credential {
                    origin,
                    username,
                    password: std::mem::take(&mut payload.password),
                    title: payload.title.take(),
                    notes: payload.notes.take(),
                    totp_uri: payload.totp_uri.take(),
                })
            },
            other => Err(PasswordError::Corrupt(format!(
                "unsupported credential record version {other}"
            ))),
        }
    }
}

pub(crate) enum OriginParse {
    Valid(String),
    NonHttp,
    Internal,
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedHttpOrigin {
    origin: String,
    scheme: String,
    host: String,
    port: u16,
    registrable_site: Option<String>,
    is_ip: bool,
}

fn is_internal_domain(domain: &str) -> bool {
    let trimmed = domain.trim_end_matches('.');
    trimmed.eq_ignore_ascii_case("internal") || trimmed.to_ascii_lowercase().ends_with(".internal")
}

struct PubDomainRules {
    rules: std::collections::HashSet<String>,
    wildcards: std::collections::HashSet<String>,
    exceptions: std::collections::HashSet<String>,
}

impl PubDomainRules {
    fn parse(content: &str) -> Self {
        let mut out = Self {
            rules: std::collections::HashSet::new(),
            wildcards: std::collections::HashSet::new(),
            exceptions: std::collections::HashSet::new(),
        };
        for line in content
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("//"))
        {
            if let Some(stripped) = line.strip_prefix('!') {
                out.exceptions.insert(stripped.to_owned());
            } else if let Some(stripped) = line.strip_prefix("*.") {
                out.wildcards.insert(stripped.to_owned());
            } else {
                out.rules.insert(line.to_owned());
            }
        }
        out
    }

    fn suffix_pair_without_trailing_dot<'a>(&self, domain: &'a str) -> (&'a str, &'a str) {
        let mut suffix = domain;
        let mut prev_suffix = domain;
        for (index, _) in domain.match_indices('.') {
            let next_suffix = &domain[index + 1..];
            if self.exceptions.contains(suffix) {
                return (next_suffix, suffix);
            }
            if self.wildcards.contains(next_suffix) || self.rules.contains(suffix) {
                return (suffix, prev_suffix);
            }
            prev_suffix = suffix;
            suffix = next_suffix;
        }
        (suffix, prev_suffix)
    }

    fn is_public_suffix_normalized(&self, domain: &str) -> bool {
        match domain.find('.') {
            None => !domain.is_empty(),
            Some(index) => {
                (!self.exceptions.contains(domain) && self.wildcards.contains(&domain[index + 1..]))
                    || self.rules.contains(domain)
            },
        }
    }
}

static PUBLIC_SUFFIX_RULES: std::sync::LazyLock<PubDomainRules> = std::sync::LazyLock::new(|| {
    PubDomainRules::parse(include_str!(
        "../default-resources/resources/public_domains.txt"
    ))
});

fn is_multitenant_hosting_domain(normalized: &str) -> bool {
    const MULTI_TENANT_SUFFIXES: &[&str] = &[
        "amazonaws.com",
        "amazonaws.com.cn",
        "appspot.com",
        "azurestaticapps.net",
        "azurewebsites.net",
        "backblazeb2.com",
        "b-cdn.net",
        "blogspot.com",
        "bubbleapps.io",
        "carrd.co",
        "cloudapp.azure.com",
        "cloudfront.net",
        "cloudflareaccess.com",
        "cloudwaysapps.com",
        "compute.amazonaws.com",
        "compute-1.amazonaws.com",
        "deno.dev",
        "digitaloceanspaces.com",
        "duckdns.org",
        "dynu.net",
        "elasticbeanstalk.com",
        "execute-api.amazonaws.com",
        "firebaseapp.com",
        "fly.dev",
        "framer.app",
        "framer.website",
        "github.io",
        "gitlab.io",
        "glitch.me",
        "herokuapp.com",
        "herokuapp.ssl.com",
        "koyeb.app",
        "myshopify.com",
        "netlify.app",
        "netlify.com",
        "ngrok-free.app",
        "ngrok-free.dev",
        "ngrok.io",
        "now.sh",
        "ondigitalocean.app",
        "onrender.com",
        "pages.dev",
        "pythonanywhere.com",
        "r2.dev",
        "railway.app",
        "render.com",
        "repl.co",
        "replit.app",
        "s3.amazonaws.com",
        "squarespace.com",
        "storage.googleapis.com",
        "supabase.co",
        "supabase.in",
        "surge.sh",
        "trycloudflare.com",
        "tumblr.com",
        "up.railway.app",
        "vercel.app",
        "web.app",
        "webflow.io",
        "wixsite.com",
        "wordpress.com",
        "workers.dev",
    ];
    MULTI_TENANT_SUFFIXES.iter().any(|suffix| {
        normalized == *suffix
            || (normalized.len() > suffix.len()
                && normalized.ends_with(suffix)
                && normalized.as_bytes()[normalized.len() - suffix.len() - 1] == b'.')
    })
}

/// Extract the registrable domain (`eTLD+1`) using Servo's full Public Suffix List,
/// returning `None` for single-label hosts (e.g. `localhost`), bare public suffixes
/// (e.g. `com.br`, `com.uy`, `com.pe`), numeric/invalid hosts, or shared multi-tenant
/// hosting suffixes (forcing exact-origin matching to prevent cross-tenant leaks).
fn extract_registrable_site(domain: &str) -> Option<String> {
    let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || is_internal_domain(&normalized) {
        return None;
    }
    let labels: Vec<&str> = normalized.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|label| label.is_empty()) {
        return None;
    }
    if labels
        .last()
        .is_some_and(|tld| *tld == "localhost" || tld.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if is_multitenant_hosting_domain(&normalized) {
        return None;
    }

    let (public, registrable) = PUBLIC_SUFFIX_RULES.suffix_pair_without_trailing_dot(&normalized);
    if public == registrable || PUBLIC_SUFFIX_RULES.is_public_suffix_normalized(registrable) {
        return None;
    }
    Some(registrable.to_owned())
}

fn is_valid_scheme_prefix(prefix: &str) -> bool {
    let mut chars = prefix.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn parse_http_origin_outcome(raw: &str) -> std::result::Result<ParsedHttpOrigin, OriginParse> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(OriginParse::Invalid);
    }

    let candidate = if let Some(idx) = trimmed.find("://") {
        let scheme = &trimmed[..idx];
        if !is_valid_scheme_prefix(scheme) {
            return Err(OriginParse::Invalid);
        }
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(OriginParse::NonHttp);
        }
        trimmed.to_owned()
    } else {
        let authority_end = trimmed.find(['/', '?', '#']).unwrap_or(trimmed.len());
        let authority = &trimmed[..authority_end];
        if authority.starts_with('[') {
            format!("https://{trimmed}")
        } else if let Some((before_colon, after_colon)) = authority.split_once(':') {
            let is_port = !before_colon.is_empty()
                && !after_colon.is_empty()
                && after_colon.len() <= 5
                && after_colon.bytes().all(|b| b.is_ascii_digit());
            if is_port {
                format!("https://{trimmed}")
            } else if is_valid_scheme_prefix(before_colon) {
                return Err(OriginParse::NonHttp);
            } else {
                return Err(OriginParse::Invalid);
            }
        } else {
            format!("https://{trimmed}")
        }
    };

    let url = Url::parse(&candidate).map_err(|_| OriginParse::Invalid)?;
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(OriginParse::NonHttp);
    }
    let Some(host) = url.host() else {
        return Err(OriginParse::Invalid);
    };

    let (host_str, registrable_site, is_ip) = match host {
        Host::Domain(domain) => {
            let clean = domain.trim_end_matches('.');
            if clean.is_empty() {
                return Err(OriginParse::Invalid);
            }
            if is_internal_domain(clean) {
                return Err(OriginParse::Internal);
            }
            let site = extract_registrable_site(clean);
            (clean.to_owned(), site, false)
        },
        Host::Ipv4(ip) => (ip.to_string(), None, true),
        Host::Ipv6(ip) => (format!("[{ip}]"), None, true),
    };

    let port = url.port_or_known_default().ok_or(OriginParse::Invalid)?;
    let origin = url.origin().ascii_serialization();
    if origin == "null" {
        return Err(OriginParse::Invalid);
    }

    Ok(ParsedHttpOrigin {
        origin,
        scheme: scheme.to_owned(),
        host: host_str,
        port,
        registrable_site,
        is_ip,
    })
}

pub(crate) fn canonicalize_http_origin(raw: &str) -> OriginParse {
    match parse_http_origin_outcome(raw) {
        Ok(parsed) => OriginParse::Valid(parsed.origin),
        Err(reason) => reason,
    }
}

pub(crate) fn is_valid_totp_or_empty(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty() || totp::is_valid_totp_input(trimmed)
}

fn parse_http_origin_details(raw: &str) -> Option<ParsedHttpOrigin> {
    parse_http_origin_outcome(raw).ok()
}

fn is_public_http_origin(raw: &str) -> bool {
    let trimmed = raw.trim();
    let has_http_scheme = trimmed
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    has_http_scheme && parse_http_origin_details(trimmed).is_some()
}

fn match_origin_rank(target: &ParsedHttpOrigin, stored_origin: &str) -> Option<(u8, u8)> {
    let stored = parse_http_origin_details(stored_origin)?;
    if stored.origin == target.origin {
        return Some((0, 0));
    }
    if target.is_ip || stored.is_ip {
        return None;
    }
    let target_site = target.registrable_site.as_deref()?;
    let stored_site = stored.registrable_site.as_deref()?;
    if target_site != stored_site {
        return None;
    }

    // Never downgrade an HTTPS credential onto a plain HTTP target.
    if target.scheme == "http" && stored.scheme == "https" {
        return None;
    }

    let host_rank = if stored.host == target.host {
        0
    } else if stored.host == target_site || stored.host == format!("www.{target_site}") {
        1
    } else {
        2
    };

    if stored.scheme == target.scheme && stored.port == target.port {
        Some((1, host_rank))
    } else if target.scheme == "https"
        && stored.scheme == "http"
        && target.port == 443
        && stored.port == 80
    {
        Some((2, host_rank))
    } else {
        None
    }
}

fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod test {
    use super::*;

    fn test_key() -> FixedKeyProvider {
        FixedKeyProvider([7; KEY_LEN])
    }

    #[test]
    fn put_get_roundtrip_and_overwrite() {
        let vault = PasswordVault::open_in_memory(&test_key()).unwrap();
        vault
            .put("https://example.com", "alice", "correct horse")
            .unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("correct horse".to_owned())
        );
        vault
            .put("https://example.com", "alice", "new pass")
            .unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("new pass".to_owned())
        );
        assert_eq!(vault.get("https://example.com", "bob").unwrap(), None);
    }

    #[test]
    fn get_for_origin_and_remove() {
        let vault = PasswordVault::open_in_memory(&test_key()).unwrap();
        vault.put("https://example.com", "bob", "b-pass").unwrap();
        vault.put("https://example.com", "alice", "a-pass").unwrap();
        vault
            .put("https://other.example", "alice", "x-pass")
            .unwrap();

        let credentials = vault.get_for_origin("https://example.com").unwrap();
        assert_eq!(credentials.len(), 2);
        assert_eq!(credentials[0].username, "alice");
        assert_eq!(credentials[0].password, "a-pass");
        assert_eq!(
            vault.origins().unwrap(),
            vec![
                "https://example.com".to_owned(),
                "https://other.example".to_owned()
            ]
        );

        assert!(vault.remove("https://example.com", "alice").unwrap());
        assert!(!vault.remove("https://example.com", "alice").unwrap());
        assert_eq!(vault.get("https://example.com", "alice").unwrap(), None);
    }

    #[test]
    fn list_stored_shows_pairs_without_passwords() {
        let vault = PasswordVault::open_in_memory(&test_key()).unwrap();
        vault.put("https://example.com", "bob", "b-pass").unwrap();
        vault.put("https://example.com", "alice", "a-pass").unwrap();
        vault
            .put("https://other.example", "alice", "x-pass")
            .unwrap();
        assert_eq!(
            vault.list_stored().unwrap(),
            vec![
                ("https://example.com".to_owned(), "alice".to_owned()),
                ("https://example.com".to_owned(), "bob".to_owned()),
                ("https://other.example".to_owned(), "alice".to_owned()),
            ]
        );
    }

    #[test]
    fn passwords_are_not_plaintext_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("passwords.redb");
        {
            let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
            vault
                .put("https://example.com", "alice", "my-very-secret-password")
                .unwrap();
        }
        let on_disk = std::fs::read(&db_path).unwrap();
        assert!(
            !on_disk
                .windows(b"my-very-secret-password".len())
                .any(|window| window == b"my-very-secret-password"),
            "plaintext password found in the vault database file"
        );
        // And the same file decrypts again with the same key.
        let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("my-very-secret-password".to_owned())
        );
    }

    #[test]
    fn wrong_key_cannot_decrypt() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("passwords.redb");
        {
            let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
            vault.put("https://example.com", "alice", "secret").unwrap();
        }
        let other = FixedKeyProvider([9; KEY_LEN]);
        let vault = PasswordVault::open(&db_path, &other).unwrap();
        assert!(matches!(
            vault.get("https://example.com", "alice"),
            Err(PasswordError::Decrypt)
        ));
    }

    #[test]
    fn reopen_preserves_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("passwords.redb");
        {
            let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
            vault.put("https://example.com", "alice", "a-pass").unwrap();
            vault.put("https://example.com", "bob", "b-pass").unwrap();
            vault
                .put("https://other.example", "alice", "x-pass")
                .unwrap();
        }
        {
            let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
            assert_eq!(
                vault.get("https://example.com", "alice").unwrap(),
                Some("a-pass".to_owned())
            );
            assert_eq!(
                vault.get_for_origin("https://example.com").unwrap(),
                vec![
                    Credential {
                        origin: "https://example.com".to_owned(),
                        username: "alice".to_owned(),
                        password: "a-pass".to_owned(),
                        title: None,
                        notes: None,
                        totp_uri: None,
                    },
                    Credential {
                        origin: "https://example.com".to_owned(),
                        username: "bob".to_owned(),
                        password: "b-pass".to_owned(),
                        title: None,
                        notes: None,
                        totp_uri: None,
                    },
                ]
            );
            assert_eq!(
                vault.list_stored().unwrap(),
                vec![
                    ("https://example.com".to_owned(), "alice".to_owned()),
                    ("https://example.com".to_owned(), "bob".to_owned()),
                    ("https://other.example".to_owned(), "alice".to_owned()),
                ]
            );
            assert!(vault.remove("https://example.com", "alice").unwrap());
        }
        let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
        assert_eq!(vault.get("https://example.com", "alice").unwrap(), None);
        assert_eq!(
            vault.origins().unwrap(),
            vec![
                "https://example.com".to_owned(),
                "https://other.example".to_owned()
            ]
        );
    }

    /// Write a legacy SQLite vault (the old schema) with the given rows,
    /// encrypted with the same vault key the tests use for redb.
    #[cfg(feature = "legacy-sqlite-migration")]
    fn create_legacy_sqlite(path: &Path, provider: &FixedKeyProvider) {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE credentials (
                    origin TEXT NOT NULL,
                    username TEXT NOT NULL,
                    nonce BLOB NOT NULL,
                    ciphertext BLOB NOT NULL,
                    created_unix_ms INTEGER NOT NULL,
                    updated_unix_ms INTEGER NOT NULL,
                    PRIMARY KEY (origin, username)
                );",
            )
            .unwrap();
        let cipher = XChaCha20Poly1305::new((&provider.0).into());
        let rows = [
            ("https://example.com", "alice", "legacy-a", 1000i64, 2000i64),
            ("https://example.com", "bob", "legacy-b", 1001, 2001),
            ("https://other.example", "alice", "legacy-x", 1002, 2002),
        ];
        for (origin, username, password, created_unix_ms, updated_unix_ms) in rows {
            let nonce = [0x42u8; NONCE_LEN];
            let ciphertext = cipher
                .encrypt((&nonce).into(), password.as_bytes())
                .unwrap();
            connection
                .execute(
                    "INSERT INTO credentials
                        (origin, username, nonce, ciphertext, created_unix_ms, updated_unix_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        origin,
                        username,
                        nonce.as_slice(),
                        ciphertext,
                        created_unix_ms,
                        updated_unix_ms
                    ],
                )
                .unwrap();
        }
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[test]
    fn migrates_legacy_sqlite_vault_and_keeps_it_intact() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("passwords.sqlite3");
        let redb_path = dir.path().join("passwords.redb");
        create_legacy_sqlite(&legacy_path, &test_key());
        let legacy_before = std::fs::read(&legacy_path).unwrap();

        let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("legacy-a".to_owned())
        );
        assert_eq!(
            vault.get("https://example.com", "bob").unwrap(),
            Some("legacy-b".to_owned())
        );
        assert_eq!(
            vault.get("https://other.example", "alice").unwrap(),
            Some("legacy-x".to_owned())
        );
        assert_eq!(vault.get("https://example.com", "carol").unwrap(), None);
        assert_eq!(
            vault.get_for_origin("https://example.com").unwrap(),
            vec![
                Credential {
                    origin: "https://example.com".to_owned(),
                    username: "alice".to_owned(),
                    password: "legacy-a".to_owned(),
                    title: None,
                    notes: None,
                    totp_uri: None,
                },
                Credential {
                    origin: "https://example.com".to_owned(),
                    username: "bob".to_owned(),
                    password: "legacy-b".to_owned(),
                    title: None,
                    notes: None,
                    totp_uri: None,
                },
            ]
        );
        assert_eq!(
            vault.list_stored().unwrap(),
            vec![
                ("https://example.com".to_owned(), "alice".to_owned()),
                ("https://example.com".to_owned(), "bob".to_owned()),
                ("https://other.example".to_owned(), "alice".to_owned()),
            ]
        );
        // Writes after the migration land in the redb vault.
        vault
            .put("https://example.com", "carol", "new-pass")
            .unwrap();
        drop(vault);

        // The redb vault is in place, no temp file is left, and the legacy
        // SQLite file is still next to it, untouched.
        assert!(redb_path.exists());
        assert!(!migration_temp_path(&redb_path).exists());
        assert!(legacy_path.exists());
        assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_before);

        // Reopening reads only redb (it must not re-migrate or overwrite the
        // newly saved credential with legacy rows).
        let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("legacy-a".to_owned())
        );
        assert_eq!(
            vault.get("https://example.com", "carol").unwrap(),
            Some("new-pass".to_owned())
        );
        assert_eq!(
            vault.get("https://other.example", "alice").unwrap(),
            Some("legacy-x".to_owned())
        );
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[test]
    fn existing_redb_vault_ignores_legacy_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("passwords.sqlite3");
        let redb_path = dir.path().join("passwords.redb");
        {
            let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
            vault
                .put("https://example.com", "alice", "redb-pass")
                .unwrap();
        }
        create_legacy_sqlite(&legacy_path, &test_key());

        let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("redb-pass".to_owned())
        );
        assert_eq!(vault.get("https://example.com", "bob").unwrap(), None);
        assert_eq!(vault.get("https://other.example", "alice").unwrap(), None);
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[test]
    fn corrupt_legacy_sqlite_fails_without_creating_redb_vault() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("passwords.sqlite3");
        let redb_path = dir.path().join("passwords.redb");
        let garbage =
            b"this is not a sqlite database, just garbage bytes that fill the header area";
        std::fs::write(&legacy_path, garbage).unwrap();

        let error = PasswordVault::open(&redb_path, &test_key())
            .err()
            .expect("migrating a corrupt legacy vault must fail");
        assert!(
            matches!(&error, PasswordError::Migration(_)),
            "unexpected error: {error}"
        );
        assert!(
            !redb_path.exists(),
            "a failed migration must not create a redb vault"
        );
        assert!(!migration_temp_path(&redb_path).exists());
        assert_eq!(std::fs::read(&legacy_path).unwrap(), garbage);
    }

    #[test]
    fn corrupt_redb_vault_fails_and_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("passwords.redb");
        let garbage = b"not a redb database, just garbage bytes planted at the vault path";
        std::fs::write(&db_path, garbage).unwrap();

        let error = PasswordVault::open(&db_path, &test_key())
            .err()
            .expect("opening a corrupt redb vault must fail");
        assert!(
            matches!(&error, PasswordError::Database(_)),
            "unexpected error: {error}"
        );
        assert_eq!(std::fs::read(&db_path).unwrap(), garbage);
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[test]
    fn zero_byte_redb_with_legacy_sqlite_still_migrates() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("passwords.sqlite3");
        let redb_path = dir.path().join("passwords.redb");
        create_legacy_sqlite(&legacy_path, &test_key());
        let legacy_before = std::fs::read(&legacy_path).unwrap();
        // Simulate a crash between creating the redb file and writing its
        // header/schema: an empty file must not shadow the legacy vault.
        std::fs::write(&redb_path, b"").unwrap();
        assert_eq!(std::fs::metadata(&redb_path).unwrap().len(), 0);

        let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("legacy-a".to_owned())
        );
        assert_eq!(
            vault.get("https://other.example", "alice").unwrap(),
            Some("legacy-x".to_owned())
        );
        assert_eq!(vault.list_stored().unwrap().len(), 3);
        drop(vault);

        assert!(std::fs::metadata(&redb_path).unwrap().len() > 0);
        assert!(!migration_temp_path(&redb_path).exists());
        assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_before);

        // And the migrated vault reopens normally.
        let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
        assert_eq!(
            vault.get("https://example.com", "bob").unwrap(),
            Some("legacy-b".to_owned())
        );
    }

    #[test]
    fn zero_byte_redb_without_legacy_initializes() {
        let dir = tempfile::tempdir().unwrap();
        let redb_path = dir.path().join("passwords.redb");
        std::fs::write(&redb_path, b"").unwrap();

        let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
        vault.put("https://example.com", "alice", "a-pass").unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("a-pass".to_owned())
        );
    }

    #[test]
    fn zero_byte_legacy_sqlite_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("passwords.sqlite3");
        let redb_path = dir.path().join("passwords.redb");
        std::fs::write(&legacy_path, b"").unwrap();

        let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
        vault.put("https://example.com", "alice", "a-pass").unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("a-pass".to_owned())
        );
        drop(vault);

        assert!(redb_path.exists());
        // The empty legacy placeholder is left untouched.
        assert_eq!(std::fs::metadata(&legacy_path).unwrap().len(), 0);
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[test]
    fn wal_mode_legacy_sqlite_migrates() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("passwords.sqlite3");
        let redb_path = dir.path().join("passwords.redb");
        create_legacy_sqlite(&legacy_path, &test_key());
        {
            let connection = Connection::open(&legacy_path).unwrap();
            let mode: String = connection
                .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "wal");
        }

        let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("legacy-a".to_owned())
        );
        assert_eq!(vault.list_stored().unwrap().len(), 3);
        assert!(legacy_path.exists());
    }

    #[cfg(not(feature = "legacy-sqlite-migration"))]
    #[test]
    fn legacy_sqlite_is_left_untouched_without_migration_feature() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("passwords.sqlite3");
        let redb_path = dir.path().join("passwords.redb");
        let legacy_bytes = b"SQLite format 3\0legacy placeholder";
        std::fs::write(&legacy_path, legacy_bytes).unwrap();

        let vault = PasswordVault::open(&redb_path, &test_key()).unwrap();
        vault.put("https://example.com", "alice", "a-pass").unwrap();
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("a-pass".to_owned())
        );
        drop(vault);

        assert!(redb_path.exists());
        assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);
    }

    #[test]
    fn ensure_schema_is_read_only_when_table_exists() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("passwords.redb");
        let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
        vault.put("https://example.com", "alice", "a-pass").unwrap();
        let before = std::fs::read(&db_path).unwrap();
        ensure_schema(&vault.db).unwrap();
        let after = std::fs::read(&db_path).unwrap();
        assert_eq!(
            before, after,
            "ensure_schema wrote to a vault that already has the credentials table"
        );
        assert_eq!(
            vault.get("https://example.com", "alice").unwrap(),
            Some("a-pass".to_owned())
        );
    }

    #[test]
    fn silent_access_blocked_persists_across_reopen_and_resets_on_put() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("passwords.redb");
        {
            let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
            assert!(
                !vault
                    .is_silent_access_blocked("https://example.com")
                    .unwrap()
            );
            vault
                .set_silent_access_blocked("https://example.com", true)
                .unwrap();
            vault
                .set_silent_access_blocked("https://other.example", true)
                .unwrap();
            assert!(
                vault
                    .is_silent_access_blocked("https://example.com")
                    .unwrap()
            );
            assert!(
                vault
                    .is_silent_access_blocked("https://other.example")
                    .unwrap()
            );
        }
        // State persists across vault close and reopen.
        {
            let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
            assert!(
                vault
                    .is_silent_access_blocked("https://example.com")
                    .unwrap()
            );
            assert!(
                vault
                    .is_silent_access_blocked("https://other.example")
                    .unwrap()
            );
            assert!(
                !vault
                    .is_silent_access_blocked("https://unknown.example")
                    .unwrap()
            );

            // Saving a credential for an origin clears only that origin's flag.
            vault
                .put("https://example.com", "alice", "new-secret")
                .unwrap();
            assert!(
                !vault
                    .is_silent_access_blocked("https://example.com")
                    .unwrap()
            );
            assert!(
                vault
                    .is_silent_access_blocked("https://other.example")
                    .unwrap()
            );

            // Explicitly clearing works as well.
            vault
                .set_silent_access_blocked("https://other.example", false)
                .unwrap();
            assert!(
                !vault
                    .is_silent_access_blocked("https://other.example")
                    .unwrap()
            );
        }
        // Resets persist across another reopen.
        let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
        assert!(
            !vault
                .is_silent_access_blocked("https://example.com")
                .unwrap()
        );
        assert!(
            !vault
                .is_silent_access_blocked("https://other.example")
                .unwrap()
        );
    }

    #[test]
    fn list_for_origin_reads_metadata_without_decrypting_and_get_password_decrypts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("passwords.redb");
        {
            let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
            vault.put("https://example.com", "bob", "b-pass").unwrap();
            vault.put("https://example.com", "alice", "a-pass").unwrap();
            // Ensure an origin sharing a string prefix does not bleed into results.
            vault
                .put("https://example.com.other", "carol", "c-pass")
                .unwrap();
        }

        // Open with the WRONG key: `list_for_origin` must still succeed because it
        // reads only keys and record headers without decrypting passwords.
        let wrong_key = FixedKeyProvider([99; KEY_LEN]);
        let wrong_vault = PasswordVault::open(&db_path, &wrong_key).unwrap();
        let meta = wrong_vault.list_for_origin("https://example.com").unwrap();
        assert_eq!(meta.len(), 2);
        assert_eq!(meta[0].origin, "https://example.com");
        assert_eq!(meta[0].username, "alice");
        assert!(meta[0].created_unix_ms > 0);
        assert!(meta[0].updated_unix_ms >= meta[0].created_unix_ms);
        assert_eq!(meta[1].origin, "https://example.com");
        assert_eq!(meta[1].username, "bob");
        // Decrypting the chosen credential with the wrong key must fail.
        assert!(matches!(
            wrong_vault.get_password("https://example.com", "alice"),
            Err(PasswordError::Decrypt)
        ));
        drop(wrong_vault);

        // With the right key, `get_password` decrypts only the chosen account.
        let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
        assert_eq!(
            vault.get_password("https://example.com", "alice").unwrap(),
            Some("a-pass".to_owned())
        );
        assert_eq!(
            vault.get_password("https://example.com", "bob").unwrap(),
            Some("b-pass".to_owned())
        );
        assert_eq!(
            vault.get_password("https://example.com", "nobody").unwrap(),
            None
        );
        assert!(
            vault
                .list_for_origin("https://empty.example")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn biometric_gate_is_headless_and_test_safe() {
        // In unit tests / loose test binaries, biometric authentication must never
        // prompt or block, and must report that we are not inside a signed `.app`.
        assert!(!is_running_in_app_bundle());
        assert!(authenticate_biometric("reveal a test password").unwrap());

        let dir = tempfile::tempdir().unwrap();
        // Loose binary outside any `.app` bundle -> never prompt.
        let loose_exe = dir.path().join("servoshell");
        assert!(!biometric::is_biometric_prompt_allowed_for(
            &loose_exe, false, false
        ));

        // `.app` bundle directory missing `Info.plist` and `_CodeSignature` -> never prompt.
        let fake_exe = dir
            .path()
            .join("timpim.app")
            .join("Contents")
            .join("MacOS")
            .join("timpim");
        std::fs::create_dir_all(fake_exe.parent().unwrap()).unwrap();
        std::fs::write(&fake_exe, b"").unwrap();
        assert!(!biometric::is_biometric_prompt_allowed_for(
            &fake_exe, false, false
        ));

        // Adding `Info.plist` without `_CodeSignature/CodeResources` -> still unsigned.
        let contents = dir.path().join("timpim.app").join("Contents");
        std::fs::write(contents.join("Info.plist"), b"<plist/>").unwrap();
        assert!(!biometric::is_biometric_prompt_allowed_for(
            &fake_exe, false, false
        ));

        // Real signed bundle layout -> allowed when no headless overrides are active.
        let sig_dir = contents.join("_CodeSignature");
        std::fs::create_dir_all(&sig_dir).unwrap();
        std::fs::write(sig_dir.join("CodeResources"), b"<plist/>").unwrap();
        assert!(biometric::is_biometric_prompt_allowed_for(
            &fake_exe, false, false
        ));

        // Headless / key-file override or explicit disable flag -> never prompt.
        assert!(!biometric::is_biometric_prompt_allowed_for(
            &fake_exe, true, false
        ));
        assert!(!biometric::is_biometric_prompt_allowed_for(
            &fake_exe, false, true
        ));
    }

    #[test]
    fn file_key_provider_persists_key() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault.key");
        let provider = FileKeyProvider::new(key_path.clone());
        let first = provider.vault_key().unwrap();
        let second = FileKeyProvider::new(key_path).vault_key().unwrap();
        assert_eq!(first, second);
    }

    /// Exercises the real login Keychain; ignored by default so tests
    /// never write to the developer's Keychain.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn keychain_provider_roundtrip() {
        let provider = KeychainKeyProvider::new("timpim-password-vault-test", "vault-key-test");
        let first = provider.vault_key().unwrap();
        let second = provider.vault_key().unwrap();
        assert_eq!(first, second);
        security_framework::passwords::delete_generic_password(
            "timpim-password-vault-test",
            "vault-key-test",
        )
        .unwrap();
    }

    #[test]
    fn legacy_v1_record_decrypts_and_put_preserves_metadata() {
        let vault = PasswordVault::open_in_memory(&test_key()).unwrap();
        // Inject a raw legacy v1 record directly into redb.
        {
            let key = encode_key("https://legacy.example", "alice");
            let nonce = [0x24u8; NONCE_LEN];
            let ct = vault
                .cipher
                .encrypt((&nonce).into(), b"legacy-pw-1".as_ref())
                .unwrap();
            let raw = encode_value(&nonce, &ct, 1000, 2000);
            let write_txn = vault.db.begin_write().unwrap();
            {
                let mut table = write_txn.open_table(CREDENTIALS_TABLE).unwrap();
                table.insert(key.as_slice(), raw.as_slice()).unwrap();
            }
            write_txn.commit().unwrap();
        }

        let legacy_creds = vault.get_for_origin("https://legacy.example").unwrap();
        assert_eq!(legacy_creds.len(), 1);
        assert_eq!(legacy_creds[0].password, "legacy-pw-1");
        assert_eq!(legacy_creds[0].title, None);
        assert_eq!(legacy_creds[0].notes, None);
        assert_eq!(legacy_creds[0].totp_uri, None);

        // Save a full v2 record with TOTP, then call plain `put()` to update only password.
        let totp_uri = "otpauth://totp/GitHub:alice?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        vault
            .put_full(
                "https://github.com",
                "alice",
                "old-gh-pass",
                Some("GitHub"),
                Some("work notes"),
                Some(totp_uri),
            )
            .unwrap();
        vault
            .put("https://github.com", "alice", "new-gh-pass")
            .unwrap();

        let gh = vault.get_for_origin("https://github.com").unwrap();
        assert_eq!(gh.len(), 1);
        assert_eq!(gh[0].password, "new-gh-pass");
        assert_eq!(gh[0].title.as_deref(), Some("GitHub"));
        assert_eq!(gh[0].notes.as_deref(), Some("work notes"));
        assert_eq!(gh[0].totp_uri.as_deref(), Some(totp_uri));
        assert_eq!(
            PasswordVault::generate_totp_for_credential(&gh[0], 59).as_deref(),
            Some("287082")
        );

        let meta = vault.list_for_origin("https://github.com").unwrap();
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].title.as_deref(), Some("GitHub"));
        assert!(meta[0].has_totp);
        let meta_dbg = format!("{meta:?}");
        assert!(!meta_dbg.contains("new-gh-pass"));
        assert!(!meta_dbg.contains("GEZDGNBVGY3TQOJQ"));

        let cred_dbg = format!("{:?}", gh[0]);
        assert!(cred_dbg.contains("[REDACTED]"));
        assert!(!cred_dbg.contains("new-gh-pass"));
        assert!(!cred_dbg.contains("work notes"));
        assert!(!cred_dbg.contains("GEZDGNBVGY3TQOJQ"));

        let payload_dbg = format!(
            "{:?}",
            SecretRecordPayload {
                password: "pw".to_owned(),
                title: Some("Title".to_owned()),
                notes: Some("super-secret-notes-value".to_owned()),
                totp_uri: Some("otp".to_owned()),
            }
        );
        assert!(payload_dbg.contains("[REDACTED]"));
        assert!(!payload_dbg.contains("super-secret-notes-value"));
    }

    #[test]
    fn v2_metadata_readable_without_key_and_totp_never_in_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v2-vault.redb");
        let secret_totp = "otpauth://totp/Secret:alice?secret=JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";
        {
            let vault = PasswordVault::open(&db_path, &test_key()).unwrap();
            vault
                .put_full(
                    "https://example.com",
                    "alice",
                    "my-secret-password-v2",
                    Some("Example Portal"),
                    Some("secret-notes-v2"),
                    Some(secret_totp),
                )
                .unwrap();
        }
        let disk = std::fs::read(&db_path).unwrap();
        assert!(
            !disk
                .windows(b"my-secret-password-v2".len())
                .any(|w| w == b"my-secret-password-v2")
        );
        assert!(
            !disk
                .windows(b"secret-notes-v2".len())
                .any(|w| w == b"secret-notes-v2")
        );
        assert!(
            !disk
                .windows(b"JBSWY3DPEHPK3PXP".len())
                .any(|w| w == b"JBSWY3DPEHPK3PXP")
        );

        let wrong_vault = PasswordVault::open(&db_path, &FixedKeyProvider([99; KEY_LEN])).unwrap();
        let meta = wrong_vault.list_for_origin("https://example.com").unwrap();
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].title.as_deref(), Some("Example Portal"));
        assert!(meta[0].has_totp);
        let summary = wrong_vault.list_accounts_summary(Some("Portal")).unwrap();
        assert_eq!(
            summary,
            vec![AccountSummary {
                origin: "https://example.com".to_owned(),
                username: "alice".to_owned(),
                title: Some("Example Portal".to_owned()),
                has_totp: true,
            }]
        );
    }

    #[test]
    fn smart_site_matching_and_internal_exclusion() {
        let vault = PasswordVault::open_in_memory(&test_key()).unwrap();
        vault
            .put(
                "https://timpim-ai.internal",
                "timpim-ai-token",
                "internal-tok",
            )
            .unwrap();
        vault
            .put("android://com.example.app", "android-user", "android-pw")
            .unwrap();
        vault
            .put("https://facebook.com", "fb_apex", "pw-fb-apex")
            .unwrap();
        vault
            .put("https://www.facebook.com", "fb_www", "pw-fb-www")
            .unwrap();
        vault
            .put("https://m.facebook.com", "fb_m", "pw-fb-m")
            .unwrap();
        vault
            .put("https://accounts.google.com", "g_acc", "pw-g-acc")
            .unwrap();
        vault
            .put("https://google.com", "g_apex", "pw-g-apex")
            .unwrap();
        vault
            .put("https://alugue.com.br", "alugue_u", "pw-alugue")
            .unwrap();
        vault
            .put("https://other.com.br", "other_u", "pw-other")
            .unwrap();
        vault.put("https://company.co.uk", "uk_u", "pw-uk").unwrap();
        vault
            .put("https://evil.co.uk", "evil_u", "pw-evil")
            .unwrap();
        vault
            .put("https://alice.github.io", "gh_alice", "pw-gh-a")
            .unwrap();
        vault
            .put("https://bob.github.io", "gh_bob", "pw-gh-b")
            .unwrap();
        vault.put("http://192.168.1.10", "ip1", "pw-ip1").unwrap();
        vault.put("http://192.168.1.20", "ip2", "pw-ip2").unwrap();

        // Exact origin comes first, followed by sibling subdomains.
        let fb = vault
            .find_credentials_for_url("https://www.facebook.com/login.php")
            .unwrap();
        let fb_origins: Vec<&str> = fb.iter().map(|c| c.origin.as_str()).collect();
        assert_eq!(
            fb_origins,
            vec![
                "https://www.facebook.com",
                "https://facebook.com",
                "https://m.facebook.com",
            ]
        );

        let google = vault
            .find_credentials_for_url("https://mail.google.com/mail/u/0/")
            .unwrap();
        assert_eq!(google.len(), 2);
        assert_eq!(google[0].origin, "https://google.com");

        // Multi-part TLDs never leak across distinct sites or to bare public suffixes.
        let br = vault
            .find_credentials_for_url("https://app.alugue.com.br/login")
            .unwrap();
        assert_eq!(br.len(), 1);
        assert_eq!(br[0].origin, "https://alugue.com.br");
        assert!(
            vault
                .find_credentials_for_url("https://com.br")
                .unwrap()
                .is_empty()
        );
        assert!(
            vault
                .find_credentials_for_url("https://co.uk")
                .unwrap()
                .is_empty()
        );

        let uk = vault
            .find_credentials_for_url("https://portal.company.co.uk")
            .unwrap();
        assert_eq!(uk.len(), 1);
        assert_eq!(uk[0].origin, "https://company.co.uk");

        // Shared hosting suffixes (github.io) and IP addresses never cross-match.
        let gh = vault
            .find_credentials_for_url("https://alice.github.io/admin")
            .unwrap();
        assert_eq!(gh.len(), 1);
        assert_eq!(gh[0].username, "gh_alice");

        let ip = vault
            .find_credentials_for_url("http://192.168.1.10/settings")
            .unwrap();
        assert_eq!(ip.len(), 1);
        assert_eq!(ip[0].username, "ip1");

        // `*.internal` and non-http(s) are strictly excluded everywhere.
        assert!(
            vault
                .find_credentials_for_url("https://timpim-ai.internal")
                .unwrap()
                .is_empty()
        );
        assert!(
            vault
                .find_credentials_for_url("android://com.example.app")
                .unwrap()
                .is_empty()
        );
        let all_summary = vault.list_accounts_summary(None).unwrap();
        assert!(
            all_summary
                .iter()
                .all(|a| !a.origin.contains(".internal") && a.origin.starts_with("http"))
        );
        assert!(
            vault
                .list_accounts_summary(Some("timpim-ai"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn v2_minimal_json_payload_without_optional_fields_decrypts() {
        let vault = PasswordVault::open_in_memory(&test_key()).unwrap();
        let origin = "https://minimal.example";
        let username = "alice";
        let key = encode_key(origin, username);
        let nonce = [0x55u8; NONCE_LEN];

        let mut header = Vec::new();
        header.push(VALUE_VERSION_V2);
        header.extend_from_slice(&nonce);
        header.extend_from_slice(&100i64.to_be_bytes());
        header.extend_from_slice(&200i64.to_be_bytes());
        header.push(0u8);
        header.extend_from_slice(&0u16.to_be_bytes());

        let mut aad = Vec::with_capacity(key.as_slice().len() + header.len());
        aad.extend_from_slice(key.as_slice());
        aad.extend_from_slice(&header);

        let ct = vault
            .cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: br#"{"password":"v2-min-pass"}"#,
                    aad: &aad,
                },
            )
            .unwrap();
        let mut raw = header;
        raw.extend_from_slice(&ct);

        let write_txn = vault.db.begin_write().unwrap();
        {
            let mut table = write_txn.open_table(CREDENTIALS_TABLE).unwrap();
            table.insert(key.as_slice(), raw.as_slice()).unwrap();
        }
        write_txn.commit().unwrap();

        let creds = vault.get_for_origin(origin).unwrap();
        assert_eq!(creds.len(), 1);
        assert_eq!(creds[0].password, "v2-min-pass");
        assert_eq!(creds[0].title, None);
        assert_eq!(creds[0].notes, None);
        assert_eq!(creds[0].totp_uri, None);
    }

    #[test]
    fn psl_and_multitenant_hosting_fail_closed_without_cross_tenant_leaks() {
        let vault = PasswordVault::open_in_memory(&test_key()).unwrap();
        for (origin, user, pw) in [
            ("https://tenant1.supabase.co", "u1", "p1"),
            ("https://tenant2.supabase.co", "u2", "p2"),
            ("https://app1.railway.app", "r1", "pr1"),
            ("https://app2.railway.app", "r2", "pr2"),
            ("https://site1.ondigitalocean.app", "do1", "pdo1"),
            ("https://site2.ondigitalocean.app", "do2", "pdo2"),
            ("https://a.1.azurestaticapps.net", "az1", "paz1"),
            ("https://b.1.azurestaticapps.net", "az2", "paz2"),
            ("https://b1.s3.eu-west-1.amazonaws.com", "aws1", "paws1"),
            ("https://b2.s3.eu-west-1.amazonaws.com", "aws2", "paws2"),
            ("https://foo.com.uy", "uy1", "puy1"),
            ("https://bar.com.uy", "uy2", "puy2"),
            ("https://foo.com.pe", "pe1", "ppe1"),
            ("https://bar.com.pe", "pe2", "ppe2"),
        ] {
            vault.put(origin, user, pw).unwrap();
        }

        assert_eq!(
            vault
                .find_credentials_for_url("https://tenant1.supabase.co/auth")
                .unwrap()
                .iter()
                .map(|c| c.username.as_str())
                .collect::<Vec<_>>(),
            vec!["u1"]
        );
        assert_eq!(
            vault
                .find_credentials_for_url("https://app1.railway.app/login")
                .unwrap()
                .iter()
                .map(|c| c.username.as_str())
                .collect::<Vec<_>>(),
            vec!["r1"]
        );
        assert_eq!(
            vault
                .find_credentials_for_url("https://site1.ondigitalocean.app/")
                .unwrap()
                .iter()
                .map(|c| c.username.as_str())
                .collect::<Vec<_>>(),
            vec!["do1"]
        );
        assert_eq!(
            vault
                .find_credentials_for_url("https://a.1.azurestaticapps.net/")
                .unwrap()
                .iter()
                .map(|c| c.username.as_str())
                .collect::<Vec<_>>(),
            vec!["az1"]
        );
        assert_eq!(
            vault
                .find_credentials_for_url("https://b1.s3.eu-west-1.amazonaws.com/")
                .unwrap()
                .iter()
                .map(|c| c.username.as_str())
                .collect::<Vec<_>>(),
            vec!["aws1"]
        );

        assert_eq!(
            vault
                .find_credentials_for_url("https://sub.foo.com.uy/login")
                .unwrap()
                .iter()
                .map(|c| c.username.as_str())
                .collect::<Vec<_>>(),
            vec!["uy1"]
        );
        assert_eq!(
            vault
                .find_credentials_for_url("https://sub.foo.com.pe/login")
                .unwrap()
                .iter()
                .map(|c| c.username.as_str())
                .collect::<Vec<_>>(),
            vec!["pe1"]
        );
        assert!(
            vault
                .find_credentials_for_url("https://com.uy")
                .unwrap()
                .is_empty()
        );
        assert!(
            vault
                .find_credentials_for_url("https://com.pe")
                .unwrap()
                .is_empty()
        );
        assert!(
            vault
                .find_credentials_for_url("https://supabase.co")
                .unwrap()
                .is_empty()
        );
    }
}
