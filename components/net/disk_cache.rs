/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "legacy-sqlite-migration")]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "legacy-sqlite-migration")]
use log::info;
use log::{error, warn};
use malloc_size_of_derive::MallocSizeOf;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use servo_config::pref;
use servo_url::ServoUrl;
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock};

use crate::http_cache::{CacheEntry, CacheKey, CachedResource};

/// Name of the redb file that replaces the legacy SQLite cache inside the cache directory.
const REDB_CACHE_FILE: &str = "cache.redb";
/// Staging file used while a new redb cache is built. It is renamed to `cache.redb` only after
/// the legacy rows (if any) have been migrated and committed, so a failed or interrupted
/// migration never leaves an empty final database that would hide the legacy cache.
const REDB_MIGRATING_FILE: &str = "cache.redb.migrating";
/// Name of the legacy SQLite file. It is only read during migration and is never removed.
const LEGACY_SQLITE_CACHE_FILE: &str = "cache.sqlite3";
/// Short busy timeout for reading the legacy SQLite cache. The default from rusqlite is 5s, way
/// too long for a disposable cache: if the legacy file is locked, fail fast and retry on the next
/// start instead of blocking start-up.
#[cfg(feature = "legacy-sqlite-migration")]
const LEGACY_SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(250);
/// Table mapping the cache key (URL string) to the postcard-serialized cached resources.
const DISK_CACHE_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("disk_cache");
/// Table mapping the cache key (URL string) to
/// `(insertion_timestamp, insertion_sequence, size)`, mirroring the columns of the legacy
/// SQLite table. The insertion sequence only breaks ties between entries inserted in the
/// same second, so FIFO eviction order is deterministic across restarts.
const DISK_CACHE_METADATA_TABLE: TableDefinition<&str, (u64, u64, u64)> =
    TableDefinition::new("disk_cache_metadata");

#[derive(MallocSizeOf)]
pub(crate) struct DiskCacheMetadata {
    key: CacheKey,
    /// The size of the serialization or the exact size from the cache metadata.
    size: usize,
}

/// The inner part of a `DiskCache`. This data structure stores the state of the cache, so if other
/// instances share the same underlying redb database, care must be taken to ensure consistency.
#[derive(MallocSizeOf)]
struct DiskCacheInner {
    entries: VecDeque<DiskCacheMetadata>,
    size: usize,
    /// Sequence number assigned to the next entry stored in the cache. It is persisted in the
    /// metadata table for every entry so FIFO order can be rebuilt after a restart.
    next_sequence: u64,
    #[ignore_malloc_size_of = "redb database is not tracked by MallocSizeOf"]
    db: Arc<Database>,
}

#[derive(MallocSizeOf)]
/// A struct representing the disk cache.
pub struct DiskCache {
    path: PathBuf,
    max_size: usize,
    // the non constant data.
    inner: TokioMutex<DiskCacheInner>,
}

/// A row read from the legacy SQLite cache before being written to redb.
#[cfg(feature = "legacy-sqlite-migration")]
struct LegacyCacheRow {
    key: String,
    data: Vec<u8>,
    size: u64,
    insertion_timestamp: u64,
}

/// Creates the redb tables used by the disk cache if they do not exist yet.
fn ensure_tables(database: &Database) -> Result<(), redb::Error> {
    let write_txn = database.begin_write()?;
    {
        write_txn.open_table(DISK_CACHE_TABLE)?;
        write_txn.open_table(DISK_CACHE_METADATA_TABLE)?;
    }
    write_txn.commit()?;
    Ok(())
}

/// Opens a legacy SQLite connection with a short busy timeout and only read operations.
#[cfg(feature = "legacy-sqlite-migration")]
fn open_legacy_connection(
    path: &Path,
    flags: rusqlite::OpenFlags,
) -> rusqlite::Result<rusqlite::Connection> {
    let connection = rusqlite::Connection::open_with_flags(path, flags)?;
    let _ = connection.busy_timeout(LEGACY_SQLITE_BUSY_TIMEOUT);
    Ok(connection)
}

