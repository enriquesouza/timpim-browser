/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ::redb::{Builder, Database, ReadableDatabase, ReadableTable, TableDefinition, TableError};
use log::error;
#[cfg(not(feature = "legacy-sqlite-migration"))]
use log::warn;
use servo_base::threadpool::ThreadPool;

use crate::webstorage::OriginEntry;
use crate::webstorage::engines::WebStorageEngine;
use crate::webstorage::engines::WebStorageError;
#[cfg(feature = "legacy-sqlite-migration")]
use crate::webstorage::engines::sqlite::load_legacy_webstorage;

const DATA_TABLE: TableDefinition<&str, &str> = TableDefinition::new("data");

const REDB_FILENAME: &str = "webstorage.redb";
const LEGACY_SQLITE_FILENAME: &str = "webstorage.sqlite";
#[cfg(feature = "legacy-sqlite-migration")]
const MIGRATING_FILENAME: &str = "webstorage.redb.migrating";

/// Mirrors the legacy SQLite `PRAGMA cache_size = 2000` (~8 MiB) so that each open origin
/// does not get redb's 1 GiB default cache cap.
const CACHE_SIZE: usize = 8 * 1024 * 1024;

enum Backend {
    File(Database),
    Memory(HashMap<String, String>),
}

pub struct RedbEngine {
    backend: Backend,
}

impl RedbEngine {
    pub fn new(db_dir: &Option<PathBuf>, _pool: Arc<ThreadPool>) -> Result<Self, WebStorageError> {
        let backend = match db_dir {
            Some(dir) => Backend::File(Self::open_database(dir)?),
            None => Backend::Memory(HashMap::new()),
        };
        Ok(RedbEngine { backend })
    }

    fn open_database(db_dir: &Path) -> Result<Database, WebStorageError> {
        std::fs::create_dir_all(db_dir)?;
        let redb_path = db_dir.join(REDB_FILENAME);
        let legacy_path = db_dir.join(LEGACY_SQLITE_FILENAME);

        // redb treats an empty file as a new database, so only skip the legacy migration
        // when there is an actual redb database on disk.
        let redb_has_data = redb_path
            .metadata()
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false);

        if redb_has_data {
            // Opens the existing redb database.
            Self::create_database(&redb_path)
        } else if legacy_path.exists() {
            Self::migrate_legacy_sqlite(&legacy_path, &redb_path)
        } else {
            Self::create_database(&redb_path)
        }
    }

    fn create_database(path: &Path) -> Result<Database, WebStorageError> {
        let mut builder = Builder::new();
        builder.set_cache_size(CACHE_SIZE);
        Ok(builder.create(path)?)
    }

    /// Migrates a legacy `webstorage.sqlite` into a new `webstorage.redb`.
    ///
    /// The legacy SQLite file is only read and is never modified or deleted. The redb file is
    /// built in a temporary file and renamed into place, so a failed migration never leaves an
    /// empty or partial `webstorage.redb` that would hide the legacy data.
    #[cfg(feature = "legacy-sqlite-migration")]
    fn migrate_legacy_sqlite(
        legacy_path: &Path,
        redb_path: &Path,
    ) -> Result<Database, WebStorageError> {
        let entries = load_legacy_webstorage(legacy_path)?;

        let migrating_path = redb_path.with_file_name(MIGRATING_FILENAME);
        if migrating_path.exists() {
            let _ = std::fs::remove_file(&migrating_path);
        }

        let migration_result = (|| -> Result<(), WebStorageError> {
            let db = Self::create_database(&migrating_path)?;
            let write_txn = db.begin_write()?;
            {
                let mut table = write_txn.open_table(DATA_TABLE)?;
                for (key, value) in &entries {
                    let _ = table.insert(key.as_str(), value.as_str())?;
                }
            }
            write_txn.commit()?;
            db.close()?;
            Ok(())
        })();

        if let Err(error) = migration_result {
            let _ = std::fs::remove_file(&migrating_path);
            return Err(error);
        }

        // Remove a stale empty redb file so the rename also works on Windows.
        if redb_path
            .metadata()
            .map(|metadata| metadata.len() == 0)
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(redb_path);
        }

        if let Err(error) = std::fs::rename(&migrating_path, redb_path) {
            let _ = std::fs::remove_file(&migrating_path);
            return Err(error.into());
        }

        Self::create_database(redb_path)
    }

    #[cfg(not(feature = "legacy-sqlite-migration"))]
    fn migrate_legacy_sqlite(
        legacy_path: &Path,
        redb_path: &Path,
    ) -> Result<Database, WebStorageError> {
        warn!(
            "Legacy SQLite webstorage database {} found without {}, but the \
             `legacy-sqlite-migration` feature is disabled; creating a fresh redb database and \
             leaving the legacy file untouched.",
            legacy_path.display(),
            redb_path.display(),
        );
        Self::create_database(redb_path)
    }

    fn save_data(&mut self, data: &OriginEntry) -> Result<(), WebStorageError> {
        match &mut self.backend {
            Backend::File(db) => {
                let write_txn = db.begin_write()?;
                {
                    let mut table = write_txn.open_table(DATA_TABLE)?;
                    table.retain(|_, _| false)?;
                    for (key, value) in data.inner() {
                        let _ = table.insert(key.as_str(), value.as_str())?;
                    }
                }
                write_txn.commit()?;
                Ok(())
            },
            Backend::Memory(entries) => {
                entries.clear();
                for (key, value) in data.inner() {
                    entries.insert(key.clone(), value.clone());
                }
                Ok(())
            },
        }
    }
}

