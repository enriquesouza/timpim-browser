/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::error::Error as StdError;
use std::fmt;

use crate::webstorage::OriginEntry;

pub mod redb;
#[cfg(feature = "legacy-sqlite-migration")]
pub mod sqlite;

pub trait WebStorageEngine {
    type Error;
    fn load(&self) -> Result<OriginEntry, Self::Error>;
    fn clear(&mut self) -> Result<(), Self::Error>;
    fn delete(&mut self, key: &str) -> Result<(), Self::Error>;
    fn set(&mut self, key: &str, value: &str) -> Result<(), Self::Error>;
    fn save(&mut self, data: &OriginEntry);
    fn cache_size_bytes(&self) -> usize {
        0
    }
}

/// Errors that can happen while opening, migrating or using a web storage engine.
#[derive(Debug)]
pub enum WebStorageError {
    /// An error coming from the redb database.
    Redb(::redb::Error),
    /// An error while reading the legacy SQLite database during migration.
    #[cfg(feature = "legacy-sqlite-migration")]
    LegacySqlite(rusqlite::Error),
    /// An error coming from the file system.
    Io(std::io::Error),
}

impl fmt::Display for WebStorageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebStorageError::Redb(error) => write!(formatter, "redb error: {error}"),
            #[cfg(feature = "legacy-sqlite-migration")]
            WebStorageError::LegacySqlite(error) => {
                write!(formatter, "legacy sqlite error: {error}")
            },
            WebStorageError::Io(error) => write!(formatter, "I/O error: {error}"),
        }
    }
}

impl StdError for WebStorageError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            WebStorageError::Redb(error) => Some(error),
            #[cfg(feature = "legacy-sqlite-migration")]
            WebStorageError::LegacySqlite(error) => Some(error),
            WebStorageError::Io(error) => Some(error),
        }
    }
}

impl From<::redb::Error> for WebStorageError {
    #[cold]
    fn from(error: ::redb::Error) -> Self {
        WebStorageError::Redb(error)
    }
}

impl From<::redb::DatabaseError> for WebStorageError {
    #[cold]
    fn from(error: ::redb::DatabaseError) -> Self {
        WebStorageError::Redb(error.into())
    }
}

impl From<::redb::TransactionError> for WebStorageError {
    #[cold]
    fn from(error: ::redb::TransactionError) -> Self {
        WebStorageError::Redb(error.into())
    }
}

impl From<::redb::TableError> for WebStorageError {
    #[cold]
    fn from(error: ::redb::TableError) -> Self {
        WebStorageError::Redb(error.into())
    }
}

impl From<::redb::StorageError> for WebStorageError {
    #[cold]
    fn from(error: ::redb::StorageError) -> Self {
        WebStorageError::Redb(error.into())
    }
}

impl From<::redb::CommitError> for WebStorageError {
    #[cold]
    fn from(error: ::redb::CommitError) -> Self {
        WebStorageError::Redb(error.into())
    }
}

#[cfg(feature = "legacy-sqlite-migration")]
impl From<rusqlite::Error> for WebStorageError {
    #[cold]
    fn from(error: rusqlite::Error) -> Self {
        WebStorageError::LegacySqlite(error)
    }
}

impl From<std::io::Error> for WebStorageError {
    #[cold]
    fn from(error: std::io::Error) -> Self {
        WebStorageError::Io(error)
    }
}
