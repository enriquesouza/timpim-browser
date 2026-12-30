/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): encrypted storage for the password manager.
//!
//! Credentials live in a SQLite database in the profile directory, one row
//! per (origin, username). Passwords are encrypted with XChaCha20-Poly1305
//! under a random 32-byte vault key; plaintext passwords never touch the
//! disk. The vault key itself comes from a [`KeyProvider`]:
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

use chacha20poly1305::aead::Aead;
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use rusqlite::{Connection, OptionalExtension, params};

/// Errors returned by the password vault.
#[derive(Debug)]
pub enum PasswordError {
    /// The SQLite database could not be opened or queried.
    Database(rusqlite::Error),
    /// The vault key could not be loaded or created.
    Key(String),
    /// Random bytes could not be generated.
    Random(String),
    /// A stored credential failed to decrypt (wrong key or corrupt row).
    Decrypt,
    /// A filesystem operation failed.
    Io(std::io::Error),
}

impl std::fmt::Display for PasswordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PasswordError::Database(error) => write!(f, "password database error: {error}"),
            PasswordError::Key(message) => write!(f, "password vault key error: {message}"),
            PasswordError::Random(message) => write!(f, "random generation failed: {message}"),
            PasswordError::Decrypt => write!(f, "stored credential could not be decrypted"),
            PasswordError::Io(error) => write!(f, "password vault I/O error: {error}"),
        }
    }
}

impl std::error::Error for PasswordError {}

impl From<rusqlite::Error> for PasswordError {
    fn from(error: rusqlite::Error) -> Self {
        PasswordError::Database(error)
    }
}

impl From<std::io::Error> for PasswordError {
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credential {
    pub origin: String,
    pub username: String,
    pub password: String,
}

/// The encrypted credential vault.
pub struct PasswordVault {
    connection: Connection,
    cipher: XChaCha20Poly1305,
}

impl PasswordVault {
    /// Open (creating if needed) the vault database at `path`, using the
    /// key from `provider`.
    pub fn open(path: &Path, provider: &dyn KeyProvider) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)?;
        Self::from_connection(connection, provider)
    }

    /// Open an in-memory vault. Useful for tests and ephemeral profiles.
    pub fn open_in_memory(provider: &dyn KeyProvider) -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?, provider)
    }

    fn from_connection(connection: Connection, provider: &dyn KeyProvider) -> Result<Self> {
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS credentials (
                origin TEXT NOT NULL,
                username TEXT NOT NULL,
                nonce BLOB NOT NULL,
                ciphertext BLOB NOT NULL,
                created_unix_ms INTEGER NOT NULL,
                updated_unix_ms INTEGER NOT NULL,
                PRIMARY KEY (origin, username)
            );",
        )?;
        let key = provider.vault_key()?;
        let cipher = XChaCha20Poly1305::new((&key).into());
        Ok(Self { connection, cipher })
    }

    /// Store `password` for (`origin`, `username`), replacing any existing
    /// password for the same pair.
    pub fn put(&self, origin: &str, username: &str, password: &str) -> Result<()> {
        let nonce = random_bytes::<NONCE_LEN>()?;
        let ciphertext = self
            .cipher
            .encrypt((&nonce).into(), password.as_bytes())
            .map_err(|_| PasswordError::Decrypt)?;
        let now_ms = unix_now_ms();
        self.connection.execute(
            "INSERT INTO credentials
                (origin, username, nonce, ciphertext, created_unix_ms, updated_unix_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(origin, username) DO UPDATE SET
                nonce = excluded.nonce,
                ciphertext = excluded.ciphertext,
                updated_unix_ms = excluded.updated_unix_ms",
            params![origin, username, nonce, ciphertext, now_ms],
        )?;
        Ok(())
    }

    /// All credentials stored for `origin`, decrypted.
    pub fn get_for_origin(&self, origin: &str) -> Result<Vec<Credential>> {
        let mut statement = self
            .connection
            .prepare("SELECT username, nonce, ciphertext FROM credentials WHERE origin = ?1 ORDER BY username")?;
        let rows = statement.query_map(params![origin], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        let mut credentials = Vec::new();
        for row in rows {
            let (username, nonce, ciphertext) = row?;
            credentials.push(Credential {
                origin: origin.to_owned(),
                username,
                password: self.decrypt(&nonce, &ciphertext)?,
            });
        }
        Ok(credentials)
    }

    /// The password for (`origin`, `username`), if one is stored.
    pub fn get(&self, origin: &str, username: &str) -> Result<Option<String>> {
        let row = self
            .connection
            .query_row(
                "SELECT nonce, ciphertext FROM credentials WHERE origin = ?1 AND username = ?2",
                params![origin, username],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        match row {
            Some((nonce, ciphertext)) => Ok(Some(self.decrypt(&nonce, &ciphertext)?)),
            None => Ok(None),
        }
    }

    /// Remove the credential for (`origin`, `username`). Returns whether
    /// one was stored.
    pub fn remove(&self, origin: &str, username: &str) -> Result<bool> {
        let removed = self.connection.execute(
            "DELETE FROM credentials WHERE origin = ?1 AND username = ?2",
            params![origin, username],
        )?;
        Ok(removed > 0)
    }

    /// Origins that have at least one stored credential, without
    /// decrypting anything. For management UIs.
    pub fn origins(&self) -> Result<Vec<String>> {
        let mut statement = self
            .connection
            .prepare("SELECT DISTINCT origin FROM credentials ORDER BY origin")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Every stored `(origin, username)` pair, sorted, without decrypting any
    /// password. For the password-manager UI's list view.
    pub fn list_stored(&self) -> Result<Vec<(String, String)>> {
        let mut statement = self
            .connection
            .prepare("SELECT origin, username FROM credentials ORDER BY origin, username")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn decrypt(&self, nonce: &[u8], ciphertext: &[u8]) -> Result<String> {
        if nonce.len() != NONCE_LEN {
            return Err(PasswordError::Decrypt);
        }
        let nonce = XNonce::try_from(nonce).map_err(|_| PasswordError::Decrypt)?;
        let plaintext = self
            .cipher
            .decrypt(&nonce, ciphertext)
            .map_err(|_| PasswordError::Decrypt)?;
        String::from_utf8(plaintext).map_err(|_| PasswordError::Decrypt)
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
        let db_path = dir.path().join("passwords.sqlite");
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
        let db_path = dir.path().join("passwords.sqlite");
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
}
