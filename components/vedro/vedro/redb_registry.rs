/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The client storage registry, persisted in a redb database.
//!
//! Every table of the SQLite registry is a redb table keyed by the row id, and every unique
//! constraint or lookup of the SQLite schema is a secondary redb table. The secondary tables are
//! updated in the same write transaction as the row they index, which keeps the ids, the creation
//! order, the uniqueness rules and the cascading deletes of the SQLite implementation.
//!
//! On startup, if `reg.redb` does not exist and a legacy `reg.sqlite` registry is present, the
//! legacy registry is copied into `reg.redb` in a single transaction. The legacy database is
//! opened read-only and is never modified or removed.

use std::fs;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use redb::{
    Builder, CompactionMode, Database, DatabaseError, ReadTransaction, ReadableDatabase,
    ReadableTable, Table, TableDefinition, TransactionError, WriteTransaction,
};
#[cfg(feature = "legacy-sqlite-migration")]
use rusqlite::types::ValueRef;
#[cfg(feature = "legacy-sqlite-migration")]
use rusqlite::{Connection, OpenFlags};
use uuid::Uuid;
use vedro_types::{BucketMode, StorageIdentifier, StorageType};

use crate::registry::{directory_size, RegistryEngine, Shed, STORAGE_SHELF_QUOTA_BYTES};
use crate::ClientStorageError;

/// Cap redb's in-memory page cache instead of inheriting the 1 GiB default.
/// The registry holds only small metadata rows (sheds, shelves, buckets, bottles, databases).
const REDB_CACHE_SIZE: usize = 2 * 1024 * 1024;

#[inline]
fn redb_builder() -> Builder {
    let mut builder = Builder::new();
    builder.set_cache_size(REDB_CACHE_SIZE);
    builder
}

// Rows, keyed by the id the SQLite table assigned them:
//   sheds (id, storage_type, browsing_context)
//   shelves (id, shed_id, origin)
//   buckets (id, shelf_id, persisted, name, mode, expires)
//   bottles (id, bucket_id, identifier)
//   databases (id, bottle_id, name)
//   directories (database_id, path)
const SHEDS: TableDefinition<u64, (String, Option<String>)> = TableDefinition::new("sheds");
const SHELVES: TableDefinition<u64, (u64, String)> = TableDefinition::new("shelves");
const BUCKETS: TableDefinition<u64, (u64, bool, Option<String>, Option<String>, Option<String>)> =
    TableDefinition::new("buckets");
const BOTTLES: TableDefinition<u64, (u64, String)> = TableDefinition::new("bottles");
const DATABASES: TableDefinition<u64, (u64, String)> = TableDefinition::new("databases");
const DIRECTORIES: TableDefinition<u64, String> = TableDefinition::new("directories");

// Secondary tables for the unique constraints and lookups of the SQLite schema.
/// Rows with `browsing_context IS NULL`: storage_type -> shed id.
const SHEDS_BY_TYPE: TableDefinition<&str, u64> = TableDefinition::new("sheds_by_type");
/// Rows with `browsing_context IS NOT NULL`: browsing_context -> shed id.
const SHEDS_BY_CONTEXT: TableDefinition<&str, u64> = TableDefinition::new("sheds_by_context");
/// `UNIQUE (shed_id, origin)`: (shed_id, origin) -> shelf id.
const SHELVES_BY_IDENTITY: TableDefinition<(u64, &str), u64> =
    TableDefinition::new("shelves_by_identity");
/// `UNIQUE (shelf_id)`: shelf_id -> bucket id.
const BUCKETS_BY_SHELF: TableDefinition<u64, u64> = TableDefinition::new("buckets_by_shelf");
/// `UNIQUE (bucket_id, identifier)`: (bucket_id, identifier) -> bottle id.
const BOTTLES_BY_IDENTITY: TableDefinition<(u64, &str), u64> =
    TableDefinition::new("bottles_by_identity");
/// `UNIQUE (bottle_id, name)`: (bottle_id, name) -> database id.
const DATABASES_BY_NAME: TableDefinition<(u64, &str), u64> =
    TableDefinition::new("databases_by_name");
/// Databases of a bottle in creation order: (bottle_id, database_id) -> ().
const DATABASE_IDS_BY_BOTTLE: TableDefinition<(u64, u64), ()> =
    TableDefinition::new("databases_by_bottle");

