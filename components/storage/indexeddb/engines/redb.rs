/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust IndexedDB backend backed by [`redb`].
//!
//! One redb database per origin/database directory ([`REDB_DATABASE_FILE`]) replaces the legacy
//! SQLite database ([`LEGACY_SQLITE_FILE`]) while preserving the exact storage semantics:
//!
//! - `object_data` keys are the big-endian object store id followed by the serialized
//!   [`IndexedDBKeyType`] bytes (see `sqlite::encoding`). redb orders keys bytewise, which
//!   reproduces the SQLite `BLOB` ordering used by `ORDER BY key` and key ranges.
//! - object store ids and index ids are monotonically increasing and never reused, mirroring the
//!   `AUTOINCREMENT` columns of the legacy schema.
//! - the key generator current number is stored on the object store record, with `0` meaning
//!   "no key generator", exactly like the overloaded legacy `auto_increment` column.
//!
//! A legacy `indexeddb.sqlite` found next to a missing `indexeddb.redb` is migrated automatically
//! (read-only, leaving the SQLite file untouched). The new redb file is built in a staging file
//! and renamed into place only after the migration transaction commits, so a failed migration
//! returns an error and never leaves an empty redb file hiding the legacy data.

use std::collections::VecDeque;
use std::error::Error as StdError;
use std::fmt::{Display, Formatter};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use log::{error, info, warn};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use profile_traits::generic_callback::GenericCallback;
use redb::{
    Builder, CommitError, Database, DatabaseError, ReadTransaction, ReadableDatabase,
    ReadableTable, StorageError, Table, TableDefinition, TableError, TransactionError,
    WriteTransaction,
};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use servo_base::threadpool::ThreadPool;
use storage_traits::indexeddb::{
    AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, AsyncSchemaOperation,
    BackendError, BackendResult, CreateObjectResult, IndexedDBIndex, IndexedDBKeyRange,
    IndexedDBKeyType, IndexedDBRecord, IndexedDBTxnMode, KeyPath, PutItemResult,
};

use crate::indexeddb::IndexedDBDescription;
#[cfg(not(feature = "legacy-sqlite-migration"))]
use crate::indexeddb::engines::encoding;
#[cfg(feature = "legacy-sqlite-migration")]
use crate::indexeddb::engines::sqlite::encoding;
use crate::indexeddb::engines::{KvsEngine, KvsOperation, KvsTransaction};

/// Name of the redb file that replaces the legacy SQLite database inside each IndexedDB
/// database directory.
const REDB_DATABASE_FILE: &str = "indexeddb.redb";
/// Name of the legacy SQLite database file. It is only read during migration and is never
/// modified nor removed.
const LEGACY_SQLITE_FILE: &str = "indexeddb.sqlite";
/// File used to build a new database before atomically publishing it as
/// [`REDB_DATABASE_FILE`].
const REDB_STAGING_FILE: &str = "indexeddb.redb.staging";
/// Mirrors the legacy `PRAGMA cache_size = 2000` (a few MiB) so every open origin does not
/// reserve redb's 1 GiB default cache cap.
const CACHE_SIZE: usize = 8 * 1024 * 1024;

/// Single-row table holding the database metadata, the version and the id counters.
const DATABASE_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("database");
const DATABASE_KEY: &str = "database";

/// Object stores: key = object store id, value = postcard-encoded [`ObjectStoreRecord`].
const OBJECT_STORES_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("object_stores");

/// Indexes: key = `[object store id (8 bytes BE)][index id (8 bytes BE)]`,
/// value = postcard-encoded [`IndexRecord`].
const INDEXES_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("indexes");

/// Object data: key = `[object store id (8 bytes BE)][serialized IndexedDB key]`,
/// value = record data.
const OBJECT_DATA_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("object_data");

#[derive(Deserialize, Serialize)]
struct DatabaseRecord {
    /// Database name, kept for parity with the legacy `database` table.
    #[allow(dead_code)]
    name: String,
    /// Serialized origin, kept for parity with the legacy `database` table.
    #[allow(dead_code)]
    origin: String,
    version: u64,
    /// Id that will be assigned to the next created object store. Mirrors the monotonically
    /// increasing `AUTOINCREMENT` ids of the legacy SQLite schema.
    next_object_store_id: i64,
    /// Id that will be assigned to the next created index.
    next_index_id: i64,
}

#[derive(Deserialize, Serialize)]
struct ObjectStoreRecord {
    name: String,
    key_path: Option<KeyPath>,
    /// Current number of the store key generator, mirroring the legacy `auto_increment` column
    /// of `object_store`: `0` means that the store has no key generator.
    key_generator: i64,
}

#[derive(Clone, Deserialize, Serialize)]
struct IndexRecord {
    name: String,
    key_path: KeyPath,
    unique: bool,
    multi_entry: bool,
}

/// Per-transaction cached object store entry to avoid rescanning `OBJECT_STORES_TABLE` on
/// every request and to coalesce `key_generator` updates to one write per store at commit.
struct CachedStore {
    id: u64,
    record: ObjectStoreRecord,
    key_generator_dirty: bool,
}

/// Errors returned by [`RedbEngine`].
#[derive(Debug)]
pub enum RedbEngineError {
    Redb(redb::Error),
    Database(DatabaseError),
    Transaction(TransactionError),
    Table(TableError),
    Storage(StorageError),
    Commit(CommitError),
    #[cfg(feature = "legacy-sqlite-migration")]
    LegacySqlite(rusqlite::Error),
    LegacyMigration(String),
    Serialization(String),
    /// The requested database record, object store or index does not exist.
    NotFound,
    /// The requested name is already used by another object store or index.
    Duplicate,
    Io(std::io::Error),
}

impl Display for RedbEngineError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Redb(error) => write!(formatter, "redb error: {error}"),
            Self::Database(error) => write!(formatter, "redb database error: {error}"),
            Self::Transaction(error) => write!(formatter, "redb transaction error: {error}"),
            Self::Table(error) => write!(formatter, "redb table error: {error}"),
            Self::Storage(error) => write!(formatter, "redb storage error: {error}"),
            Self::Commit(error) => write!(formatter, "redb commit error: {error}"),
            #[cfg(feature = "legacy-sqlite-migration")]
            Self::LegacySqlite(error) => write!(formatter, "legacy SQLite error: {error}"),
            Self::LegacyMigration(message) => {
                write!(formatter, "legacy SQLite migration error: {message}")
            },
            Self::Serialization(message) => {
                write!(formatter, "IndexedDB metadata serialization error: {message}")
            },
            Self::NotFound => write!(formatter, "record not found"),
            Self::Duplicate => write!(formatter, "name already in use"),
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
        }
    }
}

impl StdError for RedbEngineError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Redb(error) => Some(error),
            Self::Database(error) => Some(error),
            Self::Transaction(error) => Some(error),
            Self::Table(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::Commit(error) => Some(error),
            #[cfg(feature = "legacy-sqlite-migration")]
            Self::LegacySqlite(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::LegacyMigration(_) |
            Self::Serialization(_) |
            Self::NotFound |
            Self::Duplicate => None,
        }
    }
}

impl From<redb::Error> for RedbEngineError {
    fn from(error: redb::Error) -> Self {
        Self::Redb(error)
    }
}

impl From<DatabaseError> for RedbEngineError {
    fn from(error: DatabaseError) -> Self {
        Self::Database(error)
    }
}

impl From<TransactionError> for RedbEngineError {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

impl From<TableError> for RedbEngineError {
    fn from(error: TableError) -> Self {
        Self::Table(error)
    }
}

impl From<StorageError> for RedbEngineError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<CommitError> for RedbEngineError {
    fn from(error: CommitError) -> Self {
        Self::Commit(error)
    }
}

#[cfg(feature = "legacy-sqlite-migration")]
impl From<rusqlite::Error> for RedbEngineError {
    fn from(error: rusqlite::Error) -> Self {
        Self::LegacySqlite(error)
    }
}

impl From<std::io::Error> for RedbEngineError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

#[cold]
fn storage_error_is_disk_full(error: &StorageError) -> bool {
    match error {
        StorageError::Io(io_error) => io_error.raw_os_error() == Some(libc::ENOSPC),
        StorageError::Backend(backend_error) => backend_error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_error| io_error.raw_os_error() == Some(libc::ENOSPC)),
        _ => false,
    }
}

/// Returns whether `error` was caused by the storage device being full, mirroring
/// `crate::shared::is_sqlite_disk_full_error` for the redb backend so that the caller can map
/// it to [`BackendError::QuotaExceeded`].
#[cold]
pub fn is_redb_disk_full_error(error: &RedbEngineError) -> bool {
    match error {
        RedbEngineError::Database(DatabaseError::Storage(error)) |
        RedbEngineError::Transaction(TransactionError::Storage(error)) |
        RedbEngineError::Table(TableError::Storage(error)) |
        RedbEngineError::Commit(CommitError::Storage(error)) |
        RedbEngineError::Storage(error) => storage_error_is_disk_full(error),
        RedbEngineError::Redb(redb::Error::Io(io_error)) |
        RedbEngineError::Io(io_error) => io_error.raw_os_error() == Some(libc::ENOSPC),
        RedbEngineError::Redb(redb::Error::Backend(backend_error)) => backend_error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_error| io_error.raw_os_error() == Some(libc::ENOSPC)),
        _ => false,
    }
}

fn serialize_record<T: Serialize>(record: &T) -> Result<Vec<u8>, RedbEngineError> {
    postcard::to_stdvec(record).map_err(|error| RedbEngineError::Serialization(format!("{error:?}")))
}

fn deserialize_record<'de, T: Deserialize<'de>>(bytes: &'de [u8]) -> Result<T, RedbEngineError> {
    postcard::from_bytes(bytes).map_err(|error| RedbEngineError::Serialization(format!("{error:?}")))
}

fn deserialize_key(serialized_key: &[u8]) -> Result<IndexedDBKeyType, RedbEngineError> {
    encoding::deserialize(serialized_key).ok_or_else(|| {
        RedbEngineError::Serialization("could not deserialize a stored IndexedDB key".to_string())
    })
}

/// Maps an engine error to the script-visible error, reporting a full disk as
/// [`BackendError::QuotaExceeded`].
#[cold]
fn backend_error_from_engine_error(error: &RedbEngineError) -> BackendError {
    if is_redb_disk_full_error(error) {
        BackendError::QuotaExceeded
    } else {
        BackendError::DbErr(format!("{error:?}"))
    }
}

#[cold]
fn to_backend_error(error: RedbEngineError) -> BackendError {
    backend_error_from_engine_error(&error)
}

/// Concrete notification for one request of a transaction, buffered while a write transaction
/// is open (avoiding per-request `Box<dyn FnOnce>` heap allocations).
///
/// It is dispatched only once the redb write transaction was resolved: with `Ok(())` when it
/// committed, or with `Err(error)` when the commit failed, so that script never observes a
/// success for data that was rolled back.
enum PendingNotification {
    GetItem(
        GenericCallback<BackendResult<Option<Vec<u8>>>>,
        BackendResult<Option<Vec<u8>>>,
    ),
    GetKey(
        GenericCallback<BackendResult<Option<IndexedDBKeyType>>>,
        BackendResult<Option<IndexedDBKeyType>>,
    ),
    GetAllKeys(
        GenericCallback<BackendResult<Vec<IndexedDBKeyType>>>,
        BackendResult<Vec<IndexedDBKeyType>>,
    ),
    GetAllItems(
        GenericCallback<BackendResult<Vec<Vec<u8>>>>,
        BackendResult<Vec<Vec<u8>>>,
    ),
    Count(GenericCallback<BackendResult<u64>>, BackendResult<u64>),
    Iterate(
        GenericCallback<BackendResult<Vec<IndexedDBRecord>>>,
        BackendResult<Vec<IndexedDBRecord>>,
    ),
    PutItem(
        GenericCallback<BackendResult<PutItemResult>>,
        BackendResult<PutItemResult>,
    ),
    Unit(GenericCallback<BackendResult<()>>, BackendResult<()>),
    Schema(GenericCallback<BackendError>, Result<(), RedbEngineError>),
    OpError(AsyncOperation, BackendError),
}

impl PendingNotification {
    fn dispatch(self, outcome: Result<(), BackendError>) {
        match self {
            Self::GetItem(callback, result) => {
                let _ = callback.send(outcome.and(result));
            },
            Self::GetKey(callback, result) => {
                let _ = callback.send(outcome.and(result));
            },
            Self::GetAllKeys(callback, result) => {
                let _ = callback.send(outcome.and(result));
            },
            Self::GetAllItems(callback, result) => {
                let _ = callback.send(outcome.and(result));
            },
            Self::Count(callback, result) => {
                let _ = callback.send(outcome.and(result));
            },
            Self::Iterate(callback, result) => {
                let _ = callback.send(outcome.and(result));
            },
            Self::PutItem(callback, result) => {
                let _ = callback.send(outcome.and(result));
            },
            Self::Unit(callback, result) => {
                let _ = callback.send(outcome.and(result));
            },
            Self::Schema(callback, result) => match outcome {
                Ok(()) => {
                    if let Err(error) = result {
                        let _ = callback.send(to_backend_error(error));
                    }
                },
                Err(error) => {
                    let _ = callback.send(error);
                },
            },
            Self::OpError(operation, error) => {
                operation.notify_error(outcome.err().unwrap_or(error));
            },
        }
    }
}

/// Buffers the abort callback of a schema request. On commit success it receives the logical
/// error if the schema operation failed (nothing is sent on success, like the legacy engine); on
/// commit failure it receives the commit error.
#[inline]
fn buffered_schema_callback(
    callback: GenericCallback<BackendError>,
    result: Result<(), RedbEngineError>,
) -> PendingNotification {
    PendingNotification::Schema(callback, result)
}