/// Reads every row of the legacy SQLite cache, ordered oldest first.
#[cfg(feature = "legacy-sqlite-migration")]
fn query_legacy_sqlite_rows(
    connection: &rusqlite::Connection,
) -> rusqlite::Result<Vec<LegacyCacheRow>> {
    let mut statement = connection.prepare(
        "SELECT key, data, size, insertion_timestamp FROM disk_cache
         ORDER BY insertion_timestamp ASC, rowid ASC",
    )?;
    let rows = statement.query_map((), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;

    let mut entries = Vec::new();
    for row in rows {
        let (key, data, size, insertion_timestamp) = row?;
        let Ok(size) = u64::try_from(size) else {
            warn!("Ignoring legacy disk cache entry with negative size: {key}");
            continue;
        };
        let Ok(insertion_timestamp) = u64::try_from(insertion_timestamp) else {
            warn!("Ignoring legacy disk cache entry with negative timestamp: {key}");
            continue;
        };
        if ServoUrl::parse(&key).is_err() {
            warn!("Ignoring legacy disk cache entry with invalid URL key: {key}");
            continue;
        }
        entries.push(LegacyCacheRow {
            key,
            data,
            size,
            insertion_timestamp,
        });
    }
    Ok(entries)
}

/// Reads every row of the legacy SQLite cache. The legacy connection is opened read-only so the
/// file is left untouched; a read-write connection is only tried as a fallback when a leftover
/// WAL database cannot be read read-only, and even then this function only runs `SELECT`s.
#[cfg(feature = "legacy-sqlite-migration")]
fn read_legacy_sqlite_cache(path: &Path) -> Result<Vec<LegacyCacheRow>, String> {
    use rusqlite::OpenFlags;

    let read_only = open_legacy_connection(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|connection| query_legacy_sqlite_rows(&connection));
    match read_only {
        Ok(rows) => Ok(rows),
        Err(read_only_error) => {
            let read_write = open_legacy_connection(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .and_then(|connection| query_legacy_sqlite_rows(&connection));
            read_write.map_err(|error| {
                format!(
                    "could not read legacy SQLite cache read-only ({read_only_error}) or read-write ({error})"
                )
            })
        },
    }
}

/// Copies the legacy rows into redb in a single write transaction. On any error the transaction is
/// dropped (rolled back) and the caller discards the staging file without publishing it.
#[cfg(feature = "legacy-sqlite-migration")]
fn migrate_legacy_rows(database: &Database, rows: &[LegacyCacheRow]) -> Result<(), redb::Error> {
    let write_txn = database.begin_write()?;
    {
        let mut data_table = write_txn.open_table(DISK_CACHE_TABLE)?;
        let mut metadata_table = write_txn.open_table(DISK_CACHE_METADATA_TABLE)?;
        for (sequence, row) in rows.iter().enumerate() {
            let sequence = u64::try_from(sequence).unwrap_or(u64::MAX);
            data_table.insert(row.key.as_str(), row.data.as_slice())?;
            metadata_table.insert(
                row.key.as_str(),
                (row.insertion_timestamp, sequence, row.size),
            )?;
        }
    }
    write_txn.commit()?;
    Ok(())
}

/// Creates a new redb database in `path` (which must not exist yet), creates the disk cache
/// tables and, when `legacy_rows` is `Some`, copies those rows into it. The database is closed
/// before returning so the file can be atomically renamed into place. On error the caller removes
/// the staging file; nothing is ever published at `cache.redb`.
#[cfg(feature = "legacy-sqlite-migration")]
fn create_and_populate_redb(
    path: &Path,
    legacy_rows: Option<&[LegacyCacheRow]>,
) -> Result<(), redb::Error> {
    let database = Database::create(path)?;
    ensure_tables(&database)?;
    if let Some(legacy_rows) = legacy_rows {
        migrate_legacy_rows(&database, legacy_rows)?;
    }
    database.close()?;
    Ok(())
}

/// Creates a new redb database in `path` (which must not exist yet) and initializes the disk cache
/// tables. The database is closed before returning so the file can be atomically renamed into
/// place.
#[cfg(not(feature = "legacy-sqlite-migration"))]
fn create_and_populate_redb(path: &Path) -> Result<(), redb::Error> {
    let database = Database::create(path)?;
    ensure_tables(&database)?;
    database.close()?;
    Ok(())
}

/// Rebuilds the in-memory FIFO metadata from the redb metadata table.
fn load_entries_from_redb(
    database: &Database,
) -> Result<(VecDeque<DiskCacheMetadata>, usize, u64), redb::Error> {
    let read_txn = database.begin_read()?;
    let metadata_table = read_txn.open_table(DISK_CACHE_METADATA_TABLE)?;
    let mut records = Vec::new();
    for row in metadata_table.iter()? {
        let (key, value) = row?;
        let (insertion_timestamp, insertion_sequence, size) = value.value();
        records.push((
            insertion_timestamp,
            insertion_sequence,
            size,
            key.value().to_owned(),
        ));
    }
    records.sort_unstable_by_key(|record| (record.0, record.1));

    let mut entries = VecDeque::with_capacity(records.len());
    let mut total_size = 0usize;
    let mut next_sequence = 0u64;
    for (_, sequence, record_size, key) in records {
        next_sequence = next_sequence.max(sequence.saturating_add(1));
        let Ok(url) = ServoUrl::parse(&key) else {
            warn!("Ignoring disk cache entry with invalid URL key: {key}");
            continue;
        };
        let Ok(record_size) = usize::try_from(record_size) else {
            continue;
        };
        total_size = total_size.saturating_add(record_size);
        entries.push_back(DiskCacheMetadata {
            key: CacheKey::from_url(url),
            size: record_size,
        });
    }
    Ok((entries, total_size, next_sequence))
}

/// Queries the current disk cache size from the redb metadata table.
fn get_disk_cache_total_size(database: &Database) -> Option<usize> {
    let read_txn = match database.begin_read() {
        Ok(read_txn) => read_txn,
        Err(error) => {
            error!("Could not read disk cache size. Redb Error {error:?}");
            return None;
        },
    };
    let metadata_table = match read_txn.open_table(DISK_CACHE_METADATA_TABLE) {
        Ok(table) => table,
        Err(error) => {
            error!("Could not open disk cache metadata. Redb Error {error:?}");
            return None;
        },
    };
    let rows = match metadata_table.iter() {
        Ok(rows) => rows,
        Err(error) => {
            error!("Could not iterate disk cache metadata. Redb Error {error:?}");
            return None;
        },
    };

    let mut total_size = 0usize;
    for row in rows {
        match row {
            Ok((_, value)) => {
                let (_, _, size) = value.value();
                total_size = total_size.saturating_add(usize::try_from(size).unwrap_or(usize::MAX));
            },
            Err(error) => {
                error!("Could not read disk cache metadata. Redb Error {error:?}");
                return None;
            },
        }
    }
    Some(total_size)
}

impl DiskCache {
    /// Try to create a new [`DiskCache`], returning `None` if this fails. If a non-empty
    /// `cache.redb` already exists it is opened (and its tables ensured). Otherwise the new redb
    /// database is built in a staging file, migrating the legacy `cache.sqlite3` cache if it
    /// exists, and published atomically with a rename. The legacy SQLite file is only read and is
    /// never removed; if reading it fails, no `cache.redb` is published so the migration is
    /// retried on the next start.
    pub(crate) fn new(cache_directory: PathBuf) -> Option<Arc<DiskCache>> {
        let disk_cache_path = cache_directory.join(REDB_CACHE_FILE);
        let staging_path = cache_directory.join(REDB_MIGRATING_FILE);
        let legacy_sqlite_path = cache_directory.join(LEGACY_SQLITE_CACHE_FILE);
        let Ok(max_disk_cache_size) = pref!(network_http_disk_cache_size).try_into() else {
            return None;
        };

        let existing_cache_file_len = match std::fs::metadata(&disk_cache_path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => {
                error!("Could not inspect disk cache database {disk_cache_path:?}: {error}");
                return None;
            },
        };

        let database = if existing_cache_file_len > 0 {
            let Ok(database) = Database::create(&disk_cache_path) else {
                error!("Could not open disk cache database");
                return None;
            };
            if let Err(error) = ensure_tables(&database) {
                error!("Could not create disk cache tables. Redb Error {error:?}");
                return None;
            }
            database
        } else {
            // A 0-byte final file (e.g. left by a crash before the tables were committed) is not
            // a usable database; discard it before reading the legacy cache so a failed
            // migration leaves no misleading file behind.
            let _ = std::fs::remove_file(&disk_cache_path);

            // Read the legacy SQLite cache before creating anything at `cache.redb`. If reading
            // fails (locked/busy legacy file, missing table, corruption), return without
            // publishing a redb database so the next start retries the migration instead of
            // hiding the legacy cache behind an empty `cache.redb`.
            #[cfg(feature = "legacy-sqlite-migration")]
            let legacy_rows = if legacy_sqlite_path.exists() {
                match read_legacy_sqlite_cache(&legacy_sqlite_path) {
                    Ok(rows) => Some(rows),
                    Err(error) => {
                        error!(
                            "Could not read legacy SQLite disk cache {legacy_sqlite_path:?}; \
                             leaving the redb cache unpublished so migration is retried on the \
                             next start. Error {error}"
                        );
                        return None;
                    },
                }
            } else {
                None
            };

            #[cfg(feature = "legacy-sqlite-migration")]
            if let Some(legacy_rows) = &legacy_rows {
                info!(
                    "Migrating {} disk cache entries from legacy SQLite cache to redb",
                    legacy_rows.len()
                );
            }

            #[cfg(not(feature = "legacy-sqlite-migration"))]
            if legacy_sqlite_path.exists() {
                warn!(
                    "Legacy SQLite disk cache {legacy_sqlite_path:?} found without \
                     {disk_cache_path:?}, but the `legacy-sqlite-migration` feature is disabled; \
                     starting a fresh redb cache and leaving the legacy file untouched."
                );
            }

            // Build the new file in a staging path; any leftover from an interrupted migration
            // is discarded.
            match std::fs::remove_file(&staging_path) {
                Ok(()) => {},
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                Err(error) => {
                    error!(
                        "Could not remove stale disk cache staging file {staging_path:?}: {error}"
                    );
                    return None;
                },
            }
            #[cfg(feature = "legacy-sqlite-migration")]
            let create_result = create_and_populate_redb(&staging_path, legacy_rows.as_deref());
            #[cfg(not(feature = "legacy-sqlite-migration"))]
            let create_result = create_and_populate_redb(&staging_path);
            if let Err(error) = create_result {
                error!("Could not create disk cache redb database. Redb Error {error:?}");
                let _ = std::fs::remove_file(&staging_path);
                return None;
            }

            if let Err(error) = std::fs::rename(&staging_path, &disk_cache_path) {
                error!(
                    "Could not publish disk cache redb database {staging_path:?} -> \
                     {disk_cache_path:?}: {error}"
                );
                let _ = std::fs::remove_file(&staging_path);
                return None;
            }

            let Ok(database) = Database::create(&disk_cache_path) else {
                error!("Could not open disk cache database");
                return None;
            };
            database
        };
        let database = Arc::new(database);

        let (entries, size, next_sequence) = match load_entries_from_redb(&database) {
            Ok(loaded) => loaded,
            Err(error) => {
                error!("Could not read disk cache database. Redb Error {error:?}");
                return None;
            },
        };

        let inner = DiskCacheInner {
            entries,
            size,
            next_sequence,
            db: database,
        };
        Some(Arc::new(DiskCache {
            inner: TokioMutex::new(inner),
            path: disk_cache_path,
            max_size: max_disk_cache_size,
        }))
    }

    /// Restores a cache entry from the disk if it exists.
    /// Deletes the entry from the disk cache
    #[servo_tracing::instrument(skip(self))]
    pub(crate) async fn get(&self, key: CacheKey) -> Option<Arc<TokioRwLock<Vec<CachedResource>>>> {
        let bytes = {
            // we lock the metadata before we update the redb database so that
            // the database and metadata are consistent when this lock is released.
            let mut inner = self.inner.lock().await;
            let (bytes, new_size) = {
                let _span = profile_traits::trace_span!("query disk cache").entered();
                let database = inner.db.clone();
                let data = (|| -> Result<Option<Vec<u8>>, redb::Error> {
                    let write_txn = database.begin_write()?;
                    let data = {
                        let mut data_table = write_txn.open_table(DISK_CACHE_TABLE)?;
                        let data = {
                            let Some(data) = data_table.get(key.as_ref())? else {
                                return Ok(None);
                            };
                            data.value().to_vec()
                        };
                        data_table.remove(key.as_ref())?;
                        let mut metadata_table = write_txn.open_table(DISK_CACHE_METADATA_TABLE)?;
                        metadata_table.remove(key.as_ref())?;
                        data
                    };
                    write_txn.commit()?;
                    Ok(Some(data))
                })();
                let data = match data {
                    Ok(Some(data)) => data,
                    Ok(None) => return None,
                    Err(error) => {
                        error!("Could not read cached data from disk. Redb Error {error:?}");
                        return None;
                    },
                };

                (data, get_disk_cache_total_size(&database))
            };

            {
                // update the metadata
                let entry_index = inner
                    .entries
                    .iter()
                    .position(|metadata| metadata.key == key);
                if let Some(entry_index) = entry_index {
                    inner.entries.remove(entry_index);
                }
                if let Some(new_size) = new_size {
                    inner.size = new_size;
                } else {
                    error!("Could not get disk cache size");
                }
            }
            bytes
        };
        let _span = profile_traits::trace_span!("deserialize cache request").entered();
        let Ok(value) = postcard::from_bytes(&bytes) else {
            error!("Could not deserialize cached resource");
            return None;
        };
        let deserialized_vec_cached_response = Arc::new(TokioRwLock::new(value));

        Some(deserialized_vec_cached_response)
    }

    /// Stores a [`CacheEntry`]` to disk.
    #[servo_tracing::instrument(skip(self))]
    pub(crate) async fn store(&self, key: CacheKey, entry: CacheEntry) {
        let entry = entry.read().await;
        let data_to_serialize: Vec<&CachedResource> = entry
            .iter()
            .filter(|cached_resource| cached_resource.is_done())
            .collect();
        let Ok(data) = postcard::to_stdvec(&*data_to_serialize) else {
            error!("Could not deserialize value");
            return;
        };
        let data_size = data.len();

        {
            let mut inner = self.inner.lock().await;
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let sequence = inner.next_sequence;
            let data_size_u64 = u64::try_from(data_size).unwrap_or(u64::MAX);
            let database = inner.db.clone();
            let result = (|| -> Result<(), redb::Error> {
                let write_txn = database.begin_write()?;
                {
                    let mut data_table = write_txn.open_table(DISK_CACHE_TABLE)?;
                    data_table.insert(key.as_ref(), data.as_slice())?;
                    let mut metadata_table = write_txn.open_table(DISK_CACHE_METADATA_TABLE)?;
                    metadata_table.insert(key.as_ref(), (timestamp, sequence, data_size_u64))?;
                }
                write_txn.commit()?;
                Ok(())
            })();
            if let Err(error) = result {
                error!("Could not insert cache data. Error {error:?}");
                return;
            }
            inner.next_sequence = sequence.saturating_add(1);
            // Keep the in-memory FIFO order in sync with the upsert in the database.
            if let Some(entry_index) = inner
                .entries
                .iter()
                .position(|metadata| metadata.key == key)
            {
                inner.entries.remove(entry_index);
            }
            inner.entries.push_back(DiskCacheMetadata {
                key,
                size: data_size,
            });
            if let Some(new_cache_size) = get_disk_cache_total_size(&database) {
                inner.size = new_cache_size;
            }
        }
        self.delete_until_cache_size().await;
    }

    /// Deletes data from the cache until the size is <= max_size
    #[servo_tracing::instrument(skip(self))]
    async fn delete_until_cache_size(&self) {
        let mut inner = self.inner.lock().await;
        let mut keys_to_delete = vec![];
        // TODO: Remove the metadata only after the delete succeeded. If it
        // fails, these entries stay in the database, and nothing evicts them
        // before the next start.
        while self.max_size < inner.size {
            if let Some(metadata) = inner.entries.pop_front() {
                keys_to_delete.push(metadata.key);
                inner.size -= metadata.size;
            } else {
                break;
            }
        }

        if keys_to_delete.is_empty() {
            return;
        }

        let database = inner.db.clone();
        let result = (|| -> Result<(), redb::Error> {
            let write_txn = database.begin_write()?;
            {
                let mut data_table = write_txn.open_table(DISK_CACHE_TABLE)?;
                let mut metadata_table = write_txn.open_table(DISK_CACHE_METADATA_TABLE)?;
                for key in &keys_to_delete {
                    data_table.remove(key.as_ref())?;
                    metadata_table.remove(key.as_ref())?;
                }
            }
            write_txn.commit()?;
            Ok(())
        })();
        if let Err(error) = result {
            error!("Could not delete old disk cache entries. Redb Error {error:?}");
        }
    }

    /// Clears the disk cache.
    /// Should only be called in sync context and will panic.
    #[servo_tracing::instrument(skip(self))]
    pub(crate) fn clear(&self) {
        let mut inner = self.inner.blocking_lock();
        let database = inner.db.clone();
        let result = (|| -> Result<(), redb::Error> {
            let write_txn = database.begin_write()?;
            {
                let mut data_table = write_txn.open_table(DISK_CACHE_TABLE)?;
                let mut metadata_table = write_txn.open_table(DISK_CACHE_METADATA_TABLE)?;
                data_table.retain(|_, _| false)?;
                metadata_table.retain(|_, _| false)?;
            }
            write_txn.commit()?;
            Ok(())
        })();
        if let Err(error) = result {
            error!("Could not clear disk cache. Redb Error {error:?}");
        }
        inner.entries.clear();
        inner.size = 0;
        inner.next_sequence = 0;
    }

    #[cfg(feature = "test-util")]
    pub fn keys_in_database(&self) -> Vec<CacheKey> {
        let inner = self.inner.blocking_lock();
        let read_txn = match inner.db.begin_read() {
            Ok(read_txn) => read_txn,
            Err(error) => {
                error!("Could not read disk cache keys. Redb Error {error:?}");
                return vec![];
            },
        };
        let data_table = match read_txn.open_table(DISK_CACHE_TABLE) {
            Ok(table) => table,
            Err(error) => {
                error!("Could not open disk cache table. Redb Error {error:?}");
                return vec![];
            },
        };
        let rows = match data_table.iter() {
            Ok(rows) => rows,
            Err(error) => {
                error!("Could not iterate disk cache keys. Redb Error {error:?}");
                return vec![];
            },
        };
        rows.filter_map(|row| {
            let (key, _) = row.ok()?;
            let url = ServoUrl::parse(key.value()).ok()?;
            Some(CacheKey::from_url(url))
        })
        .collect()
    }
}