/// Errors from [`RedbEngine`].
#[derive(Debug)]
pub enum RedbRegistryError {
    Database(DatabaseError),
    Transaction(TransactionError),
    Table(redb::TableError),
    Storage(redb::StorageError),
    Commit(redb::CommitError),
    Io(std::io::Error),
    #[cfg(feature = "legacy-sqlite-migration")]
    LegacySqlite(rusqlite::Error),
    /// A row the registry expected to find is missing.
    MissingRow(&'static str),
    /// A row id of the legacy SQLite registry cannot be used as a redb key.
    InvalidLegacyId(i64),
    /// A row id does not fit in the `i64` ids exposed by [`RegistryEngine`].
    IdOutOfRange(u64),
    /// A database directory path is not valid UTF-8.
    InvalidPath,
}

impl From<DatabaseError> for RedbRegistryError {
    #[cold]
    fn from(error: DatabaseError) -> Self {
        RedbRegistryError::Database(error)
    }
}

impl From<TransactionError> for RedbRegistryError {
    #[cold]
    fn from(error: TransactionError) -> Self {
        RedbRegistryError::Transaction(error)
    }
}

impl From<redb::TableError> for RedbRegistryError {
    #[cold]
    fn from(error: redb::TableError) -> Self {
        RedbRegistryError::Table(error)
    }
}

impl From<redb::StorageError> for RedbRegistryError {
    #[cold]
    fn from(error: redb::StorageError) -> Self {
        RedbRegistryError::Storage(error)
    }
}

impl From<redb::CommitError> for RedbRegistryError {
    #[cold]
    fn from(error: redb::CommitError) -> Self {
        RedbRegistryError::Commit(error)
    }
}

impl From<std::io::Error> for RedbRegistryError {
    #[cold]
    fn from(error: std::io::Error) -> Self {
        RedbRegistryError::Io(error)
    }
}

#[cfg(feature = "legacy-sqlite-migration")]
impl From<rusqlite::Error> for RedbRegistryError {
    #[cold]
    fn from(error: rusqlite::Error) -> Self {
        RedbRegistryError::LegacySqlite(error)
    }
}

// Lets `?` turn the redb errors of a registry operation into
// `ClientStorageError<RedbRegistryError>`, as it does for `rusqlite::Error` in `SqliteEngine`.
impl From<TransactionError> for ClientStorageError<RedbRegistryError> {
    #[cold]
    fn from(error: TransactionError) -> Self {
        ClientStorageError::Internal(RedbRegistryError::Transaction(error))
    }
}

impl From<redb::TableError> for ClientStorageError<RedbRegistryError> {
    #[cold]
    fn from(error: redb::TableError) -> Self {
        ClientStorageError::Internal(RedbRegistryError::Table(error))
    }
}

impl From<redb::StorageError> for ClientStorageError<RedbRegistryError> {
    #[cold]
    fn from(error: redb::StorageError) -> Self {
        ClientStorageError::Internal(RedbRegistryError::Storage(error))
    }
}

impl From<redb::CommitError> for ClientStorageError<RedbRegistryError> {
    #[cold]
    fn from(error: redb::CommitError) -> Self {
        ClientStorageError::Internal(RedbRegistryError::Commit(error))
    }
}

/// The client storage registry, persisted in a redb database.
pub struct RedbEngine {
    database: Database,
    base_dir: PathBuf,
}

impl RedbEngine {
    /// Opens the registry in `base_dir/reg.redb`, creating it if needed.
    ///
    /// If `reg.redb` does not exist yet and the legacy `reg.sqlite` registry is present, the
    /// legacy registry is migrated into `reg.redb` first. The legacy database is left untouched;
    /// if the migration fails, the error is returned and no `reg.redb` is left behind.
    pub fn new(base_dir: PathBuf) -> Result<Self, RedbRegistryError> {
        let redb_path = base_dir.join("reg.redb");
        let legacy_sqlite_path = base_dir.join("reg.sqlite");
        let redb_file_is_missing = match fs::metadata(&redb_path) {
            Ok(metadata) => metadata.len() == 0,
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        if redb_file_is_missing && legacy_sqlite_path.is_file() {
            migrate_legacy_sqlite(&legacy_sqlite_path, &redb_path, &base_dir)?;
        }

        let database = redb_builder().create(&redb_path)?;
        Self::init(&database)?;
        Ok(RedbEngine { database, base_dir })
    }

    /// Creates a registry whose redb database is kept in memory, for tests.
    ///
    /// Only the registry database is in memory. `create_database()` still creates directories
    /// under `base_dir/bottles`, so callers should pass a temporary directory.
    pub fn memory(base_dir: PathBuf) -> Result<Self, RedbRegistryError> {
        let database = redb_builder().create_with_backend(redb::backends::InMemoryBackend::new())?;
        Self::init(&database)?;
        Ok(RedbEngine { database, base_dir })
    }

    /// Creates the registry tables that do not exist yet.
    fn init(database: &Database) -> Result<(), RedbRegistryError> {
        // Fast path: every table already exists. Opening a missing table fails, while opening a
        // table whose stored type does not match fails as well and is reported by the write
        // transaction below.
        let read_txn = database.begin_read()?;
        let tables_exist = read_txn.open_table(SHEDS).is_ok() &&
            read_txn.open_table(SHELVES).is_ok() &&
            read_txn.open_table(BUCKETS).is_ok() &&
            read_txn.open_table(BOTTLES).is_ok() &&
            read_txn.open_table(DATABASES).is_ok() &&
            read_txn.open_table(DIRECTORIES).is_ok() &&
            read_txn.open_table(SHEDS_BY_TYPE).is_ok() &&
            read_txn.open_table(SHEDS_BY_CONTEXT).is_ok() &&
            read_txn.open_table(SHELVES_BY_IDENTITY).is_ok() &&
            read_txn.open_table(BUCKETS_BY_SHELF).is_ok() &&
            read_txn.open_table(BOTTLES_BY_IDENTITY).is_ok() &&
            read_txn.open_table(DATABASES_BY_NAME).is_ok() &&
            read_txn.open_table(DATABASE_IDS_BY_BOTTLE).is_ok();
        drop(read_txn);
        if tables_exist {
            return Ok(());
        }

        let write_txn = database.begin_write()?;
        {
            let _ = write_txn.open_table(SHEDS)?;
            let _ = write_txn.open_table(SHELVES)?;
            let _ = write_txn.open_table(BUCKETS)?;
            let _ = write_txn.open_table(BOTTLES)?;
            let _ = write_txn.open_table(DATABASES)?;
            let _ = write_txn.open_table(DIRECTORIES)?;
            let _ = write_txn.open_table(SHEDS_BY_TYPE)?;
            let _ = write_txn.open_table(SHEDS_BY_CONTEXT)?;
            let _ = write_txn.open_table(SHELVES_BY_IDENTITY)?;
            let _ = write_txn.open_table(BUCKETS_BY_SHELF)?;
            let _ = write_txn.open_table(BOTTLES_BY_IDENTITY)?;
            let _ = write_txn.open_table(DATABASES_BY_NAME)?;
            let _ = write_txn.open_table(DATABASE_IDS_BY_BOTTLE)?;
        }
        write_txn.commit()?;
        Ok(())
    }
}

/// Returns the id SQLite's `INTEGER PRIMARY KEY` would assign to a new row: one more than the
/// largest existing id, or 1 when the table is empty.
fn next_id<V: redb::Value + 'static>(
    table: &Table<'_, u64, V>,
) -> Result<u64, ClientStorageError<RedbRegistryError>> {
    let last = table.range(..)?.next_back().transpose()?;
    match last {
        Some((id, _)) => id.value().checked_add(1).ok_or_else(|| {
            ClientStorageError::Internal(RedbRegistryError::IdOutOfRange(u64::MAX))
        }),
        None => Ok(1),
    }
}

/// <https://storage.spec.whatwg.org/#registered-storage-endpoints>
///
/// The registered storage endpoints whose types contain `storage_type`.
#[inline]
fn registered_endpoints(storage_type: StorageType) -> &'static [StorageIdentifier] {
    match storage_type {
        StorageType::Local => &[
            StorageIdentifier::Caches,
            StorageIdentifier::IndexedDB,
            StorageIdentifier::LocalStorage,
            StorageIdentifier::ServiceWorkerRegistrations,
        ],
        StorageType::Session => &[StorageIdentifier::SessionStorage],
    }
}