/// Inline stack buffer for prefixed redb keys (`[store_id (8B BE)][encoded key]`), avoiding
/// heap allocations for numeric, date, unbounded store-prefix, and short ASCII keys.
enum KeyBuf {
    Inline { buf: [u8; 64], len: usize },
    Heap(Vec<u8>),
}

impl KeyBuf {
    #[inline]
    fn from_store_id(store_id: u64) -> Self {
        let mut buf = [0u8; 64];
        buf[..8].copy_from_slice(&store_id.to_be_bytes());
        Self::Inline { buf, len: 8 }
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[inline]
    fn from_prefixed(store_id: u64, key: &[u8]) -> Self {
        let total_len = 8 + key.len();
        if total_len <= 64 {
            let mut buf = [0u8; 64];
            buf[..8].copy_from_slice(&store_id.to_be_bytes());
            buf[8..total_len].copy_from_slice(key);
            Self::Inline {
                buf,
                len: total_len,
            }
        } else {
            let mut vec = Vec::with_capacity(total_len);
            vec.extend_from_slice(&store_id.to_be_bytes());
            vec.extend_from_slice(key);
            Self::Heap(vec)
        }
    }

    #[inline]
    fn from_store_and_key(store_id: u64, key: &IndexedDBKeyType) -> Self {
        match key {
            IndexedDBKeyType::Number(n) => {
                let mut buf = [0u8; 64];
                buf[..8].copy_from_slice(&store_id.to_be_bytes());
                buf[8] = 0x10;
                buf[9..17].copy_from_slice(&encoding::serialize_number(*n));
                let mut len = 17;
                while len > 8 && buf[len - 1] == 0 {
                    len -= 1;
                }
                Self::Inline { buf, len }
            },
            IndexedDBKeyType::Date(n) => {
                let mut buf = [0u8; 64];
                buf[..8].copy_from_slice(&store_id.to_be_bytes());
                buf[8] = 0x20;
                buf[9..17].copy_from_slice(&encoding::serialize_number(*n));
                let mut len = 17;
                while len > 8 && buf[len - 1] == 0 {
                    len -= 1;
                }
                Self::Inline { buf, len }
            },
            IndexedDBKeyType::String(s) if s.len() <= 55 && s.bytes().all(|b| b <= 0x7E) => {
                let mut buf = [0u8; 64];
                buf[..8].copy_from_slice(&store_id.to_be_bytes());
                buf[8] = 0x30;
                for (i, b) in s.bytes().enumerate() {
                    buf[9 + i] = b + 1;
                }
                Self::Inline {
                    buf,
                    len: 9 + s.len(),
                }
            },
            _ => {
                let mut vec = Vec::with_capacity(24);
                vec.extend_from_slice(&store_id.to_be_bytes());
                encoding::serialize_into(key, &mut vec);
                Self::Heap(vec)
            },
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(vec) => vec.as_slice(),
        }
    }
}

#[inline]
fn index_key(store_id: u64, index_id: u64) -> [u8; 16] {
    let mut key = [0u8; 16];
    key[..8].copy_from_slice(&store_id.to_be_bytes());
    key[8..].copy_from_slice(&index_id.to_be_bytes());
    key
}

/// Converts a `KeyBuf` bound into the slice bound accepted by redb's range APIs for
/// `TableDefinition<&[u8], _>`.
#[inline]
fn bound_as_slice(bound: &Bound<KeyBuf>) -> Bound<&[u8]> {
    match bound {
        Bound::Included(bytes) => Bound::Included(bytes.as_slice()),
        Bound::Excluded(bytes) => Bound::Excluded(bytes.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Byte bounds selecting all keys of `store_id` plus the keys described by `key_range`.
///
/// `IndexedDBKeyRange::default()` (no lower, no upper, both closed) selects every record of the
/// store. Comparisons are bytewise, matching the SQLite `BLOB` comparisons of the legacy engine.
fn object_data_bounds(
    store_id: u64,
    key_range: &IndexedDBKeyRange,
) -> (Bound<KeyBuf>, Bound<KeyBuf>) {
    let lower = match &key_range.lower {
        Some(lower) => {
            let key = KeyBuf::from_store_and_key(store_id, lower);
            if key_range.lower_open {
                Bound::Excluded(key)
            } else {
                Bound::Included(key)
            }
        },
        None => Bound::Included(KeyBuf::from_store_id(store_id)),
    };
    let upper = match &key_range.upper {
        Some(upper) => {
            let key = KeyBuf::from_store_and_key(store_id, upper);
            if key_range.upper_open {
                Bound::Excluded(key)
            } else {
                Bound::Included(key)
            }
        },
        None => match store_id.checked_add(1) {
            Some(next_store_id) => Bound::Excluded(KeyBuf::from_store_id(next_store_id)),
            None => Bound::Unbounded,
        },
    };
    (lower, upper)
}

fn find_object_store<T>(
    stores_table: &T,
    store_name: &str,
) -> Result<Option<(u64, ObjectStoreRecord)>, RedbEngineError>
where
    T: ReadableTable<u64, &'static [u8]>,
{
    for entry in stores_table.iter()? {
        let (id, value) = entry?;
        let record: ObjectStoreRecord = deserialize_record(value.value())?;
        if record.name == store_name {
            return Ok(Some((id.value(), record)));
        }
    }
    Ok(None)
}

fn read_database_record<T>(table: &T) -> Result<DatabaseRecord, RedbEngineError>
where
    T: ReadableTable<&'static str, &'static [u8]>,
{
    let value = table.get(DATABASE_KEY)?.ok_or(RedbEngineError::NotFound)?;
    deserialize_record(value.value())
}

fn collect_indexes<T>(
    table: &T,
    store_id: u64,
) -> Result<Vec<(Vec<u8>, IndexRecord)>, RedbEngineError>
where
    T: ReadableTable<&'static [u8], &'static [u8]>,
{
    let (lower, upper) = object_data_bounds(store_id, &IndexedDBKeyRange::default());
    let bounds = (bound_as_slice(&lower), bound_as_slice(&upper));
    let mut indexes = Vec::new();
    for entry in table.range(bounds)? {
        let (key, value) = entry?;
        indexes.push((key.value().to_vec(), deserialize_record(value.value())?));
    }
    Ok(indexes)
}

fn first_object_value<T>(
    table: &T,
    store_id: u64,
    key_range: &IndexedDBKeyRange,
) -> Result<Option<Vec<u8>>, RedbEngineError>
where
    T: ReadableTable<&'static [u8], &'static [u8]>,
{
    let (lower, upper) = object_data_bounds(store_id, key_range);
    let bounds = (bound_as_slice(&lower), bound_as_slice(&upper));
    let Some(entry) = table.range(bounds)?.next() else {
        return Ok(None);
    };
    let (_key, value) = entry?;
    Ok(Some(value.value().to_vec()))
}

fn first_object_key<T>(
    table: &T,
    store_id: u64,
    key_range: &IndexedDBKeyRange,
) -> Result<Option<IndexedDBKeyType>, RedbEngineError>
where
    T: ReadableTable<&'static [u8], &'static [u8]>,
{
    let (lower, upper) = object_data_bounds(store_id, key_range);
    let bounds = (bound_as_slice(&lower), bound_as_slice(&upper));
    let Some(entry) = table.range(bounds)?.next() else {
        return Ok(None);
    };
    let (key, _value) = entry?;
    Ok(Some(deserialize_key(&key.value()[8..])?))
}

fn collect_object_keys<T>(
    table: &T,
    store_id: u64,
    key_range: &IndexedDBKeyRange,
    count: Option<u32>,
) -> Result<Vec<IndexedDBKeyType>, RedbEngineError>
where
    T: ReadableTable<&'static [u8], &'static [u8]>,
{
    let (lower, upper) = object_data_bounds(store_id, key_range);
    let bounds = (bound_as_slice(&lower), bound_as_slice(&upper));
    let mut keys = Vec::new();
    for entry in table.range(bounds)? {
        if let Some(count) = count {
            if keys.len() >= count as usize {
                break;
            }
        }
        let (key, _value) = entry?;
        keys.push(deserialize_key(&key.value()[8..])?);
    }
    Ok(keys)
}

fn collect_object_values<T>(
    table: &T,
    store_id: u64,
    key_range: &IndexedDBKeyRange,
    count: Option<u32>,
) -> Result<Vec<Vec<u8>>, RedbEngineError>
where
    T: ReadableTable<&'static [u8], &'static [u8]>,
{
    let (lower, upper) = object_data_bounds(store_id, key_range);
    let bounds = (bound_as_slice(&lower), bound_as_slice(&upper));
    let mut values = Vec::new();
    for entry in table.range(bounds)? {
        if let Some(count) = count {
            if values.len() >= count as usize {
                break;
            }
        }
        let (_key, value) = entry?;
        values.push(value.value().to_vec());
    }
    Ok(values)
}

fn collect_object_records<T>(
    table: &T,
    store_id: u64,
    key_range: &IndexedDBKeyRange,
) -> Result<Vec<IndexedDBRecord>, RedbEngineError>
where
    T: ReadableTable<&'static [u8], &'static [u8]>,
{
    let (lower, upper) = object_data_bounds(store_id, key_range);
    let bounds = (bound_as_slice(&lower), bound_as_slice(&upper));
    let mut records = Vec::new();
    for entry in table.range(bounds)? {
        let (key, value) = entry?;
        let decoded_key = deserialize_key(&key.value()[8..])?;
        let primary_key = decoded_key.clone();
        records.push(IndexedDBRecord {
            key: decoded_key,
            primary_key,
            value: value.value().to_vec(),
        });
    }
    Ok(records)
}

fn count_object_data<T>(
    table: &T,
    store_id: u64,
    key_range: &IndexedDBKeyRange,
) -> Result<u64, RedbEngineError>
where
    T: ReadableTable<&'static [u8], &'static [u8]>,
{
    let (lower, upper) = object_data_bounds(store_id, key_range);
    let bounds = (bound_as_slice(&lower), bound_as_slice(&upper));
    let mut count = 0_u64;
    for entry in table.range(bounds)? {
        let _ = entry?;
        count += 1;
    }
    Ok(count)
}

fn remove_object_data_in_range(
    table: &mut Table<'_, &'static [u8], &'static [u8]>,
    store_id: u64,
    key_range: &IndexedDBKeyRange,
) -> Result<(), RedbEngineError> {
    let (lower, upper) = object_data_bounds(store_id, key_range);
    let bounds = (bound_as_slice(&lower), bound_as_slice(&upper));
    table.retain_in(bounds, |_, _| false)?;
    Ok(())
}

/// Executes a read-only IndexedDB operation against the object data table opened for `store_id`
/// and returns the notification that sends the result through the operation callback.
///
/// The result is computed immediately (so reads inside a write transaction observe that
/// transaction's writes) but is only dispatched when the returned notification runs, which for
/// write transactions happens after the commit. Errors are reported as [`BackendError::DbErr`]
/// (or [`BackendError::QuotaExceeded`]), matching the legacy engine.
fn execute_read_operation<T>(
    store_id: u64,
    operation: AsyncReadOnlyOperation,
    table: &T,
) -> PendingNotification
where
    T: ReadableTable<&'static [u8], &'static [u8]>,
{
    match operation {
        AsyncReadOnlyOperation::GetItem {
            callback,
            key_range,
        } => {
            let result = first_object_value(table, store_id, &key_range).map_err(to_backend_error);
            PendingNotification::GetItem(callback, result)
        },
        AsyncReadOnlyOperation::GetKey {
            callback,
            key_range,
        } => {
            let result = first_object_key(table, store_id, &key_range).map_err(to_backend_error);
            PendingNotification::GetKey(callback, result)
        },
        AsyncReadOnlyOperation::GetAllKeys {
            callback,
            key_range,
            count,
        } => {
            let result =
                collect_object_keys(table, store_id, &key_range, count).map_err(to_backend_error);
            PendingNotification::GetAllKeys(callback, result)
        },
        AsyncReadOnlyOperation::GetAllItems {
            callback,
            key_range,
            count,
        } => {
            let result =
                collect_object_values(table, store_id, &key_range, count).map_err(to_backend_error);
            PendingNotification::GetAllItems(callback, result)
        },
        AsyncReadOnlyOperation::Count {
            callback,
            key_range,
        } => {
            let result = count_object_data(table, store_id, &key_range).map_err(to_backend_error);
            PendingNotification::Count(callback, result)
        },
        AsyncReadOnlyOperation::Iterate {
            callback,
            key_range,
        } => {
            let result =
                collect_object_records(table, store_id, &key_range).map_err(to_backend_error);
            PendingNotification::Iterate(callback, result)
        },
    }
}

/// Legacy SQLite data read during migration.
#[cfg(feature = "legacy-sqlite-migration")]
struct LegacyDatabase {
    name: String,
    origin: String,
    version: u64,
    next_object_store_id: i64,
    next_index_id: i64,
    stores: Vec<LegacyObjectStore>,
}

#[cfg(feature = "legacy-sqlite-migration")]
struct LegacyObjectStore {
    id: i64,
    name: String,
    key_path: Option<KeyPath>,
    key_generator: i64,
    indexes: Vec<LegacyIndex>,
}

#[cfg(feature = "legacy-sqlite-migration")]
struct LegacyIndex {
    id: i64,
    name: String,
    key_path: KeyPath,
    unique: bool,
    multi_entry: bool,
}

#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn legacy_sequence(connection: &rusqlite::Connection, table_name: &str) -> Option<i64> {
    connection
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = ?1",
            [table_name],
            |row| row.get::<_, i64>(0),
        )
        .ok()
}

/// Opens the legacy `indexeddb.sqlite` for reading. The file is only ever queried with SELECT
/// statements; a leftover WAL database may refuse a read-only open, in which case a read-write
/// connection is used solely to read.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn open_legacy_sqlite(path: &Path) -> Result<rusqlite::Connection, RedbEngineError> {
    use rusqlite::OpenFlags;

    match rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(connection) => Ok(connection),
        Err(read_only_error) => rusqlite::Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| {
            RedbEngineError::LegacyMigration(format!(
                "could not open legacy IndexedDB SQLite database {path:?} read-only \
                 ({read_only_error}) or read-write ({error})"
            ))
        }),
    }
}