impl WebStorageEngine for RedbEngine {
    type Error = WebStorageError;

    fn load(&self) -> Result<OriginEntry, Self::Error> {
        let mut entry = OriginEntry::default();
        match &self.backend {
            Backend::Memory(entries) => {
                for (key, value) in entries {
                    entry.insert(key.clone(), value.clone());
                }
            },
            Backend::File(db) => {
                let read_txn = db.begin_read()?;
                let table = match read_txn.open_table(DATA_TABLE) {
                    Ok(table) => table,
                    // A fresh database has no table yet; it is created on the first write.
                    Err(TableError::TableDoesNotExist(_)) => return Ok(entry),
                    Err(error) => return Err(error.into()),
                };
                for item in table.iter()? {
                    let (key, value) = item?;
                    entry.insert(key.value().to_owned(), value.value().to_owned());
                }
            },
        }
        Ok(entry)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        match &mut self.backend {
            Backend::Memory(entries) => {
                entries.clear();
            },
            Backend::File(db) => {
                let write_txn = db.begin_write()?;
                {
                    let mut table = write_txn.open_table(DATA_TABLE)?;
                    table.retain(|_, _| false)?;
                }
                write_txn.commit()?;
            },
        }
        Ok(())
    }

    fn delete(&mut self, key: &str) -> Result<(), Self::Error> {
        match &mut self.backend {
            Backend::Memory(entries) => {
                entries.remove(key);
            },
            Backend::File(db) => {
                let write_txn = db.begin_write()?;
                {
                    let mut table = write_txn.open_table(DATA_TABLE)?;
                    let _ = table.remove(key)?;
                }
                write_txn.commit()?;
            },
        }
        Ok(())
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), Self::Error> {
        match &mut self.backend {
            Backend::Memory(entries) => {
                entries.insert(key.to_owned(), value.to_owned());
            },
            Backend::File(db) => {
                let write_txn = db.begin_write()?;
                {
                    let mut table = write_txn.open_table(DATA_TABLE)?;
                    let _ = table.insert(key, value)?;
                }
                write_txn.commit()?;
            },
        }
        Ok(())
    }

    fn save(&mut self, data: &OriginEntry) {
        if let Err(error) = self.save_data(data) {
            error!("localstorage save error: {:?}", error);
        }
    }
}