/// <https://storage.spec.whatwg.org/#storage-shed>
fn ensure_storage_shed(
    shed: &Shed,
    tx: &WriteTransaction,
) -> Result<u64, ClientStorageError<RedbRegistryError>> {
    let storage_type = shed.storage_type();
    match shed {
        Shed::Session(browsing_context) => {
            let existing = {
                let index = tx.open_table(SHEDS_BY_CONTEXT)?;
                match index.get(browsing_context.as_str())? {
                    Some(id) => Some(id.value()),
                    None => None,
                }
            };
            let mut sheds = tx.open_table(SHEDS)?;
            if let Some(id) = existing {
                let shed = sheds.get(id)?.ok_or_else(|| {
                    ClientStorageError::Internal(RedbRegistryError::MissingRow("sheds"))
                })?;
                let (stored_type, stored_context) = shed.value();
                if stored_type == storage_type.as_str() &&
                    stored_context.as_deref() == Some(browsing_context.as_str())
                {
                    return Ok(id);
                }
                return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
                    "sheds",
                )));
            }
            let id = next_id(&sheds)?;
            let _ = sheds.insert(
                id,
                (
                    storage_type.as_str().to_owned(),
                    Some(browsing_context.clone()),
                ),
            )?;
            drop(sheds);
            let _ = tx
                .open_table(SHEDS_BY_CONTEXT)?
                .insert(browsing_context.as_str(), id)?;
            Ok(id)
        },
        Shed::Local => {
            let existing = {
                let index = tx.open_table(SHEDS_BY_TYPE)?;
                match index.get(storage_type.as_str())? {
                    Some(id) => Some(id.value()),
                    None => None,
                }
            };
            if let Some(id) = existing {
                return Ok(id);
            }
            let mut sheds = tx.open_table(SHEDS)?;
            let id = next_id(&sheds)?;
            let _ = sheds.insert(id, (storage_type.as_str().to_owned(), None::<String>))?;
            drop(sheds);
            let _ = tx
                .open_table(SHEDS_BY_TYPE)?
                .insert(storage_type.as_str(), id)?;
            Ok(id)
        },
    }
}

/// <https://storage.spec.whatwg.org/#create-a-storage-bucket>
///
/// Returns the id of the bucket, creating the bucket and its bottles if needed.
fn create_a_storage_bucket(
    shelf_id: u64,
    storage_type: StorageType,
    tx: &WriteTransaction,
) -> Result<u64, ClientStorageError<RedbRegistryError>> {
    // Step 1. Let bucket be null.
    // Step 2. If type is "local", then set bucket to a new local storage bucket.
    // Step 3. Otherwise:
    // Step 3.1. Assert: type is "session".
    // Step 3.2. Set bucket to a new session storage bucket.
    let existing_bucket = {
        let index = tx.open_table(BUCKETS_BY_SHELF)?;
        match index.get(shelf_id)? {
            Some(id) => Some(id.value()),
            None => None,
        }
    };
    let bucket_id = match existing_bucket {
        Some(bucket_id) => bucket_id,
        None => {
            let mode = match storage_type {
                StorageType::Local => {
                    let default_mode = BucketMode::default();
                    Some(default_mode.as_str().to_owned())
                },
                StorageType::Session => None,
            };
            let mut buckets = tx.open_table(BUCKETS)?;
            let id = next_id(&buckets)?;
            let value: (u64, bool, Option<String>, Option<String>, Option<String>) =
                (shelf_id, false, None, mode, None);
            let _ = buckets.insert(id, value)?;
            drop(buckets);
            let _ = tx.open_table(BUCKETS_BY_SHELF)?.insert(shelf_id, id)?;
            id
        },
    };

    // Step 4. For each endpoint of registered storage endpoints whose types contain type,
    // set bucket’s bottle map[endpoint’s identifier] to
    // a new storage bottle whose quota is endpoint’s quota.
    for identifier in registered_endpoints(storage_type) {
        let key = (bucket_id, identifier.as_str());
        let present = {
            let index = tx.open_table(BOTTLES_BY_IDENTITY)?;
            match index.get(key)? {
                Some(_) => true,
                None => false,
            }
        };
        if present {
            continue;
        }
        let mut bottles = tx.open_table(BOTTLES)?;
        let id = next_id(&bottles)?;
        let _ = bottles.insert(id, (bucket_id, identifier.as_str().to_owned()))?;
        drop(bottles);
        let _ = tx.open_table(BOTTLES_BY_IDENTITY)?.insert(key, id)?;
    }

    // Step 5. Return bucket.
    Ok(bucket_id)
}