/// Reads the metadata of a legacy `indexeddb.sqlite` without modifying it.
#[cfg(feature = "legacy-sqlite-migration")]
impl LegacyDatabase {
    /// Returns `Ok(None)` when the file exists but never got the IndexedDB schema (e.g. an
    /// interrupted initialization): there is no data to migrate and the legacy engine would have
    /// initialized an empty database from scratch.
    #[cold]
    fn read(path: &Path) -> Result<Option<Self>, RedbEngineError> {
        let connection = open_legacy_sqlite(path)?;

        let has_database_table: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'database')",
                [],
                |row| row.get(0),
            )
            .map_err(RedbEngineError::LegacySqlite)?;
        if !has_database_table {
            return Ok(None);
        }

        let (name, origin, version): (String, String, i64) = connection
            .query_row(
                "SELECT name, origin, version FROM database LIMIT 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .map_err(RedbEngineError::LegacySqlite)?;
        // The legacy engine stores the version bitcast to a signed integer.
        let version = u64::from_ne_bytes(version.to_ne_bytes());

        let mut stores: Vec<LegacyObjectStore> = Vec::new();
        let mut max_store_id = 0_i64;
        let mut max_index_id = 0_i64;

        {
            let mut statement = connection
                .prepare("SELECT id, name, key_path, auto_increment FROM object_store ORDER BY id")
                .map_err(RedbEngineError::LegacySqlite)?;
            let mut rows = statement
                .query([])
                .map_err(RedbEngineError::LegacySqlite)?;
            while let Some(row) = rows.next().map_err(RedbEngineError::LegacySqlite)? {
                let id: i64 = row.get(0).map_err(RedbEngineError::LegacySqlite)?;
                let name: String = row.get(1).map_err(RedbEngineError::LegacySqlite)?;
                let key_path_bytes: Option<Vec<u8>> =
                    row.get(2).map_err(RedbEngineError::LegacySqlite)?;
                let key_generator: i64 = row.get(3).map_err(RedbEngineError::LegacySqlite)?;
                let key_path = key_path_bytes
                    .map(|bytes| postcard::from_bytes::<KeyPath>(&bytes))
                    .transpose()
                    .map_err(|error| {
                        RedbEngineError::LegacyMigration(format!(
                            "could not decode the key path of object store {name:?}: {error:?}"
                        ))
                    })?;
                max_store_id = max_store_id.max(id);
                stores.push(LegacyObjectStore {
                    id,
                    name,
                    key_path,
                    key_generator,
                    indexes: Vec::new(),
                });
            }
        }

        {
            let mut statement = connection
                .prepare(
                    "SELECT id, object_store_id, name, key_path, unique_index, multi_entry_index \
                     FROM object_store_index ORDER BY id",
                )
                .map_err(RedbEngineError::LegacySqlite)?;
            let mut rows = statement
                .query([])
                .map_err(RedbEngineError::LegacySqlite)?;
            while let Some(row) = rows.next().map_err(RedbEngineError::LegacySqlite)? {
                let id: i64 = row.get(0).map_err(RedbEngineError::LegacySqlite)?;
                let object_store_id: i64 = row.get(1).map_err(RedbEngineError::LegacySqlite)?;
                let name: String = row.get(2).map_err(RedbEngineError::LegacySqlite)?;
                let key_path_bytes: Vec<u8> = row.get(3).map_err(RedbEngineError::LegacySqlite)?;
                let unique: bool = row.get(4).map_err(RedbEngineError::LegacySqlite)?;
                let multi_entry: bool = row.get(5).map_err(RedbEngineError::LegacySqlite)?;
                let key_path: KeyPath =
                    postcard::from_bytes(&key_path_bytes).map_err(|error| {
                        RedbEngineError::LegacyMigration(format!(
                            "could not decode the key path of index {name:?}: {error:?}"
                        ))
                    })?;
                max_index_id = max_index_id.max(id);
                if let Some(store) = stores.iter_mut().find(|store| store.id == object_store_id) {
                    store.indexes.push(LegacyIndex {
                        id,
                        name,
                        key_path,
                        unique,
                        multi_entry,
                    });
                } else {
                    warn!(
                        "Skipping legacy index {name:?}: object store {object_store_id} does not exist"
                    );
                }
            }
        }

        // AUTOINCREMENT ids are never reused; preserve the legacy `sqlite_sequence` when it is
        // ahead of the maximum surviving id (rows can be deleted after being allocated).
        let next_object_store_id = legacy_sequence(&connection, "object_store")
            .unwrap_or(0)
            .max(max_store_id)
            .checked_add(1)
            .ok_or_else(|| {
                RedbEngineError::LegacyMigration("object store id overflow".to_string())
            })?;
        let next_index_id = legacy_sequence(&connection, "object_store_index")
            .unwrap_or(0)
            .max(max_index_id)
            .checked_add(1)
            .ok_or_else(|| RedbEngineError::LegacyMigration("index id overflow".to_string()))?;

        Ok(Some(Self {
            name,
            origin,
            version,
            next_object_store_id,
            next_index_id,
            stores,
        }))
    }
}

pub struct RedbEngine {
    db: Arc<Database>,
    db_path: PathBuf,
    read_pool: Arc<ThreadPool>,
    write_pool: Arc<ThreadPool>,
    created_db_path: bool,
}

impl RedbEngine {
    pub fn new(
        path: PathBuf,
        created: bool,
        db_info: &IndexedDBDescription,
        pool: Arc<ThreadPool>,
    ) -> Result<Self, RedbEngineError> {
        let db_path = path.join(REDB_DATABASE_FILE);
        let legacy_sqlite_path = path.join(LEGACY_SQLITE_FILE);

        // An empty redb file holds no data (a crash could leave one behind); it must never hide
        // the legacy SQLite database.
        let redb_has_data = db_path
            .metadata()
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false);

        let database = if redb_has_data {
            Self::open_database(&db_path)?
        } else if legacy_sqlite_path.exists() {
            Self::open_or_migrate_legacy_database(&path, &legacy_sqlite_path, db_info)?
        } else {
            Self::create_database(&path, db_info)?
        };