/// <https://storage.spec.whatwg.org/#create-a-storage-shelf>
///
/// Returns the id of the shelf's default bucket.
fn create_a_storage_shelf(
    shed_id: u64,
    origin: &str,
    storage_type: StorageType,
    tx: &WriteTransaction,
) -> Result<u64, ClientStorageError<RedbRegistryError>> {
    // Step 1. Let shelf be a new storage shelf.
    let existing = {
        let index = tx.open_table(SHELVES_BY_IDENTITY)?;
        match index.get((shed_id, origin))? {
            Some(id) => Some(id.value()),
            None => None,
        }
    };
    let shelf_id = match existing {
        Some(shelf_id) => shelf_id,
        None => {
            let mut shelves = tx.open_table(SHELVES)?;
            let id = next_id(&shelves)?;
            let _ = shelves.insert(id, (shed_id, origin.to_owned()))?;
            drop(shelves);
            let _ = tx
                .open_table(SHELVES_BY_IDENTITY)?
                .insert((shed_id, origin), id)?;
            id
        },
    };

    // Step 2. Set shelf’s bucket map["default"] to the result of running create a storage bucket
    // with type.
    // Step 3. Return shelf.
    create_a_storage_bucket(shelf_id, storage_type, tx)
}

/// <https://storage.spec.whatwg.org/#obtain-a-local-storage-shelf>
///
/// Returns the id of the shelf's default bucket.
fn obtain_a_local_storage_shelf(
    origin: &str,
    tx: &WriteTransaction,
) -> Result<u64, ClientStorageError<RedbRegistryError>> {
    let shed_id = ensure_storage_shed(&Shed::Local, tx)?;
    create_a_storage_shelf(shed_id, origin, StorageType::Local, tx)
}

/// <https://storage.spec.whatwg.org/#bucket-mode>
///
/// A local storage bucket has a mode, which is "best-effort" or "persistent". It is initially
/// "best-effort".
fn bucket_mode(
    bucket_id: u64,
    tx: &WriteTransaction,
) -> Result<BucketMode, ClientStorageError<RedbRegistryError>> {
    let buckets = tx.open_table(BUCKETS)?;
    let Some(bucket) = buckets.get(bucket_id)? else {
        return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
            "buckets",
        )));
    };
    let mode = bucket.value().3;
    let Some(mode) = mode else {
        // Session buckets have a NULL mode; reading it as text fails in SQLite as well.
        return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
            "buckets.mode",
        )));
    };
    Ok(BucketMode::from_str(&mode).unwrap_or_default())
}

/// <https://storage.spec.whatwg.org/#dom-storagemanager-persist>
///
/// Set bucket’s mode to "persistent".
fn set_bucket_mode(
    bucket_id: u64,
    mode: BucketMode,
    tx: &WriteTransaction,
) -> Result<(), ClientStorageError<RedbRegistryError>> {
    let mut buckets = tx.open_table(BUCKETS)?;
    let Some(bucket) = buckets.get(bucket_id)? else {
        // Like SQLite's UPDATE, setting the mode of a missing bucket changes nothing and still
        // succeeds.
        return Ok(());
    };
    let (shelf_id, _persisted, name, _mode, expires) = bucket.value();
    drop(bucket);
    let persisted = matches!(mode, BucketMode::Persistent);
    let value: (u64, bool, Option<String>, Option<String>, Option<String>) =
        (shelf_id, persisted, name, Some(mode.as_str().to_owned()), expires);
    let _ = buckets.insert(bucket_id, value)?;
    Ok(())
}

/// Read-only lookup for an existing storage bottle id. Returns `Ok(None)` if any ancestor
/// (shed, shelf, bucket, or bottle) does not exist yet so the caller can fall back to the
/// creating write transaction without paying an exclusive lock + fsync on every hit.
fn lookup_bottle_id(
    read_txn: &ReadTransaction,
    shed: &Shed,
    storage_identifier: &StorageIdentifier,
    origin: &str,
) -> Result<Option<u64>, ClientStorageError<RedbRegistryError>> {
    let storage_type = shed.storage_type();
    let shed_id = match shed {
        Shed::Local => {
            let index = read_txn.open_table(SHEDS_BY_TYPE)?;
            let Some(id) = index.get(storage_type.as_str())? else {
                return Ok(None);
            };
            id.value()
        },
        Shed::Session(browsing_context) => {
            let index = read_txn.open_table(SHEDS_BY_CONTEXT)?;
            let Some(id) = index.get(browsing_context.as_str())? else {
                return Ok(None);
            };
            let id = id.value();
            let sheds = read_txn.open_table(SHEDS)?;
            let Some(shed_row) = sheds.get(id)? else {
                return Ok(None);
            };
            let (stored_type, stored_context) = shed_row.value();
            if stored_type != storage_type.as_str()
                || stored_context.as_deref() != Some(browsing_context.as_str())
            {
                return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
                    "sheds",
                )));
            }
            id
        },
    };
    let shelf_id = {
        let index = read_txn.open_table(SHELVES_BY_IDENTITY)?;
        let Some(id) = index.get((shed_id, origin))? else {
            return Ok(None);
        };
        id.value()
    };
    let bucket_id = {
        let index = read_txn.open_table(BUCKETS_BY_SHELF)?;
        let Some(id) = index.get(shelf_id)? else {
            return Ok(None);
        };
        id.value()
    };
    let bottles = read_txn.open_table(BOTTLES_BY_IDENTITY)?;
    Ok(bottles
        .get((bucket_id, storage_identifier.as_str()))?
        .map(|id| id.value()))
}