        Ok(Self {
            db: Arc::new(database),
            db_path,
            read_pool: pool.clone(),
            write_pool: pool,
            created_db_path: created,
        })
    }

    /// Returns whether the physical db was created as part of `new`.
    pub(crate) fn created_db_path(&self) -> bool {
        self.created_db_path
    }

    fn open_database(path: &Path) -> Result<Database, RedbEngineError> {
        let mut builder = Builder::new();
        builder.set_cache_size(CACHE_SIZE);
        Ok(builder.create(path)?)
    }

    /// Builds a new redb database in a staging file and atomically publishes it as
    /// `indexeddb.redb` once `initialize` committed successfully. On failure the staging file is
    /// removed and no `indexeddb.redb` is created, so the next open retries instead of opening an
    /// empty database over existing data.
    fn create_and_publish(
        dir: &Path,
        initialize: impl FnOnce(&Database) -> Result<(), RedbEngineError>,
    ) -> Result<Database, RedbEngineError> {
        let db_path = dir.join(REDB_DATABASE_FILE);
        let staging_path = dir.join(REDB_STAGING_FILE);

        if staging_path.exists() {
            let _ = std::fs::remove_file(&staging_path);
        }

        let staging_result = (|| -> Result<(), RedbEngineError> {
            let database = Self::open_database(&staging_path)?;
            initialize(&database)?;
            // Releases the file lock (needed to rename on Windows) and reports I/O errors.
            database.close()?;
            Ok(())
        })();
        if let Err(error) = staging_result {
            let _ = std::fs::remove_file(&staging_path);
            return Err(error);
        }

        // A stale zero-length redb file has no data; remove it so the rename works on Windows.
        if db_path
            .metadata()
            .map(|metadata| metadata.len() == 0)
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(&db_path);
        }
        if let Err(error) = std::fs::rename(&staging_path, &db_path) {
            let _ = std::fs::remove_file(&staging_path);
            return Err(RedbEngineError::Io(error));
        }
        Self::open_database(&db_path)
    }

    fn create_database(
        dir: &Path,
        db_info: &IndexedDBDescription,
    ) -> Result<Database, RedbEngineError> {
        info!(
            "Initializing IndexedDB database at {:?}",
            dir.join(REDB_DATABASE_FILE)
        );
        let record = DatabaseRecord {
            name: db_info.name.clone(),
            origin: db_info.origin.ascii_serialization().into_owned(),
            // From https://w3c.github.io/IndexedDB/#database-version:
            // "When a database is first created, its version is 0 (zero)."
            version: 0,
            // SQLite AUTOINCREMENT ids start at 1.
            next_object_store_id: 1,
            next_index_id: 1,
        };
        Self::create_and_publish(dir, move |new_database| {
            let write_txn = new_database.begin_write()?;
            {
                // Open every table so that later read transactions can open them even when
                // they are still empty.
                write_txn.open_table(OBJECT_STORES_TABLE)?;
                write_txn.open_table(INDEXES_TABLE)?;
                write_txn.open_table(OBJECT_DATA_TABLE)?;
                let mut database_table = write_txn.open_table(DATABASE_TABLE)?;
                let record_bytes = serialize_record(&record)?;
                database_table.insert(DATABASE_KEY, record_bytes.as_slice())?;
            }
            write_txn.commit()?;
            Ok(())
        })
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[cold]
    fn open_or_migrate_legacy_database(
        dir: &Path,
        legacy_sqlite_path: &Path,
        db_info: &IndexedDBDescription,
    ) -> Result<Database, RedbEngineError> {
        match LegacyDatabase::read(legacy_sqlite_path)? {
            Some(legacy) => Self::migrate_legacy_database(dir, legacy_sqlite_path, legacy),
            // The legacy file never got its schema: nothing to migrate, mirror
            // `SqliteEngine::init_db` and start with an empty database.
            None => Self::create_database(dir, db_info),
        }
    }

    #[cfg(not(feature = "legacy-sqlite-migration"))]
    #[cold]
    fn open_or_migrate_legacy_database(
        dir: &Path,
        legacy_sqlite_path: &Path,
        db_info: &IndexedDBDescription,
    ) -> Result<Database, RedbEngineError> {
        warn!(
            "Legacy SQLite IndexedDB database {legacy_sqlite_path:?} found without {:?}, but the \
             `legacy-sqlite-migration` feature is disabled; creating a fresh redb database and \
             leaving the legacy file untouched.",
            dir.join(REDB_DATABASE_FILE),
        );
        Self::create_database(dir, db_info)
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[cold]
    fn migrate_legacy_database(
        dir: &Path,
        legacy_sqlite_path: &Path,
        legacy: LegacyDatabase,
    ) -> Result<Database, RedbEngineError> {
        info!("Migrating legacy IndexedDB database {legacy_sqlite_path:?} to redb");
        let database_record = DatabaseRecord {
            name: legacy.name,
            origin: legacy.origin,
            version: legacy.version,
            next_object_store_id: legacy.next_object_store_id,
            next_index_id: legacy.next_index_id,
        };
        let stores = legacy.stores;
        let database = Self::create_and_publish(dir, move |new_database| {
            let write_txn = new_database.begin_write()?;
            {
                let mut database_table = write_txn.open_table(DATABASE_TABLE)?;
                let mut object_stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
                let mut indexes_table = write_txn.open_table(INDEXES_TABLE)?;
                let mut object_data_table = write_txn.open_table(OBJECT_DATA_TABLE)?;

                let record_bytes = serialize_record(&database_record)?;
                database_table.insert(DATABASE_KEY, record_bytes.as_slice())?;

                for store in &stores {
                    let store_id = u64::try_from(store.id).map_err(|_| {
                        RedbEngineError::LegacyMigration(format!(
                            "invalid object store id {}",
                            store.id
                        ))
                    })?;
                    let store_record = ObjectStoreRecord {
                        name: store.name.clone(),
                        key_path: store.key_path.clone(),
                        key_generator: store.key_generator,
                    };
                    let store_bytes = serialize_record(&store_record)?;
                    object_stores_table.insert(store_id, store_bytes.as_slice())?;

                    for index in &store.indexes {
                        let index_id = u64::try_from(index.id).map_err(|_| {
                            RedbEngineError::LegacyMigration(format!(
                                "invalid index id {}",
                                index.id
                            ))
                        })?;
                        let index_record = IndexRecord {
                            name: index.name.clone(),
                            key_path: index.key_path.clone(),
                            unique: index.unique,
                            multi_entry: index.multi_entry,
                        };
                        let index_bytes = serialize_record(&index_record)?;
                        let key = index_key(store_id, index_id);
                        indexes_table.insert(key.as_slice(), index_bytes.as_slice())?;
                    }
                }

                // Stream the records straight from the legacy database into redb so that large
                // databases are not copied in memory all at once.
                let connection = open_legacy_sqlite(legacy_sqlite_path)?;
                let mut statement = connection
                    .prepare("SELECT object_store_id, key, data FROM object_data")
                    .map_err(RedbEngineError::LegacySqlite)?;
                let mut rows = statement
                    .query([])
                    .map_err(RedbEngineError::LegacySqlite)?;
                while let Some(row) = rows.next().map_err(RedbEngineError::LegacySqlite)? {
                    let object_store_id: i64 =
                        row.get(0).map_err(RedbEngineError::LegacySqlite)?;
                    let key: Vec<u8> = row.get(1).map_err(RedbEngineError::LegacySqlite)?;
                    let data: Vec<u8> = row.get(2).map_err(RedbEngineError::LegacySqlite)?;
                    let Some(store) = stores.iter().find(|store| store.id == object_store_id)
                    else {
                        warn!(
                            "Skipping legacy record: object store {object_store_id} does not exist"
                        );
                        continue;
                    };
                    let store_id = u64::try_from(store.id).map_err(|_| {
                        RedbEngineError::LegacyMigration(format!(
                            "invalid object store id {}",
                            store.id
                        ))
                    })?;
                    let composite_key = KeyBuf::from_prefixed(store_id, &key);
                    object_data_table.insert(composite_key.as_slice(), data.as_slice())?;
                }
            }
            write_txn.commit()?;
            Ok(())
        })?;
        info!(
            "Migrated legacy IndexedDB database {legacy_sqlite_path:?} to {:?}; the legacy file \
             is left untouched",
            dir.join(REDB_DATABASE_FILE)
        );
        Ok(database)
    }

    fn find_store(
        &self,
        store_name: &str,
    ) -> Result<Option<(u64, ObjectStoreRecord)>, RedbEngineError> {
        let read_txn = self.db.begin_read()?;
        let stores_table = read_txn.open_table(OBJECT_STORES_TABLE)?;
        find_object_store(&stores_table, store_name)
    }

    fn create_store_in_txn(
        write_txn: &WriteTransaction,
        store_name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> Result<CreateObjectResult, RedbEngineError> {
        let mut database_record = {
            let database_table = write_txn.open_table(DATABASE_TABLE)?;
            read_database_record(&database_table)?
        };
        {
            let stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
            if find_object_store(&stores_table, store_name)?.is_some() {
                return Ok(CreateObjectResult::AlreadyExists);
            }
        }
        let store_id = u64::try_from(database_record.next_object_store_id).map_err(|_| {
            RedbEngineError::Serialization(format!(
                "invalid next object store id {}",
                database_record.next_object_store_id
            ))
        })?;
        database_record.next_object_store_id = database_record
            .next_object_store_id
            .checked_add(1)
            .ok_or_else(|| {
                RedbEngineError::Serialization("object store id overflow".to_string())
            })?;
        let record = ObjectStoreRecord {
            name: store_name.to_string(),
            key_path,
            // Mirrors the legacy engine: a store created with auto_increment starts with its
            // key generator at 1; otherwise it has no key generator (represented by 0).
            key_generator: if auto_increment { 1 } else { 0 },
        };
        {
            let mut stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
            let record_bytes = serialize_record(&record)?;
            stores_table.insert(store_id, record_bytes.as_slice())?;
        }
        {
            let mut database_table = write_txn.open_table(DATABASE_TABLE)?;
            let record_bytes = serialize_record(&database_record)?;
            database_table.insert(DATABASE_KEY, record_bytes.as_slice())?;
        }
        Ok(CreateObjectResult::Created)
    }

    fn delete_store_in_txn(
        write_txn: &WriteTransaction,
        store_name: &str,
    ) -> Result<(), RedbEngineError> {
        let store_id = {
            let stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
            match find_object_store(&stores_table, store_name)? {
                Some((store_id, _)) => store_id,
                None => return Err(RedbEngineError::NotFound),
            }
        };
        {
            let mut indexes_table = write_txn.open_table(INDEXES_TABLE)?;
            let (lower, upper) = object_data_bounds(store_id, &IndexedDBKeyRange::default());
            indexes_table.retain_in(
                (bound_as_slice(&lower), bound_as_slice(&upper)),
                |_, _| false,
            )?;
        }
        {
            let mut data_table = write_txn.open_table(OBJECT_DATA_TABLE)?;
            remove_object_data_in_range(
                &mut data_table,
                store_id,
                &IndexedDBKeyRange::default(),
            )?;
        }
        {
            let mut stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
            stores_table.remove(store_id)?;
        }
        Ok(())
    }

    fn rename_store_in_txn(
        write_txn: &WriteTransaction,
        store_name: &str,
        new_name: &str,
    ) -> Result<(), RedbEngineError> {
        let mut stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
        let Some((store_id, mut record)) = find_object_store(&stores_table, store_name)? else {
            return Err(RedbEngineError::NotFound);
        };
        if store_name != new_name && find_object_store(&stores_table, new_name)?.is_some() {
            return Err(RedbEngineError::Duplicate);
        }
        record.name = new_name.to_string();
        let record_bytes = serialize_record(&record)?;
        stores_table.insert(store_id, record_bytes.as_slice())?;
        Ok(())
    }

    fn create_index_in_txn(
        write_txn: &WriteTransaction,
        store_name: &str,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> Result<CreateObjectResult, RedbEngineError> {
        let store_id = {
            let stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
            match find_object_store(&stores_table, store_name)? {
                Some((store_id, _)) => store_id,
                None => return Err(RedbEngineError::NotFound),
            }
        };
        let indexes = {
            let indexes_table = write_txn.open_table(INDEXES_TABLE)?;
            collect_indexes(&indexes_table, store_id)?
        };
        if indexes.iter().any(|(_, record)| record.name == index_name) {
            return Ok(CreateObjectResult::AlreadyExists);
        }
        let mut database_record = {
            let database_table = write_txn.open_table(DATABASE_TABLE)?;
            read_database_record(&database_table)?
        };
        let index_id_i64 = database_record.next_index_id;
        let index_id = u64::try_from(index_id_i64).map_err(|_| {
            RedbEngineError::Serialization(format!("invalid next index id {index_id_i64}"))
        })?;
        database_record.next_index_id = index_id_i64
            .checked_add(1)
            .ok_or_else(|| RedbEngineError::Serialization("index id overflow".to_string()))?;
        let record = IndexRecord {
            name: index_name,
            key_path,
            unique,
            multi_entry,
        };
        {
            let mut indexes_table = write_txn.open_table(INDEXES_TABLE)?;
            let record_bytes = serialize_record(&record)?;
            let key = index_key(store_id, index_id);
            indexes_table.insert(key.as_slice(), record_bytes.as_slice())?;
        }
        {
            let mut database_table = write_txn.open_table(DATABASE_TABLE)?;
            let record_bytes = serialize_record(&database_record)?;
            database_table.insert(DATABASE_KEY, record_bytes.as_slice())?;
        }
        Ok(CreateObjectResult::Created)
    }

    fn delete_index_in_txn(
        write_txn: &WriteTransaction,
        store_name: &str,
        index_name: &str,
    ) -> Result<(), RedbEngineError> {
        let store_id = {
            let stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
            match find_object_store(&stores_table, store_name)? {
                Some((store_id, _)) => store_id,
                None => return Err(RedbEngineError::NotFound),
            }
        };
        let key = {
            let indexes_table = write_txn.open_table(INDEXES_TABLE)?;
            collect_indexes(&indexes_table, store_id)?
                .into_iter()
                .find(|(_, record)| record.name == index_name)
                .map(|(key, _)| key)
        };
        if let Some(key) = key {
            let mut indexes_table = write_txn.open_table(INDEXES_TABLE)?;
            indexes_table.remove(key.as_slice())?;
        }
        Ok(())
    }

    fn rename_index_in_txn(
        write_txn: &WriteTransaction,
        store_name: &str,
        index_name: &str,
        new_name: &str,
    ) -> Result<(), RedbEngineError> {
        let store_id = {
            let stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
            match find_object_store(&stores_table, store_name)? {
                Some((store_id, _)) => store_id,
                None => return Err(RedbEngineError::NotFound),
            }
        };
        let indexes = {
            let indexes_table = write_txn.open_table(INDEXES_TABLE)?;
            collect_indexes(&indexes_table, store_id)?
        };
        let mut target: Option<(Vec<u8>, IndexRecord)> = None;
        let mut duplicate = false;
        for (key, record) in indexes {
            if index_name != new_name && record.name == new_name {
                duplicate = true;
            }
            if target.is_none() && record.name == index_name {
                target = Some((key, record));
            }
        }
        let Some((key, mut record)) = target else {
            // The legacy engine's UPDATE affects zero rows and is not an error.
            return Ok(());
        };
        if duplicate {
            return Err(RedbEngineError::Duplicate);
        }
        record.name = new_name.to_string();
        let mut indexes_table = write_txn.open_table(INDEXES_TABLE)?;
        let record_bytes = serialize_record(&record)?;
        indexes_table.insert(key.as_slice(), record_bytes.as_slice())?;
        Ok(())
    }

    fn put_item_data(
        write_txn: &WriteTransaction,
        store_id: u64,
        key: IndexedDBKeyType,
        value: &[u8],
        should_overwrite: bool,
    ) -> Result<PutItemResult, RedbEngineError> {
        let composite_key = KeyBuf::from_store_and_key(store_id, &key);
        let mut data_table = write_txn.open_table(OBJECT_DATA_TABLE)?;
        if !should_overwrite && data_table.get(composite_key.as_slice())?.is_some() {
            return Ok(PutItemResult::CannotOverwrite);
        }
        // `insert` replaces an existing value, preserving `put()` overwrite semantics.
        data_table.insert(composite_key.as_slice(), value)?;
        Ok(PutItemResult::Key(key))
    }

    fn flush_dirty_key_generators(
        write_txn: &WriteTransaction,
        store_cache: &mut FxHashMap<String, CachedStore>,
    ) -> Result<(), RedbEngineError> {
        let has_dirty = store_cache.values().any(|store| store.key_generator_dirty);
        if !has_dirty {
            return Ok(());
        }
        let mut stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
        for cached in store_cache.values_mut() {
            if cached.key_generator_dirty {
                let record_bytes = serialize_record(&cached.record)?;
                stores_table.insert(cached.id, record_bytes.as_slice())?;
                cached.key_generator_dirty = false;
            }
        }
        Ok(())
    }

    /// Executes one request inside `write_txn` and returns its notification, which is only
    /// dispatched after the write transaction was resolved (committed or failed to commit). No
    /// callback is invoked while the transaction is still open, so script never observes a
    /// success for data that was rolled back.
    fn execute_readwrite_request(
        write_txn: &WriteTransaction,
        store_cache: &mut FxHashMap<String, CachedStore>,
        request: KvsOperation,
    ) -> PendingNotification {
        let KvsOperation {
            store_name,
            operation,
        } = request;

        // `CreateObjectStore` is special: the store does not exist yet when the request starts.
        let operation = match operation {
            AsyncOperation::Schema(AsyncSchemaOperation::CreateObjectStore {
                callback,
                key_path,
                auto_increment,
            }) => {
                let result =
                    Self::flush_dirty_key_generators(write_txn, store_cache).and_then(|()| {
                        store_cache.clear();
                        Self::create_store_in_txn(write_txn, &store_name, key_path, auto_increment)
                            .map(|_| ())
                    });
                return buffered_schema_callback(callback, result);
            },
            operation => operation,
        };

        if !store_cache.contains_key(&store_name) {
            let store = match write_txn.open_table(OBJECT_STORES_TABLE) {
                Ok(stores_table) => find_object_store(&stores_table, &store_name),
                Err(error) => Err(RedbEngineError::Table(error)),
            };
            match store {
                Ok(Some((id, record))) => {
                    store_cache.insert(
                        store_name.clone(),
                        CachedStore {
                            id,
                            record,
                            key_generator_dirty: false,
                        },
                    );
                },
                Ok(None) => {
                    return PendingNotification::OpError(operation, BackendError::StoreNotFound);
                },
                Err(error) => {
                    return PendingNotification::OpError(
                        operation,
                        backend_error_from_engine_error(&error),
                    );
                },
            }
        }

        // Remaining schema operations modify store/index metadata: flush pending key generators
        // and invalidate the cache before executing.
        if let AsyncOperation::Schema(schema_op) = operation {
            let flush_result = Self::flush_dirty_key_generators(write_txn, store_cache);
            store_cache.clear();
            return match schema_op {
                AsyncSchemaOperation::CreateIndex {
                    callback,
                    index_name,
                    key_path,
                    unique,
                    multi_entry,
                } => {
                    let result = flush_result.and_then(|()| {
                        Self::create_index_in_txn(
                            write_txn,
                            &store_name,
                            index_name,
                            key_path,
                            unique,
                            multi_entry,
                        )
                        .map(|_| ())
                    });
                    buffered_schema_callback(callback, result)
                },
                AsyncSchemaOperation::CreateObjectStore { .. } => {
                    unreachable!("Should be handled above");
                },
                AsyncSchemaOperation::DeleteIndex {
                    index_name,
                    callback,
                } => {
                    let result = flush_result.and_then(|()| {
                        Self::delete_index_in_txn(write_txn, &store_name, &index_name)
                    });
                    buffered_schema_callback(callback, result)
                },
                AsyncSchemaOperation::RenameObjectStore { callback, new_name } => {
                    let result = flush_result.and_then(|()| {
                        Self::rename_store_in_txn(write_txn, &store_name, &new_name)
                    });
                    buffered_schema_callback(callback, result)
                },
                AsyncSchemaOperation::DeleteObjectStore { callback } => {
                    let result = flush_result
                        .and_then(|()| Self::delete_store_in_txn(write_txn, &store_name));
                    buffered_schema_callback(callback, result)
                },
                AsyncSchemaOperation::RenameIndex {
                    index_name,
                    new_name,
                    callback,
                } => {
                    let result = flush_result.and_then(|()| {
                        Self::rename_index_in_txn(write_txn, &store_name, &index_name, &new_name)
                    });
                    buffered_schema_callback(callback, result)
                },
            };
        }

        let cached = store_cache
            .get_mut(&store_name)
            .expect("store was inserted above");
        let store_id = cached.id;

        match operation {
            AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                callback,
                key,
                value,
                should_overwrite,
                key_generator_current_number,
            }) => {
                let (key, next_key_generator) = match key {
                    Some(key) => (key, key_generator_current_number),
                    None => {
                        if cached.record.key_generator == 0 {
                            return PendingNotification::PutItem(
                                callback,
                                Err(BackendError::DbErr(
                                    "Missing key for PutItem request".to_string(),
                                )),
                            );
                        }
                        let Some(next_key_generator_current_number) =
                            cached.record.key_generator.checked_add(1)
                        else {
                            return PendingNotification::PutItem(
                                callback,
                                Err(BackendError::DbErr("Key generator overflow".to_string())),
                            );
                        };
                        (
                            IndexedDBKeyType::Number(cached.record.key_generator as f64),
                            Some(next_key_generator_current_number),
                        )
                    },
                };
                let result =
                    Self::put_item_data(write_txn, store_id, key, &value, should_overwrite)
                        .map_err(to_backend_error);
                if matches!(result, Ok(PutItemResult::Key(_)))
                    && let Some(next_kg) = next_key_generator
                {
                    cached.record.key_generator = next_kg;
                    cached.key_generator_dirty = true;
                }
                PendingNotification::PutItem(callback, result)
            },
            AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                callback,
                key_range,
            }) => {
                let result = (|| -> Result<(), RedbEngineError> {
                    let mut data_table = write_txn.open_table(OBJECT_DATA_TABLE)?;
                    remove_object_data_in_range(&mut data_table, store_id, &key_range)
                })()
                .map_err(to_backend_error);
                PendingNotification::Unit(callback, result)
            },
            AsyncOperation::ReadWrite(AsyncReadWriteOperation::Clear(callback)) => {
                let result = (|| -> Result<(), RedbEngineError> {
                    let mut data_table = write_txn.open_table(OBJECT_DATA_TABLE)?;
                    remove_object_data_in_range(
                        &mut data_table,
                        store_id,
                        &IndexedDBKeyRange::default(),
                    )
                })()
                .map_err(to_backend_error);
                PendingNotification::Unit(callback, result)
            },
            AsyncOperation::ReadOnly(operation) => match write_txn.open_table(OBJECT_DATA_TABLE) {
                Ok(data_table) => execute_read_operation(store_id, operation, &data_table),
                Err(error) => PendingNotification::OpError(
                    AsyncOperation::ReadOnly(operation),
                    backend_error_from_engine_error(&RedbEngineError::Table(error)),
                ),
            },
            AsyncOperation::Schema(_) => unreachable!("Schema operations handled above"),
        }
    }

    fn execute_readonly_request(
        read_txn: &ReadTransaction,
        store_ids: &mut FxHashMap<String, u64>,
        request: KvsOperation,
    ) -> PendingNotification {
        let KvsOperation {
            store_name,
            operation,
        } = request;
        let store_id = if let Some(&id) = store_ids.get(&store_name) {
            id
        } else {
            match read_txn.open_table(OBJECT_STORES_TABLE) {
                Ok(stores_table) => match find_object_store(&stores_table, &store_name) {
                    Ok(Some((store_id, _))) => {
                        store_ids.insert(store_name, store_id);
                        store_id
                    },
                    Ok(None) => {
                        return PendingNotification::OpError(
                            operation,
                            BackendError::StoreNotFound,
                        );
                    },
                    Err(error) => {
                        return PendingNotification::OpError(
                            operation,
                            backend_error_from_engine_error(&error),
                        );
                    },
                },
                Err(error) => {
                    return PendingNotification::OpError(
                        operation,
                        backend_error_from_engine_error(&RedbEngineError::Table(error)),
                    );
                },
            }
        };

        match operation {
            AsyncOperation::ReadOnly(operation) => match read_txn.open_table(OBJECT_DATA_TABLE) {
                Ok(data_table) => execute_read_operation(store_id, operation, &data_table),
                Err(error) => PendingNotification::OpError(
                    AsyncOperation::ReadOnly(operation),
                    backend_error_from_engine_error(&RedbEngineError::Table(error)),
                ),
            },
            operation => PendingNotification::OpError(
                operation,
                BackendError::DbErr(
                    "write operation on a readonly IndexedDB transaction".to_string(),
                ),
            ),
        }
    }

    fn run_readwrite_transaction(db: &Database, requests: VecDeque<KvsOperation>) {
        let write_txn = match db.begin_write() {
            Ok(write_txn) => write_txn,
            Err(error) => {
                let error = backend_error_from_engine_error(&RedbEngineError::Transaction(error));
                for request in requests {
                    request.operation.notify_error(error.clone());
                }
                return;
            },
        };
        // Request callbacks are buffered while the transaction is open and only dispatched once
        // the commit resolved: on success with their buffered result, on commit failure with the
        // commit error (QuotaExceeded for a full disk), so script never sees a success for data
        // that was rolled back.
        let mut store_cache: FxHashMap<String, CachedStore> = FxHashMap::default();
        let mut notifications = Vec::with_capacity(requests.len());
        for request in requests {
            notifications.push(Self::execute_readwrite_request(
                &write_txn,
                &mut store_cache,
                request,
            ));
        }
        if let Err(error) = Self::flush_dirty_key_generators(&write_txn, &mut store_cache) {
            drop(write_txn);
            error!("Failed to flush IndexedDB key generators to redb: {error:?}");
            let error = backend_error_from_engine_error(&error);
            for notification in notifications {
                notification.dispatch(Err(error.clone()));
            }
            return;
        }
        match write_txn.commit() {
            Ok(()) => {
                for notification in notifications {
                    notification.dispatch(Ok(()));
                }
            },
            Err(error) => {
                let error = RedbEngineError::Commit(error);
                error!("Failed to commit IndexedDB transaction to redb: {error:?}");
                let error = backend_error_from_engine_error(&error);
                for notification in notifications {
                    notification.dispatch(Err(error.clone()));
                }
            },
        }
    }

    fn run_readonly_transaction(db: &Database, requests: VecDeque<KvsOperation>) {
        let read_txn = match db.begin_read() {
            Ok(read_txn) => read_txn,
            Err(error) => {
                let error = backend_error_from_engine_error(&RedbEngineError::Transaction(error));
                for request in requests {
                    request.operation.notify_error(error.clone());
                }
                return;
            },
        };
        let mut store_ids: FxHashMap<String, u64> = FxHashMap::default();
        for request in requests {
            let notification = Self::execute_readonly_request(&read_txn, &mut store_ids, request);
            notification.dispatch(Ok(()));
        }
    }
}