/// Read-only lookup for an existing local storage shelf's default bucket id.
fn lookup_local_bucket_id(read_txn: &ReadTransaction, origin: &str) -> Result<Option<u64>, String> {
    let sheds_by_type = read_txn
        .open_table(SHEDS_BY_TYPE)
        .map_err(|error| error.to_string())?;
    let Some(shed_id) = sheds_by_type
        .get(StorageType::Local.as_str())
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let shed_id = shed_id.value();

    let shelves_by_identity = read_txn
        .open_table(SHELVES_BY_IDENTITY)
        .map_err(|error| error.to_string())?;
    let Some(shelf_id) = shelves_by_identity
        .get((shed_id, origin))
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let shelf_id = shelf_id.value();

    let buckets_by_shelf = read_txn
        .open_table(BUCKETS_BY_SHELF)
        .map_err(|error| error.to_string())?;
    Ok(buckets_by_shelf
        .get(shelf_id)
        .map_err(|error| error.to_string())?
        .map(|id| id.value()))
}

/// Collects the database directory paths belonging to `bucket_id` inside a read transaction so
/// the transaction can be dropped before walking the filesystem.
fn collect_bucket_directories(
    bucket_id: u64,
    read_txn: &ReadTransaction,
) -> Result<Vec<String>, String> {
    let bottles_index = read_txn
        .open_table(BOTTLES_BY_IDENTITY)
        .map_err(|error| error.to_string())?;
    let databases_index = read_txn
        .open_table(DATABASE_IDS_BY_BOTTLE)
        .map_err(|error| error.to_string())?;
    let directories = read_txn
        .open_table(DIRECTORIES)
        .map_err(|error| error.to_string())?;

    // The keys of a bucket's bottles are `(bucket_id, identifier)`, which all sort between
    // `(bucket_id, "")` and `(bucket_id + 1, "")`.
    let bottle_bounds: (Bound<(u64, &str)>, Bound<(u64, &str)>) = (
        Bound::Included((bucket_id, "")),
        match bucket_id.checked_add(1) {
            Some(next_bucket_id) => Bound::Excluded((next_bucket_id, "")),
            None => Bound::Unbounded,
        },
    );
    let bottle_ids = bottles_index
        .range(bottle_bounds)
        .map_err(|error| error.to_string())?
        .map(|entry| {
            entry
                .map(|(_, bottle_id)| bottle_id.value())
                .map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<u64>, String>>()?;

    let mut paths = Vec::new();
    for bottle_id in bottle_ids {
        for entry in databases_index
            .range((bottle_id, 0u64)..=(bottle_id, u64::MAX))
            .map_err(|error| error.to_string())?
        {
            let (key, _) = entry.map_err(|error| error.to_string())?;
            let database_id = key.value().1;
            let Some(directory) = directories
                .get(database_id)
                .map_err(|error| error.to_string())?
            else {
                continue;
            };
            paths.push(directory.value());
        }
    }
    Ok(paths)
}

impl RegistryEngine for RedbEngine {
    type Error = RedbRegistryError;

    /// Create a database for the indexedDB endpoint.
    fn create_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(PathBuf, bool), ClientStorageError<Self::Error>> {
        let Ok(bottle_id) = u64::try_from(bottle_id) else {
            return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
                "bottles",
            )));
        };

        // Read-only fast path: reopening an existing database needs no write transaction.
        {
            let read_txn = self.database.begin_read()?;
            let index = read_txn.open_table(DATABASES_BY_NAME)?;
            if let Some(database_id) = index.get((bottle_id, name.as_str()))? {
                let database_id = database_id.value();
                let directories = read_txn.open_table(DIRECTORIES)?;
                let Some(directory) = directories.get(database_id)? else {
                    return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
                        "directories",
                    )));
                };
                return Ok((PathBuf::from(directory.value()), false));
            }
        }

        let tx = self.database.begin_write()?;

        let existing_database_id = {
            let index = tx.open_table(DATABASES_BY_NAME)?;
            match index.get((bottle_id, name.as_str()))? {
                Some(id) => Some(id.value()),
                None => None,
            }
        };
        if let Some(database_id) = existing_database_id {
            let directories = tx.open_table(DIRECTORIES)?;
            let Some(directory) = directories.get(database_id)? else {
                return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
                    "directories",
                )));
            };
            // If it exists, we don't need the transaction anymore.
            return Ok((PathBuf::from(directory.value()), false));
        }

        // The foreign key `bottle_id REFERENCES bottles(id)` rejects a database in a bottle that
        // does not exist.
        {
            let bottles = tx.open_table(BOTTLES)?;
            if bottles.get(bottle_id)?.is_none() {
                return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
                    "bottles",
                )));
            }
        }

        let database_id = {
            let mut databases = tx.open_table(DATABASES)?;
            let id = next_id(&databases)?;
            let _ = databases.insert(id, (bottle_id, name.clone()))?;
            id
        };
        {
            let mut index = tx.open_table(DATABASES_BY_NAME)?;
            let _ = index.insert((bottle_id, name.as_str()), database_id)?;
        }
        {
            let mut index = tx.open_table(DATABASE_IDS_BY_BOTTLE)?;
            let _ = index.insert((bottle_id, database_id), ())?;
        }

        let dir = Uuid::new_v4().to_string();
        let cluster = dir.chars().last().unwrap();
        let path = self
            .base_dir
            .join("bottles")
            .join(cluster.to_string())
            .join(&dir);
        let path_str = path
            .to_str()
            .ok_or(ClientStorageError::Internal(RedbRegistryError::InvalidPath))?
            .to_owned();

        {
            let mut directories = tx.open_table(DIRECTORIES)?;
            let _ = directories.insert(database_id, path_str)?;
        }

        tx.commit()?;

        std::fs::create_dir_all(&path).map_err(|_| ClientStorageError::DirectoryCreationFailed)?;

        Ok((path, true))
    }

    /// Delete a database for the indexedDB endpoint.
    fn delete_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(), ClientStorageError<Self::Error>> {
        let Ok(bottle_id) = u64::try_from(bottle_id) else {
            return Ok(());
        };
        let tx = self.database.begin_write()?;

        let database_id = {
            let index = tx.open_table(DATABASES_BY_NAME)?;
            match index.get((bottle_id, name.as_str()))? {
                Some(id) => id.value(),
                None => {
                    // Deleting a database that was never created succeeds: IndexedDB resolves
                    // `deleteDatabase()` with version 0 in that case.
                    return Ok(());
                },
            }
        };

        let path = {
            let directories = tx.open_table(DIRECTORIES)?;
            let Some(directory) = directories.get(database_id)? else {
                return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
                    "directories",
                )));
            };
            directory.value()
        };

        {
            let mut databases = tx.open_table(DATABASES)?;
            if databases.remove(database_id)?.is_none() {
                return Err(ClientStorageError::DatabaseDoesNotExist);
            }
        }
        // Note: the directory row is removed with the database, like the SQLite cascade.
        {
            let mut index = tx.open_table(DATABASES_BY_NAME)?;
            let _ = index.remove((bottle_id, name.as_str()))?;
        }
        {
            let mut index = tx.open_table(DATABASE_IDS_BY_BOTTLE)?;
            let _ = index.remove((bottle_id, database_id))?;
        }
        {
            let mut directories = tx.open_table(DIRECTORIES)?;
            let _ = directories.remove(database_id)?;
        }

        tx.commit()?;

        // Delete the directory on disk.
        // Note: on Windows this needs to be done outside of the transaction,
        // because the transaction holds a file lock.
        std::fs::remove_dir_all(&path).map_err(|_| ClientStorageError::DirectoryDeletionFailed)?;

        Ok(())
    }

    fn list_databases(
        &mut self,
        bottle_id: i64,
    ) -> Result<Vec<(String, PathBuf)>, ClientStorageError<Self::Error>> {
        let Ok(bottle_id) = u64::try_from(bottle_id) else {
            return Ok(Vec::new());
        };
        let read_txn = self.database.begin_read()?;
        let database_index = read_txn.open_table(DATABASE_IDS_BY_BOTTLE)?;
        let databases = read_txn.open_table(DATABASES)?;
        let directories = read_txn.open_table(DIRECTORIES)?;

        let mut result = Vec::new();
        for entry in database_index.range((bottle_id, 0u64)..=(bottle_id, u64::MAX))? {
            let (key, _) = entry?;
            let database_id = key.value().1;
            drop(key);
            let Some(database) = databases.get(database_id)? else {
                continue;
            };
            let name = database.value().1;
            drop(database);
            // Like the SQL JOIN with `directories`, a database without a directory is skipped.
            let Some(directory) = directories.get(database_id)? else {
                continue;
            };
            result.push((name, PathBuf::from(directory.value())));
        }
        Ok(result)
    }

    /// <https://storage.spec.whatwg.org/#obtain-a-storage-bottle-map>
    fn obtain_a_storage_bottle_map(
        &mut self,
        shed: Shed,
        storage_identifier: StorageIdentifier,
        origin: &str,
    ) -> Result<i64, ClientStorageError<Self::Error>> {
        // Read-only fast path: avoid an exclusive write lock + fsync when the bottle already exists.
        {
            let read_txn = self.database.begin_read()?;
            if let Some(bottle_id) =
                lookup_bottle_id(&read_txn, &shed, &storage_identifier, origin)?
            {
                return i64::try_from(bottle_id).map_err(|_| {
                    ClientStorageError::Internal(RedbRegistryError::IdOutOfRange(bottle_id))
                });
            }
        }

        let tx = self.database.begin_write()?;

        // Steps 1-3 (selecting the shed) are done by the caller.
        let storage_type = shed.storage_type();
        let shed_id = ensure_storage_shed(&shed, &tx)?;

        // Step 4. Let shelf be the result of running obtain a storage shelf, with shed,
        // environment, and type.
        // Step 5. If shelf is failure, then return failure.
        let bucket_id = create_a_storage_shelf(shed_id, origin, storage_type, &tx)?;

        // Step 6. Let bucket be shelf’s bucket map["default"].
        // Step 7. Let bottle be bucket’s bottle map[identifier].
        let bottle_id = {
            let index = tx.open_table(BOTTLES_BY_IDENTITY)?;
            match index.get((bucket_id, storage_identifier.as_str()))? {
                Some(id) => id.value(),
                None => {
                    return Err(ClientStorageError::Internal(RedbRegistryError::MissingRow(
                        "bottles",
                    )));
                },
            }
        };

        tx.commit()?;

        // Note: Steps 8-10 (creating and returning the storage proxy map) are done by the
        // caller, which owns the IPC handle that the proxy map needs.
        i64::try_from(bottle_id)
            .map_err(|_| ClientStorageError::Internal(RedbRegistryError::IdOutOfRange(bottle_id)))
    }

    fn persisted(&mut self, origin: &str) -> Result<bool, String> {
        // <https://storage.spec.whatwg.org/#dom-storagemanager-persisted>
        // A newly created bucket starts in "best-effort" mode and is rolled back, so querying
        // persistence never needs a write transaction or fsync.
        let read_txn = self
            .database
            .begin_read()
            .map_err(|error| error.to_string())?;
        let Some(bucket_id) = lookup_local_bucket_id(&read_txn, origin)? else {
            return Ok(false);
        };
        let buckets = read_txn
            .open_table(BUCKETS)
            .map_err(|error| error.to_string())?;
        let Some(bucket) = buckets.get(bucket_id).map_err(|error| error.to_string())? else {
            return Ok(false);
        };
        let mode_is_persistent = bucket.value().3.is_some_and(|mode| {
            BucketMode::from_str(&mode).unwrap_or_default() == BucketMode::Persistent
        });
        Ok(mode_is_persistent)
    }

    fn persist(&mut self, origin: &str, permission_granted: bool) -> Result<bool, String> {
        let tx = self
            .database
            .begin_write()
            .map_err(|error| error.to_string())?;

        // <https://storage.spec.whatwg.org/#dom-storagemanager-persist>
        // Let shelf be the result of running obtain a local storage shelf with this’s relevant
        // settings object.
        let bucket_id =
            obtain_a_local_storage_shelf(origin, &tx).map_err(|error| error.to_string())?;

        // Let bucket be shelf’s bucket map["default"].
        // Let persisted be true if bucket’s mode is "persistent"; otherwise false.
        // It will be false when there’s an internal error.
        let mut persisted =
            bucket_mode(bucket_id, &tx).is_ok_and(|mode| mode == BucketMode::Persistent);

        // If persisted is false and permission is "granted", then:
        // Set bucket’s mode to "persistent".
        // If there was no internal error, then set persisted to true.
        if !persisted && permission_granted {
            persisted = set_bucket_mode(bucket_id, BucketMode::Persistent, &tx).is_ok();
        }

        if tx.commit().is_err() {
            persisted = false;
        }

        Ok(persisted)
    }

    fn estimate(&mut self, origin: &str) -> Result<(u64, u64), String> {
        // <https://storage.spec.whatwg.org/#dom-storagemanager-estimate>
        // Read directory paths inside a read transaction and release the transaction before
        // traversing the filesystem (no write lock and no fsync).
        let paths = {
            let read_txn = self
                .database
                .begin_read()
                .map_err(|error| error.to_string())?;
            let Some(bucket_id) = lookup_local_bucket_id(&read_txn, origin)? else {
                return Ok((0, STORAGE_SHELF_QUOTA_BYTES));
            };
            collect_bucket_directories(bucket_id, &read_txn)?
        };

        let mut usage = 0_u64;
        for path in paths {
            usage += directory_size(Path::new(&path))?;
        }

        Ok((usage, STORAGE_SHELF_QUOTA_BYTES))
    }

    fn trim_memory(&mut self) {
        let _ = self.database.compact(CompactionMode::Balanced);
    }

    fn memory_usage_bytes(&self) -> usize {
        self.database.cache_stats().used_bytes()
    }
}

/// Reads a legacy column that may hold any SQLite type as text.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn legacy_optional_text(value: ValueRef<'_>) -> Option<String> {
    match value {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(value.to_string()),
        ValueRef::Real(value) => Some(value.to_string()),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        },
    }
}

/// Reads a legacy BOOLEAN column, which SQLite may store as any type.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn legacy_boolean(value: ValueRef<'_>) -> bool {
    match value {
        ValueRef::Null => false,
        ValueRef::Integer(value) => value != 0,
        ValueRef::Real(value) => value != 0.0,
        ValueRef::Text(bytes) => !bytes.is_empty() && bytes != b"0".as_slice(),
        ValueRef::Blob(bytes) => !bytes.is_empty(),
    }
}

/// Converts a legacy row id into a redb key.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn legacy_id(id: i64) -> Result<u64, RedbRegistryError> {
    u64::try_from(id).map_err(|_| RedbRegistryError::InvalidLegacyId(id))
}

#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn table_exists(connection: &Connection, table: &str) -> Result<bool, rusqlite::Error> {
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1;",
        [table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// How long the legacy registry reads wait for a writer that still has the database open (for
/// example an older instance of the application).
#[cfg(feature = "legacy-sqlite-migration")]
const LEGACY_SQLITE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Reads the legacy registry through a SQLite connection opened with `flags` and copies its rows
/// into a new redb database at `redb_path`, preserving every id.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn read_legacy_registry(
    sqlite_path: &Path,
    redb_path: &Path,
    flags: OpenFlags,
) -> Result<(), RedbRegistryError> {
    let connection =
        Connection::open_with_flags(sqlite_path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    connection.busy_timeout(LEGACY_SQLITE_BUSY_TIMEOUT)?;
    // The legacy registry is only read: `query_only` makes SQLite reject any write statement
    // through this connection.
    connection.execute_batch("PRAGMA query_only = ON;")?;
    copy_legacy_registry(&connection, redb_path)
}

/// Migrates the legacy SQLite registry into a new redb database at `redb_path`, preserving every
/// id.
///
/// The copy is written to a temporary file that is renamed to `redb_path` only after its
/// transaction committed, so `redb_path` either holds the whole legacy registry or does not
/// exist. The legacy database is never deleted and no registry rows are ever written to it; the
/// read-write connection used as a fallback only lets SQLite roll back a hot journal or replay a
/// WAL file so the committed rows can be read.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn migrate_legacy_sqlite(
    sqlite_path: &Path,
    redb_path: &Path,
    base_dir: &Path,
) -> Result<(), RedbRegistryError> {
    let temp_path = base_dir.join("reg.redb.migrating");
    if temp_path.exists() {
        let _ = fs::remove_file(&temp_path);
    }

    // A leftover WAL database may refuse a read-only connection, or fail on its first read
    // because SQLite needs write access to its shared-memory file. The legacy registry is only
    // ever queried with SELECT statements, so when reading through a read-only connection fails,
    // a read-write connection is used solely to read.
    let result = read_legacy_registry(sqlite_path, &temp_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .or_else(|_| {
            let _ = fs::remove_file(&temp_path);
            read_legacy_registry(sqlite_path, &temp_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        })
        .and_then(|()| fs::rename(&temp_path, redb_path).map_err(RedbRegistryError::Io));

    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(not(feature = "legacy-sqlite-migration"))]
#[cold]
fn migrate_legacy_sqlite(
    sqlite_path: &Path,
    redb_path: &Path,
    _base_dir: &Path,
) -> Result<(), RedbRegistryError> {
    log::warn!(
        "Legacy SQLite storage registry {} found without {}, but the `legacy-sqlite-migration` \
         feature is disabled; starting a fresh redb registry and leaving the legacy file \
         untouched.",
        sqlite_path.display(),
        redb_path.display(),
    );
    Ok(())
}

/// Copies every table of the legacy SQLite registry into a new redb database at `redb_path`,
/// preserving the row ids. Tables missing from the legacy database are left empty.
#[cfg(feature = "legacy-sqlite-migration")]
#[cold]
fn copy_legacy_registry(
    connection: &Connection,
    redb_path: &Path,
) -> Result<(), RedbRegistryError> {
    let database = redb_builder().create(redb_path)?;
    let tx = database.begin_write()?;

    if table_exists(connection, "sheds")? {
        let mut sheds = tx.open_table(SHEDS)?;
        let mut sheds_by_type = tx.open_table(SHEDS_BY_TYPE)?;
        let mut sheds_by_context = tx.open_table(SHEDS_BY_CONTEXT)?;
        let mut statement = connection
            .prepare("SELECT id, storage_type, browsing_context FROM sheds ORDER BY id;")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                legacy_optional_text(row.get_ref(2)?),
            ))
        })?;
        for row in rows {
            let (id, storage_type, browsing_context) = row?;
            let id = legacy_id(id)?;
            let _ = sheds.insert(id, (storage_type.clone(), browsing_context.clone()))?;
            if let Some(context) = browsing_context {
                let present = {
                    let index = sheds_by_context.get(context.as_str())?;
                    index.is_some()
                };
                if !present {
                    let _ = sheds_by_context.insert(context.as_str(), id)?;
                }
            } else {
                let present = {
                    let index = sheds_by_type.get(storage_type.as_str())?;
                    index.is_some()
                };
                if !present {
                    let _ = sheds_by_type.insert(storage_type.as_str(), id)?;
                }
            }
        }
    }

    if table_exists(connection, "shelves")? {
        let mut shelves = tx.open_table(SHELVES)?;
        let mut shelves_by_identity = tx.open_table(SHELVES_BY_IDENTITY)?;
        let mut statement =
            connection.prepare("SELECT id, shed_id, origin FROM shelves ORDER BY id;")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, shed_id, origin) = row?;
            let id = legacy_id(id)?;
            let shed_id = legacy_id(shed_id)?;
            let _ = shelves.insert(id, (shed_id, origin.clone()))?;
            let present = {
                let index = shelves_by_identity.get((shed_id, origin.as_str()))?;
                index.is_some()
            };
            if !present {
                let _ = shelves_by_identity.insert((shed_id, origin.as_str()), id)?;
            }
        }
    }

    if table_exists(connection, "buckets")? {
        let mut buckets = tx.open_table(BUCKETS)?;
        let mut buckets_by_shelf = tx.open_table(BUCKETS_BY_SHELF)?;
        let mut statement = connection.prepare(
            "SELECT id, shelf_id, persisted, name, mode, expires FROM buckets ORDER BY id;",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                legacy_boolean(row.get_ref(2)?),
                legacy_optional_text(row.get_ref(3)?),
                legacy_optional_text(row.get_ref(4)?),
                legacy_optional_text(row.get_ref(5)?),
            ))
        })?;
        for row in rows {
            let (id, shelf_id, persisted, name, mode, expires) = row?;
            let id = legacy_id(id)?;
            let shelf_id = legacy_id(shelf_id)?;
            let value: (u64, bool, Option<String>, Option<String>, Option<String>) =
                (shelf_id, persisted, name, mode, expires);
            let _ = buckets.insert(id, value)?;
            let present = {
                let index = buckets_by_shelf.get(shelf_id)?;
                index.is_some()
            };
            if !present {
                let _ = buckets_by_shelf.insert(shelf_id, id)?;
            }
        }
    }

    if table_exists(connection, "bottles")? {
        let mut bottles = tx.open_table(BOTTLES)?;
        let mut bottles_by_identity = tx.open_table(BOTTLES_BY_IDENTITY)?;
        let mut statement =
            connection.prepare("SELECT id, bucket_id, identifier FROM bottles ORDER BY id;")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, bucket_id, identifier) = row?;
            let id = legacy_id(id)?;
            let bucket_id = legacy_id(bucket_id)?;
            let _ = bottles.insert(id, (bucket_id, identifier.clone()))?;
            let present = {
                let index = bottles_by_identity.get((bucket_id, identifier.as_str()))?;
                index.is_some()
            };
            if !present {
                let _ = bottles_by_identity.insert((bucket_id, identifier.as_str()), id)?;
            }
        }
    }

    if table_exists(connection, "databases")? {
        let mut databases = tx.open_table(DATABASES)?;
        let mut databases_by_name = tx.open_table(DATABASES_BY_NAME)?;
        let mut database_ids_by_bottle = tx.open_table(DATABASE_IDS_BY_BOTTLE)?;
        let mut statement =
            connection.prepare("SELECT id, bottle_id, name FROM databases ORDER BY id;")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, bottle_id, name) = row?;
            let id = legacy_id(id)?;
            let bottle_id = legacy_id(bottle_id)?;
            let _ = databases.insert(id, (bottle_id, name.clone()))?;
            let present_by_name = {
                let index = databases_by_name.get((bottle_id, name.as_str()))?;
                index.is_some()
            };
            if !present_by_name {
                let _ = databases_by_name.insert((bottle_id, name.as_str()), id)?;
            }
            let present_in_bottle = {
                let index = database_ids_by_bottle.get((bottle_id, id))?;
                index.is_some()
            };
            if !present_in_bottle {
                let _ = database_ids_by_bottle.insert((bottle_id, id), ())?;
            }
        }
    }

    if table_exists(connection, "directories")? {
        let mut directories = tx.open_table(DIRECTORIES)?;
        let mut statement =
            connection.prepare("SELECT id, database_id, path FROM directories ORDER BY id;")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, database_id, path) = row?;
            let _id = legacy_id(id)?;
            let database_id = legacy_id(database_id)?;
            let _ = directories.insert(database_id, path)?;
        }
    }

    tx.commit()?;
    Ok(())
}