impl KvsEngine for RedbEngine {
    type Error = RedbEngineError;

    fn create_store(
        &self,
        store_name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> Result<CreateObjectResult, Self::Error> {
        let write_txn = self.db.begin_write()?;
        let result = Self::create_store_in_txn(&write_txn, store_name, key_path, auto_increment)?;
        write_txn.commit()?;
        Ok(result)
    }

    fn delete_store(&self, store_name: &str) -> Result<(), Self::Error> {
        let write_txn = self.db.begin_write()?;
        Self::delete_store_in_txn(&write_txn, store_name)?;
        write_txn.commit()?;
        Ok(())
    }

    fn rename_store(&self, store_name: &str, new_name: &str) -> Result<(), Self::Error> {
        let write_txn = self.db.begin_write()?;
        Self::rename_store_in_txn(&write_txn, store_name, new_name)?;
        write_txn.commit()?;
        Ok(())
    }

    fn close_store(&self, _store_name: &str) -> Result<(), Self::Error> {
        Ok(())
    }

    fn process_transaction(
        &self,
        transaction: KvsTransaction,
        on_complete: Box<dyn FnOnce() + Send + 'static>,
    ) {
        let KvsTransaction { mode, requests } = transaction;
        let spawning_pool = if mode == IndexedDBTxnMode::Readonly {
            self.read_pool.clone()
        } else {
            self.write_pool.clone()
        };
        let db = self.db.clone();
        spawning_pool.spawn(move || {
            match mode {
                IndexedDBTxnMode::Readonly => Self::run_readonly_transaction(&db, requests),
                IndexedDBTxnMode::Readwrite | IndexedDBTxnMode::Versionchange => {
                    Self::run_readwrite_transaction(&db, requests)
                },
            }
            // Drop the worker's `Arc<Database>` before signaling completion so that
            // callers or LRU eviction triggered by `on_complete()` cannot observe
            // `DatabaseAlreadyOpen` when immediately reopening the redb file.
            drop(db);
            on_complete();
        });
    }

    fn key_generator_current_number(&self, store_name: &str) -> Option<i64> {
        let (_, record) = self.find_store(store_name).ok()??;
        (record.key_generator != 0).then_some(record.key_generator)
    }

    fn set_key_generator_current_number(
        &self,
        store_name: &str,
        current_number: i64,
    ) -> Result<(), Self::Error> {
        let write_txn = self.db.begin_write()?;
        {
            let mut stores_table = write_txn.open_table(OBJECT_STORES_TABLE)?;
            let Some((store_id, mut record)) = find_object_store(&stores_table, store_name)? else {
                return Err(RedbEngineError::NotFound);
            };
            record.key_generator = current_number;
            let record_bytes = serialize_record(&record)?;
            stores_table.insert(store_id, record_bytes.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    fn key_path(&self, store_name: &str) -> Option<KeyPath> {
        let (_, record) = self.find_store(store_name).ok()??;
        record.key_path
    }

    fn object_store_names(&self) -> Result<Vec<String>, Self::Error> {
        let read_txn = self.db.begin_read()?;
        let stores_table = read_txn.open_table(OBJECT_STORES_TABLE)?;
        let mut names = Vec::new();
        for entry in stores_table.iter()? {
            let (_, value) = entry?;
            let record: ObjectStoreRecord = deserialize_record(value.value())?;
            names.push(record.name);
        }
        Ok(names)
    }

    fn object_store_ids(&self) -> Result<Vec<(i64, String)>, Self::Error> {
        let read_txn = self.db.begin_read()?;
        let stores_table = read_txn.open_table(OBJECT_STORES_TABLE)?;
        let mut ids = Vec::new();
        for entry in stores_table.iter()? {
            let (id, value) = entry?;
            let record: ObjectStoreRecord = deserialize_record(value.value())?;
            let id = i64::try_from(id.value()).unwrap_or(i64::MAX);
            ids.push((id, record.name));
        }
        Ok(ids)
    }

    fn indexes(&self, store_name: &str) -> Result<Vec<IndexedDBIndex>, Self::Error> {
        let read_txn = self.db.begin_read()?;
        let store_id = {
            let stores_table = read_txn.open_table(OBJECT_STORES_TABLE)?;
            match find_object_store(&stores_table, store_name)? {
                Some((store_id, _)) => store_id,
                None => return Err(RedbEngineError::NotFound),
            }
        };
        let indexes_table = read_txn.open_table(INDEXES_TABLE)?;
        let indexes = collect_indexes(&indexes_table, store_id)?
            .into_iter()
            .map(|(_, record)| IndexedDBIndex {
                name: record.name,
                key_path: record.key_path,
                unique: record.unique,
                multi_entry: record.multi_entry,
            })
            .collect();
        Ok(indexes)
    }

    fn create_index(
        &self,
        store_name: &str,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> Result<CreateObjectResult, Self::Error> {
        let write_txn = self.db.begin_write()?;
        let result = Self::create_index_in_txn(
            &write_txn,
            store_name,
            index_name,
            key_path,
            unique,
            multi_entry,
        )?;
        write_txn.commit()?;
        Ok(result)
    }

    fn delete_index(&self, store_name: &str, index_name: String) -> Result<(), Self::Error> {
        let write_txn = self.db.begin_write()?;
        Self::delete_index_in_txn(&write_txn, store_name, &index_name)?;
        write_txn.commit()?;
        Ok(())
    }

    fn version(&self) -> Result<u64, Self::Error> {
        let read_txn = self.db.begin_read()?;
        let database_table = read_txn.open_table(DATABASE_TABLE)?;
        Ok(read_database_record(&database_table)?.version)
    }

    fn set_version(&self, version: u64) -> Result<(), Self::Error> {
        let write_txn = self.db.begin_write()?;
        {
            let mut database_table = write_txn.open_table(DATABASE_TABLE)?;
            let mut record = read_database_record(&database_table)?;
            record.version = version;
            let record_bytes = serialize_record(&record)?;
            database_table.insert(DATABASE_KEY, record_bytes.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }
}

impl MallocSizeOf for RedbEngine {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        self.db_path.size_of(ops)
            + self.created_db_path.size_of(ops)
            + self.db.cache_stats().used_bytes()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use profile_traits::generic_callback::GenericCallback;
    use serde::{Deserialize, Serialize};
    use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
    use servo_base::threadpool::ThreadPool;
    use servo_url::ImmutableOrigin;
    use servo_url::origin::Scheme;
    use storage_traits::indexeddb::{
        AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, AsyncSchemaOperation,
        BackendError, BackendResult, CreateObjectResult, IndexedDBKeyRange, IndexedDBKeyType,
        IndexedDBTxnMode, KeyPath, PutItemResult,
    };
    use url::Host;

    use super::{RedbEngine, RedbEngineError};
    use crate::indexeddb::IndexedDBDescription;
    #[cfg(feature = "legacy-sqlite-migration")]
    use crate::indexeddb::engines::SqliteEngine;
    use crate::indexeddb::engines::{KvsEngine, KvsOperation, KvsTransaction};

    fn test_origin() -> ImmutableOrigin {
        ImmutableOrigin::Tuple(
            Scheme::Other("test_origin".to_string()),
            Host::Domain("localhost".to_string()),
            80,
        )
    }

    fn description() -> IndexedDBDescription {
        IndexedDBDescription {
            name: "test_db".to_string(),
            origin: test_origin(),
        }
    }

    fn get_channel<T>() -> (GenericSender<T>, GenericReceiver<T>)
    where
        T: for<'de> Deserialize<'de> + Serialize,
    {
        generic_channel::channel().unwrap()
    }

    fn get_callback<T>(chan: GenericSender<T>) -> GenericCallback<T>
    where
        T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
    {
        GenericCallback::new(move |result| {
            assert!(chan.send(result.unwrap()).is_ok());
        })
        .expect("Could not construct callback")
    }

    /// Callback that forwards the raw `BackendResult` to a std channel (used to assert errors).
    fn result_callback<T>(sender: std::sync::mpsc::Sender<T>) -> GenericCallback<T>
    where
        T: for<'de> Deserialize<'de> + Serialize + Send + 'static,
    {
        GenericCallback::new(move |result| {
            let _ = sender.send(result.unwrap());
        })
        .expect("Could not construct callback")
    }

    /// Callback that ignores whatever the engine sends (success or error).
    fn discard_callback<T>() -> GenericCallback<T>
    where
        T: for<'de> Deserialize<'de> + Serialize + Send + 'static,
    {
        GenericCallback::new(|_| {}).expect("Could not construct callback")
    }

    fn put_operation(
        store_name: &str,
        key: Option<IndexedDBKeyType>,
        value: Vec<u8>,
        should_overwrite: bool,
    ) -> KvsOperation {
        KvsOperation {
            store_name: store_name.to_string(),
            operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                callback: discard_callback(),
                key,
                value,
                should_overwrite,
                key_generator_current_number: None,
            }),
        }
    }

    fn run_transaction<E: KvsEngine>(
        engine: &E,
        mode: IndexedDBTxnMode,
        requests: Vec<KvsOperation>,
    ) {
        let (done_sender, done_receiver) = std::sync::mpsc::channel();
        engine.process_transaction(
            KvsTransaction {
                mode,
                requests: std::collections::VecDeque::from(requests),
            },
            Box::new(move || {
                let _ = done_sender.send(());
            }),
        );
        done_receiver.recv().expect("transaction should complete");
    }

    fn new_engine(directory: &Path) -> RedbEngine {
        RedbEngine::new(
            directory.to_path_buf(),
            true,
            &description(),
            ThreadPool::global(),
        )
        .expect("Failed to create redb engine")
    }

    #[test]
    fn test_transactions_and_ranges() {
        let directory = tempfile::tempdir().expect("Failed to create temp dir");
        let engine = new_engine(directory.path());

        assert_eq!(engine.version().unwrap(), 0);
        engine.set_version(4).unwrap();
        assert_eq!(engine.version().unwrap(), 4);

        let store_name = "test_store";
        assert_eq!(
            engine.create_store(store_name, None, false).unwrap(),
            CreateObjectResult::Created
        );
        // Creating an existing store again reports AlreadyExists and keeps its metadata.
        assert_eq!(
            engine.create_store(store_name, None, true).unwrap(),
            CreateObjectResult::AlreadyExists
        );
        assert_eq!(engine.key_generator_current_number(store_name), None);

        let put = get_channel();
        let put2 = get_channel();
        let put3 = get_channel();
        let put_dup = get_channel();
        let put_overwrite = get_channel();
        let get_item_some = get_channel();
        let get_item_none = get_channel();
        let get_all_items = get_channel();
        let get_all_keys = get_channel();
        let get_key = get_channel();
        let count = get_channel();
        let iterate = get_channel();
        let remove = get_channel();
        let clear = get_channel();

        run_transaction(
            &engine,
            IndexedDBTxnMode::Readwrite,
            vec![
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback: get_callback(put.0),
                        key: Some(IndexedDBKeyType::Number(1.0)),
                        value: vec![1, 2, 3],
                        should_overwrite: false,
                        key_generator_current_number: None,
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback: get_callback(put2.0),
                        key: Some(IndexedDBKeyType::String("2.0".to_string())),
                        value: vec![4, 5, 6],
                        should_overwrite: false,
                        key_generator_current_number: None,
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback: get_callback(put3.0),
                        key: Some(IndexedDBKeyType::Array(vec![
                            IndexedDBKeyType::String("3".to_string()),
                            IndexedDBKeyType::Number(0.0),
                        ])),
                        value: vec![7, 8, 9],
                        should_overwrite: false,
                        key_generator_current_number: None,
                    }),
                },
                // Putting an existing key without overwrite reports CannotOverwrite.
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback: get_callback(put_dup.0),
                        key: Some(IndexedDBKeyType::Number(1.0)),
                        value: vec![10, 11, 12],
                        should_overwrite: false,
                        key_generator_current_number: None,
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback: get_callback(put_overwrite.0),
                        key: Some(IndexedDBKeyType::Number(1.0)),
                        value: vec![13, 14, 15],
                        should_overwrite: true,
                        key_generator_current_number: None,
                    }),
                },
                // Reads in the same batch observe the writes performed above.
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                        callback: get_callback(get_item_some.0),
                        key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                        callback: get_callback(get_item_none.0),
                        key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(5.0)),
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                        callback: get_callback(get_all_items.0),
                        key_range: IndexedDBKeyRange::lower_bound(
                            IndexedDBKeyType::Number(0.0),
                            false,
                        ),
                        count: None,
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                        callback: get_callback(get_all_keys.0),
                        key_range: IndexedDBKeyRange::default(),
                        count: None,
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetKey {
                        callback: get_callback(get_key.0),
                        key_range: IndexedDBKeyRange::lower_bound(
                            IndexedDBKeyType::Number(0.5),
                            false,
                        ),
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                        callback: get_callback(count.0),
                        key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Iterate {
                        callback: get_callback(iterate.0),
                        key_range: IndexedDBKeyRange::lower_bound(
                            IndexedDBKeyType::Number(0.0),
                            false,
                        ),
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                        callback: get_callback(remove.0),
                        key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::Clear(
                        get_callback(clear.0),
                    )),
                },
            ],
        );

        put.1.recv().unwrap().unwrap();
        put2.1.recv().unwrap().unwrap();
        put3.1.recv().unwrap().unwrap();
        assert_eq!(
            put_dup.1.recv().unwrap().unwrap(),
            PutItemResult::CannotOverwrite
        );
        assert_eq!(
            put_overwrite.1.recv().unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(1.0))
        );
        assert_eq!(
            get_item_some.1.recv().unwrap().unwrap(),
            Some(vec![13, 14, 15])
        );
        assert_eq!(get_item_none.1.recv().unwrap().unwrap(), None);
        let all_items = get_all_items.1.recv().unwrap().unwrap();
        assert_eq!(all_items.len(), 3);
        assert!(all_items.contains(&vec![13, 14, 15]));
        assert!(all_items.contains(&vec![4, 5, 6]));
        assert!(all_items.contains(&vec![7, 8, 9]));
        // Keys are returned in bytewise (IndexedDB key) order.
        assert_eq!(
            get_all_keys.1.recv().unwrap().unwrap(),
            vec![
                IndexedDBKeyType::Number(1.0),
                IndexedDBKeyType::String("2.0".to_string()),
                IndexedDBKeyType::Array(vec![
                    IndexedDBKeyType::String("3".to_string()),
                    IndexedDBKeyType::Number(0.0),
                ]),
            ]
        );
        assert_eq!(
            get_key.1.recv().unwrap().unwrap(),
            Some(IndexedDBKeyType::Number(1.0))
        );
        assert_eq!(count.1.recv().unwrap().unwrap(), 1);
        let records = iterate.1.recv().unwrap().unwrap();
        assert_eq!(records.len(), 3);
        for record in &records {
            assert_eq!(record.key, record.primary_key);
        }
        assert_eq!(records[0].key, IndexedDBKeyType::Number(1.0));
        assert_eq!(records[0].value, vec![13, 14, 15]);
        remove.1.recv().unwrap().unwrap();
        clear.1.recv().unwrap().unwrap();

        // The batch committed: a later read-only transaction sees an empty store.
        let remaining_keys = get_channel();
        let remaining_count = get_channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readonly,
            vec![
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                        callback: get_callback(remaining_keys.0),
                        key_range: IndexedDBKeyRange::default(),
                        count: None,
                    }),
                },
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                        callback: get_callback(remaining_count.0),
                        key_range: IndexedDBKeyRange::default(),
                    }),
                },
            ],
        );
        assert!(remaining_keys.1.recv().unwrap().unwrap().is_empty());
        assert_eq!(remaining_count.1.recv().unwrap().unwrap(), 0);

        // Requests against a missing store report StoreNotFound.
        let (missing_sender, missing_receiver) = std::sync::mpsc::channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readonly,
            vec![KvsOperation {
                store_name: "missing".to_string(),
                operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                    callback: result_callback(missing_sender),
                    key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                }),
            }],
        );
        let missing_result: BackendResult<Option<Vec<u8>>> = missing_receiver.recv().unwrap();
        assert_eq!(missing_result, Err(BackendError::StoreNotFound));
    }

    #[test]
    fn test_count_limit_and_upper_bounds() {
        let directory = tempfile::tempdir().expect("Failed to create temp dir");
        let engine = new_engine(directory.path());
        let store_name = "numbers";
        engine.create_store(store_name, None, false).unwrap();
        let requests = (1..=10)
            .map(|key| {
                put_operation(
                    store_name,
                    Some(IndexedDBKeyType::Number(key as f64)),
                    vec![key as u8],
                    false,
                )
            })
            .collect();
        run_transaction(&engine, IndexedDBTxnMode::Readwrite, requests);

        let (keys_sender, keys_receiver) = std::sync::mpsc::channel();
        let (limited_sender, limited_receiver) = std::sync::mpsc::channel();
        let (items_sender, items_receiver) = std::sync::mpsc::channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readonly,
            vec![
                // Upper bound closed: 1..=3.
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                        callback: result_callback(keys_sender),
                        key_range: IndexedDBKeyRange::upper_bound(
                            IndexedDBKeyType::Number(3.0),
                            false,
                        ),
                        count: None,
                    }),
                },
                // Count limits the number of returned items.
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                        callback: result_callback(limited_sender),
                        key_range: IndexedDBKeyRange::default(),
                        count: Some(2),
                    }),
                },
                // Upper bound open: 1..<3.
                KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                        callback: result_callback(items_sender),
                        key_range: IndexedDBKeyRange::upper_bound(
                            IndexedDBKeyType::Number(3.0),
                            true,
                        ),
                        count: None,
                    }),
                },
            ],
        );
        let keys: BackendResult<Vec<IndexedDBKeyType>> = keys_receiver.recv().unwrap();
        assert_eq!(
            keys.unwrap(),
            vec![
                IndexedDBKeyType::Number(1.0),
                IndexedDBKeyType::Number(2.0),
                IndexedDBKeyType::Number(3.0),
            ]
        );
        let limited: BackendResult<Vec<Vec<u8>>> = limited_receiver.recv().unwrap();
        assert_eq!(limited.unwrap(), vec![vec![1], vec![2]]);
        let items: BackendResult<Vec<Vec<u8>>> = items_receiver.recv().unwrap();
        assert_eq!(items.unwrap(), vec![vec![1], vec![2]]);
    }

    #[test]
    fn test_remove_range_respects_open_bounds() {
        fn remaining_keys_after_delete(
            lower: i32,
            upper: i32,
            lower_open: bool,
            upper_open: bool,
        ) -> Vec<i32> {
            let directory = tempfile::tempdir().expect("Failed to create temp dir");
            let engine = new_engine(directory.path());
            let store_name = "test_store";
            engine.create_store(store_name, None, false).unwrap();

            let seed_requests = (1..=10)
                .map(|key| {
                    put_operation(
                        store_name,
                        Some(IndexedDBKeyType::Number(key as f64)),
                        vec![key as u8],
                        false,
                    )
                })
                .collect();
            run_transaction(&engine, IndexedDBTxnMode::Readwrite, seed_requests);

            let (remove_sender, remove_receiver) = std::sync::mpsc::channel();
            run_transaction(
                &engine,
                IndexedDBTxnMode::Readwrite,
                vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                        callback: result_callback(remove_sender),
                        key_range: IndexedDBKeyRange::new(
                            Some(IndexedDBKeyType::Number(lower as f64)),
                            Some(IndexedDBKeyType::Number(upper as f64)),
                            lower_open,
                            upper_open,
                        ),
                    }),
                }],
            );
            let result: BackendResult<()> = remove_receiver.recv().unwrap();
            result.unwrap();

            let (keys_sender, keys_receiver) = std::sync::mpsc::channel();
            run_transaction(
                &engine,
                IndexedDBTxnMode::Readonly,
                vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                        callback: result_callback(keys_sender),
                        key_range: IndexedDBKeyRange::default(),
                        count: None,
                    }),
                }],
            );
            let keys: BackendResult<Vec<IndexedDBKeyType>> = keys_receiver.recv().unwrap();
            keys.unwrap()
                .into_iter()
                .map(|raw_key| match raw_key {
                    IndexedDBKeyType::Number(number) => number as i32,
                    other => panic!("Expected numeric key, got {other:?}"),
                })
                .collect()
        }

        assert_eq!(
            remaining_keys_after_delete(3, 8, false, false),
            vec![1, 2, 9, 10]
        );
        assert_eq!(
            remaining_keys_after_delete(3, 8, true, false),
            vec![1, 2, 3, 9, 10]
        );
        assert_eq!(
            remaining_keys_after_delete(3, 8, false, true),
            vec![1, 2, 8, 9, 10]
        );
        assert_eq!(
            remaining_keys_after_delete(3, 8, true, true),
            vec![1, 2, 3, 8, 9, 10]
        );
    }

    #[test]
    fn test_auto_increment_and_key_generator() {
        let directory = tempfile::tempdir().expect("Failed to create temp dir");
        let engine = new_engine(directory.path());
        assert_eq!(
            engine.create_store("auto", None, true).unwrap(),
            CreateObjectResult::Created
        );
        assert_eq!(
            engine.create_store("manual", None, false).unwrap(),
            CreateObjectResult::Created
        );

        // A store created with auto_increment starts its key generator at 1.
        assert_eq!(engine.key_generator_current_number("auto"), Some(1));
        assert_eq!(engine.key_generator_current_number("manual"), None);
        assert_eq!(engine.key_generator_current_number("missing"), None);

        let put = get_channel();
        let put2 = get_channel();
        let put_missing_key = get_channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readwrite,
            vec![
                KvsOperation {
                    store_name: "auto".to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback: get_callback(put.0),
                        key: None,
                        value: vec![10],
                        should_overwrite: false,
                        key_generator_current_number: None,
                    }),
                },
                KvsOperation {
                    store_name: "auto".to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback: get_callback(put2.0),
                        key: None,
                        value: vec![11],
                        should_overwrite: false,
                        key_generator_current_number: None,
                    }),
                },
                KvsOperation {
                    store_name: "manual".to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback: get_callback(put_missing_key.0),
                        key: None,
                        value: vec![12],
                        should_overwrite: false,
                        key_generator_current_number: None,
                    }),
                },
            ],
        );
        assert_eq!(
            put.1.recv().unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(1.0))
        );
        assert_eq!(
            put2.1.recv().unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(2.0))
        );
        let missing_key_result = put_missing_key.1.recv().unwrap();
        assert!(matches!(missing_key_result, Err(BackendError::DbErr(_))));
        assert_eq!(engine.key_generator_current_number("auto"), Some(3));

        // An explicit key may carry the new generator current number.
        let put_explicit = get_channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readwrite,
            vec![KvsOperation {
                store_name: "auto".to_string(),
                operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                    callback: get_callback(put_explicit.0),
                    key: Some(IndexedDBKeyType::Number(10.0)),
                    value: vec![20],
                    should_overwrite: false,
                    key_generator_current_number: Some(11),
                }),
            }],
        );
        assert_eq!(
            put_explicit.1.recv().unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(10.0))
        );
        assert_eq!(engine.key_generator_current_number("auto"), Some(11));

        let put_next = get_channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readwrite,
            vec![KvsOperation {
                store_name: "auto".to_string(),
                operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                    callback: get_callback(put_next.0),
                    key: None,
                    value: vec![21],
                    should_overwrite: false,
                    key_generator_current_number: None,
                }),
            }],
        );
        assert_eq!(
            put_next.1.recv().unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(11.0))
        );
        assert_eq!(engine.key_generator_current_number("auto"), Some(12));

        // Setting the generator current number persists it and rejects missing stores.
        engine
            .set_key_generator_current_number("auto", 42)
            .unwrap();
        assert_eq!(engine.key_generator_current_number("auto"), Some(42));
        assert!(
            engine
                .set_key_generator_current_number("missing", 1)
                .is_err()
        );

        let put_after_set = get_channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readwrite,
            vec![KvsOperation {
                store_name: "auto".to_string(),
                operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                    callback: get_callback(put_after_set.0),
                    key: None,
                    value: vec![22],
                    should_overwrite: false,
                    key_generator_current_number: None,
                }),
            }],
        );
        assert_eq!(
            put_after_set.1.recv().unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(42.0))
        );
        assert_eq!(engine.key_generator_current_number("auto"), Some(43));

        // A generated key that already exists reports CannotOverwrite and does not advance the
        // generator (same behaviour as the legacy engine).
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readwrite,
            vec![put_operation(
                "auto",
                Some(IndexedDBKeyType::Number(43.0)),
                vec![23],
                false,
            )],
        );
        let put_collision = get_channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readwrite,
            vec![KvsOperation {
                store_name: "auto".to_string(),
                operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                    callback: get_callback(put_collision.0),
                    key: None,
                    value: vec![24],
                    should_overwrite: false,
                    key_generator_current_number: None,
                }),
            }],
        );
        assert_eq!(
            put_collision.1.recv().unwrap().unwrap(),
            PutItemResult::CannotOverwrite
        );
        assert_eq!(engine.key_generator_current_number("auto"), Some(43));
    }

    #[test]
    fn test_store_and_index_management() {
        let directory = tempfile::tempdir().expect("Failed to create temp dir");
        let engine = new_engine(directory.path());

        assert_eq!(
            engine
                .create_store("books", Some(KeyPath::String("id".to_string())), false)
                .unwrap(),
            CreateObjectResult::Created
        );
        assert_eq!(
            engine.create_store("authors", None, true).unwrap(),
            CreateObjectResult::Created
        );
        assert_eq!(
            engine.key_path("books"),
            Some(KeyPath::String("id".to_string()))
        );
        assert_eq!(engine.key_path("authors"), None);
        assert_eq!(engine.key_path("missing"), None);
        assert_eq!(
            engine.object_store_names().unwrap(),
            vec!["books".to_string(), "authors".to_string()]
        );
        assert_eq!(
            engine.object_store_ids().unwrap(),
            vec![(1, "books".to_string()), (2, "authors".to_string())]
        );

        // Indexes through the trait methods.
        assert_eq!(
            engine
                .create_index(
                    "books",
                    "by_title".to_string(),
                    KeyPath::String("title".to_string()),
                    true,
                    false,
                )
                .unwrap(),
            CreateObjectResult::Created
        );
        assert_eq!(
            engine
                .create_index(
                    "books",
                    "by_title".to_string(),
                    KeyPath::String("title".to_string()),
                    true,
                    false,
                )
                .unwrap(),
            CreateObjectResult::AlreadyExists
        );
        assert_eq!(
            engine
                .create_index(
                    "books",
                    "by_tags".to_string(),
                    KeyPath::Sequence(vec!["tags".to_string()]),
                    false,
                    true,
                )
                .unwrap(),
            CreateObjectResult::Created
        );
        assert!(
            engine
                .create_index(
                    "missing",
                    "idx".to_string(),
                    KeyPath::String("id".to_string()),
                    false,
                    false,
                )
                .is_err()
        );
        let indexes = engine.indexes("books").unwrap();
        assert_eq!(indexes.len(), 2);
        assert_eq!(indexes[0].name, "by_title");
        assert!(indexes[0].unique);
        assert!(!indexes[0].multi_entry);
        assert_eq!(indexes[0].key_path, KeyPath::String("title".to_string()));
        assert_eq!(indexes[1].name, "by_tags");
        assert!(!indexes[1].unique);
        assert!(indexes[1].multi_entry);
        assert_eq!(
            indexes[1].key_path,
            KeyPath::Sequence(vec!["tags".to_string()])
        );
        assert!(engine.indexes("missing").is_err());

        engine
            .delete_index("books", "by_title".to_string())
            .unwrap();
        let indexes = engine.indexes("books").unwrap();
        assert_eq!(indexes.len(), 1);
        assert_eq!(indexes[0].name, "by_tags");
        // Deleting a missing index of an existing store is not an error, deleting an index of a
        // missing store is.
        engine
            .delete_index("books", "missing_index".to_string())
            .unwrap();
        assert!(
            engine
                .delete_index("missing", "by_tags".to_string())
                .is_err()
        );

        // Renaming an index is only exposed through a schema transaction.
        run_transaction(
            &engine,
            IndexedDBTxnMode::Versionchange,
            vec![KvsOperation {
                store_name: "books".to_string(),
                operation: AsyncOperation::Schema(AsyncSchemaOperation::RenameIndex {
                    callback: discard_callback(),
                    index_name: "by_tags".to_string(),
                    new_name: "by_labels".to_string(),
                }),
            }],
        );
        let indexes = engine.indexes("books").unwrap();
        assert_eq!(indexes.len(), 1);
        assert_eq!(indexes[0].name, "by_labels");

        // Rename a store.
        engine.rename_store("authors", "writers").unwrap();
        assert_eq!(
            engine.object_store_names().unwrap(),
            vec!["books".to_string(), "writers".to_string()]
        );
        assert_eq!(
            engine.object_store_ids().unwrap(),
            vec![(1, "books".to_string()), (2, "writers".to_string())]
        );
        assert!(engine.rename_store("missing", "other").is_err());
        assert!(engine.rename_store("writers", "books").is_err());

        // Records are removed together with their store.
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readwrite,
            vec![put_operation(
                "books",
                Some(IndexedDBKeyType::Number(7.0)),
                vec![7],
                false,
            )],
        );
        engine.delete_store("books").unwrap();
        assert!(engine.delete_store("books").is_err());
        assert_eq!(
            engine.object_store_names().unwrap(),
            vec!["writers".to_string()]
        );
        // New stores get a fresh, monotonically increasing id (AUTOINCREMENT never reuses ids).
        assert_eq!(
            engine.create_store("books", None, false).unwrap(),
            CreateObjectResult::Created
        );
        assert_eq!(
            engine.object_store_ids().unwrap(),
            vec![(2, "writers".to_string()), (3, "books".to_string())]
        );
        let count = get_channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readonly,
            vec![KvsOperation {
                store_name: "books".to_string(),
                operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                    callback: get_callback(count.0),
                    key_range: IndexedDBKeyRange::default(),
                }),
            }],
        );
        assert_eq!(count.1.recv().unwrap().unwrap(), 0);
    }

    #[test]
    fn test_schema_operations_through_transactions() {
        let directory = tempfile::tempdir().expect("Failed to create temp dir");
        let engine = new_engine(directory.path());

        // CreateObjectStore through the transaction path.
        run_transaction(
            &engine,
            IndexedDBTxnMode::Versionchange,
            vec![KvsOperation {
                store_name: "s1".to_string(),
                operation: AsyncOperation::Schema(AsyncSchemaOperation::CreateObjectStore {
                    callback: discard_callback(),
                    key_path: Some(KeyPath::String("key".to_string())),
                    auto_increment: true,
                }),
            }],
        );
        assert_eq!(
            engine.key_path("s1"),
            Some(KeyPath::String("key".to_string()))
        );
        assert_eq!(engine.key_generator_current_number("s1"), Some(1));

        // CreateIndex through the transaction path.
        run_transaction(
            &engine,
            IndexedDBTxnMode::Versionchange,
            vec![KvsOperation {
                store_name: "s1".to_string(),
                operation: AsyncOperation::Schema(AsyncSchemaOperation::CreateIndex {
                    callback: discard_callback(),
                    index_name: "by_value".to_string(),
                    key_path: KeyPath::String("value".to_string()),
                    unique: false,
                    multi_entry: false,
                }),
            }],
        );
        assert_eq!(engine.indexes("s1").unwrap().len(), 1);

        // RenameObjectStore through the transaction path.
        run_transaction(
            &engine,
            IndexedDBTxnMode::Versionchange,
            vec![KvsOperation {
                store_name: "s1".to_string(),
                operation: AsyncOperation::Schema(AsyncSchemaOperation::RenameObjectStore {
                    callback: discard_callback(),
                    new_name: "s2".to_string(),
                }),
            }],
        );
        assert_eq!(engine.object_store_names().unwrap(), vec!["s2".to_string()]);

        // DeleteIndex through the transaction path.
        run_transaction(
            &engine,
            IndexedDBTxnMode::Versionchange,
            vec![KvsOperation {
                store_name: "s2".to_string(),
                operation: AsyncOperation::Schema(AsyncSchemaOperation::DeleteIndex {
                    callback: discard_callback(),
                    index_name: "by_value".to_string(),
                }),
            }],
        );
        assert!(engine.indexes("s2").unwrap().is_empty());

        // DeleteObjectStore through the transaction path.
        run_transaction(
            &engine,
            IndexedDBTxnMode::Versionchange,
            vec![KvsOperation {
                store_name: "s2".to_string(),
                operation: AsyncOperation::Schema(AsyncSchemaOperation::DeleteObjectStore {
                    callback: discard_callback(),
                }),
            }],
        );
        assert!(engine.object_store_names().unwrap().is_empty());

        // Errors in schema operations are delivered through the abort callback.
        let (error_sender, error_receiver) = std::sync::mpsc::channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Versionchange,
            vec![KvsOperation {
                store_name: "missing".to_string(),
                operation: AsyncOperation::Schema(AsyncSchemaOperation::DeleteObjectStore {
                    callback: GenericCallback::new(move |result| {
                        let _ = error_sender.send(result.unwrap());
                    })
                    .expect("Could not construct callback"),
                }),
            }],
        );
        let error: BackendError = error_receiver.recv().unwrap();
        // The store lookup happens before the schema operation, so a missing store is reported
        // as `StoreNotFound` through the abort callback (same as the legacy engine).
        assert!(matches!(error, BackendError::StoreNotFound));
    }

    #[test]
    fn test_persists_across_reopen() {
        let directory = tempfile::tempdir().expect("Failed to create temp dir");
        {
            let engine = new_engine(directory.path());
            engine.set_version(5).unwrap();
            engine
                .create_store("books", Some(KeyPath::String("id".to_string())), true)
                .unwrap();
            engine
                .create_index(
                    "books",
                    "by_title".to_string(),
                    KeyPath::String("title".to_string()),
                    false,
                    false,
                )
                .unwrap();

            let put = get_channel();
            let put_auto = get_channel();
            run_transaction(
                &engine,
                IndexedDBTxnMode::Readwrite,
                vec![
                    KvsOperation {
                        store_name: "books".to_string(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put.0),
                            key: Some(IndexedDBKeyType::Number(2.0)),
                            value: vec![1],
                            should_overwrite: false,
                            key_generator_current_number: None,
                        }),
                    },
                    KvsOperation {
                        store_name: "books".to_string(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put_auto.0),
                            key: None,
                            value: vec![2],
                            should_overwrite: false,
                            key_generator_current_number: None,
                        }),
                    },
                ],
            );
            assert_eq!(
                put.1.recv().unwrap().unwrap(),
                PutItemResult::Key(IndexedDBKeyType::Number(2.0))
            );
            assert_eq!(
                put_auto.1.recv().unwrap().unwrap(),
                PutItemResult::Key(IndexedDBKeyType::Number(1.0))
            );
            assert!(directory.path().join("indexeddb.redb").exists());
        }

        // Reopening reads everything from indexeddb.redb.
        let engine = RedbEngine::new(
            directory.path().to_path_buf(),
            false,
            &description(),
            ThreadPool::global(),
        )
        .unwrap();
        assert_eq!(engine.version().unwrap(), 5);
        assert_eq!(
            engine.object_store_ids().unwrap(),
            vec![(1, "books".to_string())]
        );
        assert_eq!(
            engine.key_path("books"),
            Some(KeyPath::String("id".to_string()))
        );
        assert_eq!(engine.key_generator_current_number("books"), Some(2));
        assert_eq!(engine.indexes("books").unwrap().len(), 1);

        let (keys_sender, keys_receiver) = std::sync::mpsc::channel();
        let (items_sender, items_receiver) = std::sync::mpsc::channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readonly,
            vec![
                KvsOperation {
                    store_name: "books".to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                        callback: result_callback(keys_sender),
                        key_range: IndexedDBKeyRange::default(),
                        count: None,
                    }),
                },
                KvsOperation {
                    store_name: "books".to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                        callback: result_callback(items_sender),
                        key_range: IndexedDBKeyRange::default(),
                        count: None,
                    }),
                },
            ],
        );
        let keys: BackendResult<Vec<IndexedDBKeyType>> = keys_receiver.recv().unwrap();
        assert_eq!(
            keys.unwrap(),
            vec![
                IndexedDBKeyType::Number(1.0),
                IndexedDBKeyType::Number(2.0),
            ]
        );
        let items: BackendResult<Vec<Vec<u8>>> = items_receiver.recv().unwrap();
        assert_eq!(items.unwrap(), vec![vec![2], vec![1]]);
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    fn wait_until_sqlite_wal_is_gone(sqlite_path: &Path) {
        let wal_path = sqlite_path.with_extension("sqlite-wal");
        for _ in 0..500 {
            if !wal_path.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("legacy SQLite WAL was not checkpointed and removed");
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[test]
    fn test_migrates_legacy_sqlite_database() {
        let directory = tempfile::tempdir().expect("Failed to create temp dir");
        let description = description();
        let sqlite_path = directory.path().join("indexeddb.sqlite");

        // 1. Build a legacy database with the SQLite engine.
        {
            let legacy = SqliteEngine::new(
                directory.path().to_path_buf(),
                true,
                &description,
                ThreadPool::global(),
            )
            .expect("Failed to create legacy SQLite engine");
            legacy.set_version(7).unwrap();
            assert_eq!(
                legacy
                    .create_store("books", Some(KeyPath::String("id".to_string())), true)
                    .unwrap(),
                CreateObjectResult::Created
            );
            assert_eq!(
                legacy.create_store("notes", None, false).unwrap(),
                CreateObjectResult::Created
            );
            assert_eq!(
                legacy
                    .create_index(
                        "books",
                        "by_title".to_string(),
                        KeyPath::String("title".to_string()),
                        true,
                        false,
                    )
                    .unwrap(),
                CreateObjectResult::Created
            );
            assert_eq!(
                legacy
                    .create_index(
                        "books",
                        "by_tags".to_string(),
                        KeyPath::Sequence(vec!["tags".to_string()]),
                        false,
                        true,
                    )
                    .unwrap(),
                CreateObjectResult::Created
            );

            run_transaction(
                &legacy,
                IndexedDBTxnMode::Readwrite,
                vec![
                    // Two auto-increment puts: keys 1.0 and 2.0, generator 1 -> 3.
                    put_operation("books", None, vec![1], false),
                    put_operation("books", None, vec![2], false),
                    // Overwriting the auto-generated key 1.0.
                    put_operation(
                        "books",
                        Some(IndexedDBKeyType::Number(1.0)),
                        vec![10],
                        true,
                    ),
                    put_operation(
                        "books",
                        Some(IndexedDBKeyType::String("title".to_string())),
                        vec![20],
                        false,
                    ),
                    put_operation(
                        "books",
                        Some(IndexedDBKeyType::Array(vec![
                            IndexedDBKeyType::Number(1.0),
                            IndexedDBKeyType::String("x".to_string()),
                        ])),
                        vec![30],
                        false,
                    ),
                    put_operation(
                        "notes",
                        Some(IndexedDBKeyType::Number(5.0)),
                        vec![50],
                        false,
                    ),
                ],
            );
            assert_eq!(legacy.key_generator_current_number("books"), Some(3));
            assert_eq!(
                legacy.object_store_ids().unwrap(),
                vec![(1, "books".to_string()), (2, "notes".to_string())]
            );
        }

        // Wait for every legacy SQLite connection to close so the main file is final.
        wait_until_sqlite_wal_is_gone(&sqlite_path);
        let legacy_bytes_before = std::fs::read(&sqlite_path).expect("legacy sqlite should exist");
        assert!(!legacy_bytes_before.is_empty());

        // 2. Opening RedbEngine on the same directory migrates the legacy database.
        let engine = RedbEngine::new(
            directory.path().to_path_buf(),
            false,
            &description,
            ThreadPool::global(),
        )
        .expect("RedbEngine should migrate the legacy database");
        assert!(directory.path().join("indexeddb.redb").exists());
        assert!(!directory.path().join("indexeddb.redb.staging").exists());

        assert_eq!(engine.version().unwrap(), 7);
        assert_eq!(
            engine.object_store_ids().unwrap(),
            vec![(1, "books".to_string()), (2, "notes".to_string())]
        );
        assert_eq!(
            engine.key_path("books"),
            Some(KeyPath::String("id".to_string()))
        );
        assert_eq!(engine.key_path("notes"), None);
        assert_eq!(engine.key_generator_current_number("books"), Some(3));
        assert_eq!(engine.key_generator_current_number("notes"), None);
        let indexes = engine.indexes("books").unwrap();
        assert_eq!(indexes.len(), 2);
        assert_eq!(indexes[0].name, "by_title");
        assert!(indexes[0].unique);
        assert!(!indexes[0].multi_entry);
        assert_eq!(indexes[0].key_path, KeyPath::String("title".to_string()));
        assert_eq!(indexes[1].name, "by_tags");
        assert!(!indexes[1].unique);
        assert!(indexes[1].multi_entry);
        assert_eq!(
            indexes[1].key_path,
            KeyPath::Sequence(vec!["tags".to_string()])
        );

        // Every record (all key types, in bytewise order) was copied.
        let (books_keys_sender, books_keys_receiver) = std::sync::mpsc::channel();
        let (books_items_sender, books_items_receiver) = std::sync::mpsc::channel();
        let (notes_count_sender, notes_count_receiver) = std::sync::mpsc::channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readonly,
            vec![
                KvsOperation {
                    store_name: "books".to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                        callback: result_callback(books_keys_sender),
                        key_range: IndexedDBKeyRange::default(),
                        count: None,
                    }),
                },
                KvsOperation {
                    store_name: "books".to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                        callback: result_callback(books_items_sender),
                        key_range: IndexedDBKeyRange::default(),
                        count: None,
                    }),
                },
                KvsOperation {
                    store_name: "notes".to_string(),
                    operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                        callback: result_callback(notes_count_sender),
                        key_range: IndexedDBKeyRange::default(),
                    }),
                },
            ],
        );
        let books_keys: BackendResult<Vec<IndexedDBKeyType>> = books_keys_receiver.recv().unwrap();
        assert_eq!(
            books_keys.unwrap(),
            vec![
                IndexedDBKeyType::Number(1.0),
                IndexedDBKeyType::Number(2.0),
                IndexedDBKeyType::String("title".to_string()),
                IndexedDBKeyType::Array(vec![
                    IndexedDBKeyType::Number(1.0),
                    IndexedDBKeyType::String("x".to_string()),
                ]),
            ]
        );
        let books_items: BackendResult<Vec<Vec<u8>>> = books_items_receiver.recv().unwrap();
        assert_eq!(
            books_items.unwrap(),
            vec![vec![10], vec![2], vec![20], vec![30]]
        );
        let notes_count: BackendResult<u64> = notes_count_receiver.recv().unwrap();
        assert_eq!(notes_count.unwrap(), 1);

        // Writes keep working on the migrated database and the key generator continues.
        let put = get_channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readwrite,
            vec![KvsOperation {
                store_name: "books".to_string(),
                operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                    callback: get_callback(put.0),
                    key: None,
                    value: vec![40],
                    should_overwrite: false,
                    key_generator_current_number: None,
                }),
            }],
        );
        assert_eq!(
            put.1.recv().unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(3.0))
        );
        assert_eq!(engine.key_generator_current_number("books"), Some(4));
        drop(engine);

        // 3. The legacy SQLite file is still there, byte-for-byte untouched and readable.
        assert!(sqlite_path.exists());
        assert_eq!(std::fs::read(&sqlite_path).unwrap(), legacy_bytes_before);
        {
            let legacy_again = SqliteEngine::new(
                directory.path().to_path_buf(),
                false,
                &description,
                ThreadPool::global(),
            )
            .expect("legacy SQLite database should still open");
            assert_eq!(legacy_again.version().unwrap(), 7);
            assert_eq!(
                legacy_again.object_store_ids().unwrap(),
                vec![(1, "books".to_string()), (2, "notes".to_string())]
            );
            assert_eq!(legacy_again.key_generator_current_number("books"), Some(3));
        }

        // 4. Reopening reads indexeddb.redb directly (no second migration).
        let engine = RedbEngine::new(
            directory.path().to_path_buf(),
            false,
            &description,
            ThreadPool::global(),
        )
        .unwrap();
        assert_eq!(engine.version().unwrap(), 7);
        assert_eq!(engine.key_generator_current_number("books"), Some(4));
        let (count_sender, count_receiver) = std::sync::mpsc::channel();
        run_transaction(
            &engine,
            IndexedDBTxnMode::Readonly,
            vec![KvsOperation {
                store_name: "books".to_string(),
                operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                    callback: result_callback(count_sender),
                    key_range: IndexedDBKeyRange::default(),
                }),
            }],
        );
        let count: BackendResult<u64> = count_receiver.recv().unwrap();
        assert_eq!(count.unwrap(), 5);
    }

    #[cfg(feature = "legacy-sqlite-migration")]
    #[test]
    fn test_failed_migration_does_not_publish_an_empty_database() {
        let directory = tempfile::tempdir().expect("Failed to create temp dir");
        let description = description();
        let sqlite_path = directory.path().join("indexeddb.sqlite");

        // Legacy database with one store, one index and one record.
        {
            let legacy = SqliteEngine::new(
                directory.path().to_path_buf(),
                true,
                &description,
                ThreadPool::global(),
            )
            .expect("Failed to create legacy SQLite engine");
            legacy
                .create_store("books", Some(KeyPath::String("id".to_string())), false)
                .unwrap();
            legacy
                .create_index(
                    "books",
                    "by_title".to_string(),
                    KeyPath::String("title".to_string()),
                    false,
                    false,
                )
                .unwrap();
            run_transaction(
                &legacy,
                IndexedDBTxnMode::Readwrite,
                vec![put_operation(
                    "books",
                    Some(IndexedDBKeyType::Number(1.0)),
                    vec![1],
                    false,
                )],
            );
        }
        wait_until_sqlite_wal_is_gone(&sqlite_path);

        // Corrupt the stored index key path so the migration cannot decode it.
        {
            let connection = rusqlite::Connection::open(&sqlite_path).unwrap();
            connection
                .execute("UPDATE object_store_index SET key_path = X'FF'", [])
                .unwrap();
        }
        wait_until_sqlite_wal_is_gone(&sqlite_path);

        // The migration fails explicitly and nothing is published as indexeddb.redb, so the
        // legacy database stays authoritative and the next open retries the migration instead
        // of opening an empty database over existing data.
        let result = RedbEngine::new(
            directory.path().to_path_buf(),
            false,
            &description,
            ThreadPool::global(),
        );
        assert!(result.is_err());
        assert!(!directory.path().join("indexeddb.redb").exists());
        assert!(!directory.path().join("indexeddb.redb.staging").exists());
        assert!(sqlite_path.exists());

        // The legacy database is still readable and still holds its data.
        let connection = rusqlite::Connection::open(&sqlite_path).unwrap();
        let store_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM object_store", [], |row| row.get(0))
            .unwrap();
        assert_eq!(store_count, 1);
        let record_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM object_data", [], |row| row.get(0))
            .unwrap();
        assert_eq!(record_count, 1);
    }

    #[test]
    fn test_commit_failure_error_mapping_and_buffered_schema_callback() {
        use super::{backend_error_from_engine_error, buffered_schema_callback};

        // A full disk is reported as QuotaExceeded, other commit errors as DbErr.
        let disk_full = RedbEngineError::Commit(redb::CommitError::Storage(
            redb::StorageError::Io(std::io::Error::from_raw_os_error(libc::ENOSPC)),
        ));
        assert_eq!(
            backend_error_from_engine_error(&disk_full),
            BackendError::QuotaExceeded
        );
        let other = RedbEngineError::Commit(redb::CommitError::TransactionPoisoned);
        assert!(matches!(
            backend_error_from_engine_error(&other),
            BackendError::DbErr(_)
        ));

        // Schema callbacks stay silent until the commit outcome is known: on commit success a
        // successful schema operation sends nothing, while a commit failure is delivered.
        let (sender, receiver) = std::sync::mpsc::channel();
        let callback = result_callback(sender);
        let notification = buffered_schema_callback(callback.clone(), Ok(()));
        assert!(receiver.try_recv().is_err());
        notification.dispatch(Ok(()));
        assert!(receiver.try_recv().is_err());

        let notification = buffered_schema_callback(callback.clone(), Ok(()));
        notification.dispatch(Err(BackendError::QuotaExceeded));
        let error: BackendError = receiver.recv().unwrap();
        assert_eq!(error, BackendError::QuotaExceeded);

        let notification = buffered_schema_callback(callback, Err(RedbEngineError::NotFound));
        notification.dispatch(Ok(()));
        let error: BackendError = receiver.recv().unwrap();
        assert!(matches!(error, BackendError::DbErr(_)));
    }
}
