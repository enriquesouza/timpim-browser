/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust bookmark storage backed by [`redb`].
//!
//! Bookmarks live in `<config_dir>/bookmarks.redb` (with an automatic in-memory
//! fallback when `config_dir` is `None` or the on-disk database cannot be opened).
//! If a legacy `favorites.json` file (`Vec<String>` of URLs) is present beside a
//! missing `bookmarks.redb`, its valid entries are migrated once into a staging
//! database and atomically renamed into place while leaving `favorites.json`
//! untouched on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use log::{error, warn};
use redb::{
    ConcurrencyMode, Database, DatabaseError, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, StorageError, TableDefinition,
};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use url::Url;

/// Name of the redb database file inside `<config_dir>`.
const REDB_FILE_NAME: &str = "bookmarks.redb";
/// Prefix for PID-unique staging files used during one-time migration from `favorites.json`.
const MIGRATING_FILE_NAME: &str = "bookmarks.redb.migrating";
/// Legacy favorites JSON file (`Vec<String>` of URLs) read once during migration.
const LEGACY_FAVORITES_FILE_NAME: &str = "favorites.json";
/// Bounded cache cap (2 MiB) so the store never claims redb's 1 GiB default.
const CACHE_SIZE: usize = 2 * 1024 * 1024;

static MIGRATING_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Default folder assigned when no explicit folder is provided.
pub const DEFAULT_FOLDER: &str = "Bookmarks Bar";

/// Primary table mapping normalized URL string -> JSON-encoded [`BookmarkEntry`].
const BOOKMARKS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("bookmarks");
/// Metadata table holding monotonic ID and position counters.
const META_TABLE: TableDefinition<&str, u64> = TableDefinition::new("meta");

const META_NEXT_ID: &str = "next_id";
const META_NEXT_POSITION: &str = "next_position";

/// A single stored bookmark.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkEntry {
    pub id: u64,
    pub url: String,
    pub title: String,
    pub folder: String,
    pub created_at_ms: u64,
    pub position: u64,
}

/// Persistent (or in-memory) bookmark store backed by [`redb::Database`].
pub struct BookmarkStore {
    db: Option<Database>,
}

impl BookmarkStore {
    /// Open (or create) the bookmark store inside `config_dir`.
    ///
    /// - When `config_dir` is `None`, opens an ephemeral in-memory `redb` database
    ///   (suitable for tests or private-only configurations).
    /// - When `config_dir` is `Some(dir)`, opens `<dir>/bookmarks.redb`. If that
    ///   file does not yet exist (or is a zero-byte leftover) and a legacy
    ///   `<dir>/favorites.json` exists beside it, migrates its valid URLs once
    ///   without modifying or deleting `favorites.json`.
    /// - If the on-disk database cannot be opened (e.g. permissions or corruption),
    ///   logs an error and falls back to an in-memory database without overwriting
    ///   the file on disk.
    pub fn open(config_dir: Option<&Path>) -> Self {
        let db = match config_dir {
            Some(dir) => match open_or_create_on_disk(dir) {
                Ok(db) => Some(db),
                Err(error) => {
                    error!(
                        "Could not open bookmarks database in {}: {error}; \
                         falling back to in-memory store",
                        dir.display()
                    );
                    open_in_memory().ok()
                },
            },
            None => open_in_memory().ok(),
        };
        Self { db }
    }

    /// Return all bookmarks ordered by `(position, id)` ascending.
    pub fn entries(&self) -> Vec<BookmarkEntry> {
        let Some(db) = self.db.as_ref() else {
            return Vec::new();
        };
        match read_all_entries(db) {
            Ok(mut entries) => {
                entries.sort_by_key(|entry| (entry.position, entry.id));
                entries
            },
            Err(error) => {
                error!("Could not read bookmarks: {error}");
                Vec::new()
            },
        }
    }

    /// Return whether `url` is currently bookmarked.
    pub fn is_bookmarked(&self, url: &str) -> bool {
        let Some(normalized) = normalize_url(url) else {
            return false;
        };
        let Some(db) = self.db.as_ref() else {
            return false;
        };
        let result = (|| -> Result<bool, redb::Error> {
            let read_txn = db.begin_read()?;
            let table = read_txn.open_table(BOOKMARKS_TABLE)?;
            Ok(table.get(normalized.as_str())?.is_some())
        })();
        match result {
            Ok(found) => found,
            Err(error) => {
                error!("Could not query bookmark for {normalized:?}: {error}");
                false
            },
        }
    }

    /// Add a bookmark for `url` if not already present.
    ///
    /// Returns `Ok(true)` if inserted, `Ok(false)` if `url` was already bookmarked,
    /// or `Err(InvalidInput)` if `url` cannot be parsed as a valid URL.
    pub fn add(&self, url: &str, title: &str, folder: Option<&str>) -> io::Result<bool> {
        let normalized_url = normalize_url(url).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid bookmark URL: {url:?}"),
            )
        })?;
        let db = self.require_db()?;
        let final_title = normalize_title(title, &normalized_url);
        let final_folder = normalize_folder(folder);
        let now_ms = unix_now_ms();

        let write_txn = db.begin_write().map_err(redb_error_to_io)?;
        let inserted = {
            let mut bookmarks = write_txn
                .open_table(BOOKMARKS_TABLE)
                .map_err(redb_error_to_io)?;
            let already_exists = bookmarks
                .get(normalized_url.as_str())
                .map_err(redb_error_to_io)?
                .is_some();
            if already_exists {
                false
            } else {
                let mut meta = write_txn.open_table(META_TABLE).map_err(redb_error_to_io)?;
                let id = next_counter(&mut meta, META_NEXT_ID, 1)?;
                let position = next_counter(&mut meta, META_NEXT_POSITION, 0)?;
                let entry = BookmarkEntry {
                    id,
                    url: normalized_url.clone(),
                    title: final_title,
                    folder: final_folder,
                    created_at_ms: now_ms,
                    position,
                };
                let encoded = encode_entry(&entry)?;
                bookmarks
                    .insert(normalized_url.as_str(), encoded.as_slice())
                    .map_err(redb_error_to_io)?;
                true
            }
        };
        if inserted {
            write_txn.commit().map_err(redb_error_to_io)?;
        }
        Ok(inserted)
    }

    /// Remove the bookmark for `url`. Returns `Ok(true)` if one existed and was removed.
    pub fn remove(&self, url: &str) -> io::Result<bool> {
        let Some(normalized_url) = normalize_url(url) else {
            return Ok(false);
        };
        let db = self.require_db()?;
        let write_txn = db.begin_write().map_err(redb_error_to_io)?;
        let removed = {
            let mut bookmarks = write_txn
                .open_table(BOOKMARKS_TABLE)
                .map_err(redb_error_to_io)?;
            bookmarks
                .remove(normalized_url.as_str())
                .map_err(redb_error_to_io)?
                .is_some()
        };
        if removed {
            write_txn.commit().map_err(redb_error_to_io)?;
        }
        Ok(removed)
    }

    /// Rename an existing bookmark identified by `url`.
    ///
    /// Returns `Ok(true)` if the bookmark existed and its title changed, or
    /// `Ok(false)` if no bookmark exists for `url` or the title was unchanged.
    pub fn rename(&self, url: &str, new_title: &str) -> io::Result<bool> {
        let Some(normalized_url) = normalize_url(url) else {
            return Ok(false);
        };
        let db = self.require_db()?;
        let final_title = normalize_title(new_title, &normalized_url);

        let write_txn = db.begin_write().map_err(redb_error_to_io)?;
        let updated = {
            let mut bookmarks = write_txn
                .open_table(BOOKMARKS_TABLE)
                .map_err(redb_error_to_io)?;
            let existing = match bookmarks
                .get(normalized_url.as_str())
                .map_err(redb_error_to_io)?
            {
                Some(guard) => decode_entry(guard.value())?,
                None => return Ok(false),
            };
            if existing.title == final_title {
                false
            } else {
                let updated_entry = BookmarkEntry {
                    title: final_title,
                    ..existing
                };
                let encoded = encode_entry(&updated_entry)?;
                bookmarks
                    .insert(normalized_url.as_str(), encoded.as_slice())
                    .map_err(redb_error_to_io)?;
                true
            }
        };
        if updated {
            write_txn.commit().map_err(redb_error_to_io)?;
        }
        Ok(updated)
    }

    /// Move an existing bookmark identified by `url` to `folder`.
    ///
    /// An empty or whitespace-only `folder` moves the bookmark to [`DEFAULT_FOLDER`].
    /// Returns `Ok(true)` if the bookmark existed and its folder changed.
    pub fn move_to_folder(&self, url: &str, folder: &str) -> io::Result<bool> {
        let Some(normalized_url) = normalize_url(url) else {
            return Ok(false);
        };
        let db = self.require_db()?;
        let final_folder = normalize_folder(Some(folder));

        let write_txn = db.begin_write().map_err(redb_error_to_io)?;
        let updated = {
            let mut bookmarks = write_txn
                .open_table(BOOKMARKS_TABLE)
                .map_err(redb_error_to_io)?;
            let existing = match bookmarks
                .get(normalized_url.as_str())
                .map_err(redb_error_to_io)?
            {
                Some(guard) => decode_entry(guard.value())?,
                None => return Ok(false),
            };
            if existing.folder == final_folder {
                false
            } else {
                let updated_entry = BookmarkEntry {
                    folder: final_folder,
                    ..existing
                };
                let encoded = encode_entry(&updated_entry)?;
                bookmarks
                    .insert(normalized_url.as_str(), encoded.as_slice())
                    .map_err(redb_error_to_io)?;
                true
            }
        };
        if updated {
            write_txn.commit().map_err(redb_error_to_io)?;
        }
        Ok(updated)
    }

    /// Search bookmarks case-insensitively across title, URL, and folder.
    ///
    /// Multi-word queries require every whitespace-separated token to match at
    /// least one of title, URL, or folder. An empty query returns the first
    /// `limit` bookmarks in normal `(position, id)` order.
    pub fn search(&self, query: &str, limit: usize) -> Vec<BookmarkEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let entries = self.entries();
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return entries.into_iter().take(limit).collect();
        }

        let query_lower = trimmed.to_lowercase();
        let tokens: Vec<&str> = query_lower.split_whitespace().collect();
        let query_ascii = query_lower.is_ascii();

        let mut scored: Vec<(u8, BookmarkEntry)> = entries
            .into_iter()
            .filter_map(|entry| {
                if query_ascii &&
                    entry.title.is_ascii() &&
                    entry.url.is_ascii() &&
                    entry.folder.is_ascii()
                {
                    let all_match = tokens.iter().all(|&token| {
                        ascii_contains_ignore_case(&entry.title, token) ||
                            ascii_contains_ignore_case(&entry.url, token) ||
                            ascii_contains_ignore_case(&entry.folder, token)
                    });
                    if !all_match {
                        return None;
                    }
                    let rank = if ascii_starts_with_ignore_case(&entry.title, &query_lower) {
                        0
                    } else if ascii_contains_ignore_case(&entry.title, &query_lower) {
                        1
                    } else if ascii_contains_ignore_case(&entry.url, &query_lower) {
                        2
                    } else if ascii_contains_ignore_case(&entry.folder, &query_lower) {
                        3
                    } else {
                        4
                    };
                    return Some((rank, entry));
                }

                let title_lower = entry.title.to_lowercase();
                let url_lower = entry.url.to_lowercase();
                let folder_lower = entry.folder.to_lowercase();

                let all_match = tokens.iter().all(|&token| {
                    title_lower.contains(token) ||
                        url_lower.contains(token) ||
                        folder_lower.contains(token)
                });
                if !all_match {
                    return None;
                }

                // Lower rank number = higher priority.
                let rank = if title_lower.starts_with(&query_lower) {
                    0
                } else if title_lower.contains(&query_lower) {
                    1
                } else if url_lower.contains(&query_lower) {
                    2
                } else if folder_lower.contains(&query_lower) {
                    3
                } else {
                    4
                };
                Some((rank, entry))
            })
            .collect();

        scored.sort_by_key(|(rank, entry)| (*rank, entry.position, entry.id));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, entry)| entry)
            .collect()
    }

    /// Return the sorted, deduplicated list of folders containing at least one bookmark.
    pub fn folders(&self) -> Vec<String> {
        let Some(db) = self.db.as_ref() else {
            return Vec::new();
        };
        let entries = match read_all_entries(db) {
            Ok(entries) => entries,
            Err(error) => {
                error!("Could not read bookmarks: {error}");
                return Vec::new();
            },
        };
        let mut folders = BTreeSet::new();
        for entry in entries {
            if !entry.folder.is_empty() {
                folders.insert(entry.folder);
            }
        }
        folders.into_iter().collect()
    }

    /// Export all bookmarks in the standard Netscape Bookmark HTML format
    /// (`NETSCAPE-Bookmark-file-1`) for browser interoperability.
    pub fn export_html(&self) -> String {
        let entries = self.entries();
        let entry_count = entries.len();
        let mut by_folder: BTreeMap<String, Vec<BookmarkEntry>> = BTreeMap::new();
        for entry in entries {
            let folder = if entry.folder.is_empty() {
                DEFAULT_FOLDER.to_owned()
            } else {
                entry.folder.clone()
            };
            by_folder.entry(folder).or_default().push(entry);
        }

        let mut html = String::with_capacity(256 + entry_count * 128);
        html.push_str("<!DOCTYPE NETSCAPE-Bookmark-file-1>\n");
        html.push_str("<!-- This is an automatically generated file.\n");
        html.push_str("     It will be read and overwritten.\n");
        html.push_str("     DO NOT EDIT! -->\n");
        html.push_str("<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n");
        html.push_str("<TITLE>Bookmarks</TITLE>\n");
        html.push_str("<H1>Bookmarks</H1>\n");
        html.push_str("<DL><p>\n");

        // Emit the default Bookmarks Bar folder first if present.
        if let Some(bar_entries) = by_folder.remove(DEFAULT_FOLDER) {
            write_html_folder(&mut html, DEFAULT_FOLDER, true, &bar_entries);
        }
        for (folder, folder_entries) in by_folder {
            write_html_folder(&mut html, &folder, false, &folder_entries);
        }

        html.push_str("</DL><p>\n");
        html
    }

    /// Bulk-import `(url, title)` pairs in a single atomic write transaction.
    ///
    /// Invalid URLs and URLs that are already bookmarked (including duplicates
    /// within `entries`) are skipped. Returns the number of newly added bookmarks.
    pub fn import_urls(&self, entries: &[(String, String)]) -> io::Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let db = self.require_db()?;
        let now_ms = unix_now_ms();

        let write_txn = db.begin_write().map_err(redb_error_to_io)?;
        let inserted = {
            let mut bookmarks = write_txn
                .open_table(BOOKMARKS_TABLE)
                .map_err(redb_error_to_io)?;
            let mut meta = write_txn.open_table(META_TABLE).map_err(redb_error_to_io)?;
            let mut next_id = meta
                .get(META_NEXT_ID)
                .map_err(redb_error_to_io)?
                .map(|g| g.value())
                .unwrap_or(1);
            let mut next_position = meta
                .get(META_NEXT_POSITION)
                .map_err(redb_error_to_io)?
                .map(|g| g.value())
                .unwrap_or(0);
            let mut count = 0usize;

            for (raw_url, raw_title) in entries {
                let Some(normalized_url) = normalize_url(raw_url) else {
                    warn!("Skipping invalid bookmark URL during import: {raw_url:?}");
                    continue;
                };
                if bookmarks
                    .get(normalized_url.as_str())
                    .map_err(redb_error_to_io)?
                    .is_some()
                {
                    continue;
                }
                let id = next_id;
                let position = next_position;
                next_id = next_id.saturating_add(1);
                next_position = next_position.saturating_add(1);
                let entry = BookmarkEntry {
                    id,
                    url: normalized_url.clone(),
                    title: normalize_title(raw_title, &normalized_url),
                    folder: DEFAULT_FOLDER.to_owned(),
                    created_at_ms: now_ms,
                    position,
                };
                let encoded = encode_entry(&entry)?;
                bookmarks
                    .insert(normalized_url.as_str(), encoded.as_slice())
                    .map_err(redb_error_to_io)?;
                count += 1;
            }
            if count > 0 {
                meta.insert(META_NEXT_ID, next_id)
                    .map_err(redb_error_to_io)?;
                meta.insert(META_NEXT_POSITION, next_position)
                    .map_err(redb_error_to_io)?;
            }
            count
        };
        if inserted > 0 {
            write_txn.commit().map_err(redb_error_to_io)?;
        }
        Ok(inserted)
    }

    fn require_db(&self) -> io::Result<&Database> {
        self.db
            .as_ref()
            .ok_or_else(|| io::Error::other("bookmarks database is unavailable"))
    }
}

fn open_or_create_on_disk(config_dir: &Path) -> Result<Database, redb::Error> {
    std::fs::create_dir_all(config_dir)?;
    let db_path = config_dir.join(REDB_FILE_NAME);
    let legacy_path = config_dir.join(LEGACY_FAVORITES_FILE_NAME);

    if has_usable_file(&db_path) {
        return open_existing_redb(&db_path);
    }

    // Discard any zero-byte leftover from an interrupted creation so redb
    // initialization and atomic publication behave cleanly.
    if std::fs::metadata(&db_path).is_ok_and(|metadata| metadata.len() == 0) {
        let _ = std::fs::remove_file(&db_path);
    }

    if has_usable_file(&legacy_path) {
        migrate_legacy_favorites(&legacy_path, &db_path)
    } else {
        create_new_redb(&db_path)
    }
}

#[cold]
fn open_in_memory() -> Result<Database, redb::Error> {
    let mut builder = Database::builder();
    builder.set_cache_size(CACHE_SIZE);
    let db = builder.create_with_backend(redb::backends::InMemoryBackend::new())?;
    ensure_schema(&db)?;
    Ok(db)
}

fn preferred_concurrency_mode() -> ConcurrencyMode {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        ConcurrencyMode::MultiWriter
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        ConcurrencyMode::ExclusiveWriter
    }
}

fn is_concurrency_mode_unsupported(error: &DatabaseError) -> bool {
    match error {
        DatabaseError::Storage(StorageError::Unsupported) => true,
        DatabaseError::Storage(StorageError::Io(io_error)) => {
            io_error.kind() == io::ErrorKind::Unsupported
        },
        _ => false,
    }
}

fn create_new_redb(path: &Path) -> Result<Database, redb::Error> {
    let preferred = preferred_concurrency_mode();
    let mut builder = Database::builder();
    builder.set_cache_size(CACHE_SIZE);
    builder.set_concurrency_mode(preferred);
    let db = match builder.create(path) {
        Ok(db) => db,
        Err(error)
            if preferred != ConcurrencyMode::ExclusiveWriter &&
                is_concurrency_mode_unsupported(&error) =>
        {
            warn!(
                "Multi-writer redb mode unsupported for {}; falling back to ExclusiveWriter: {error}",
                path.display()
            );
            builder.set_concurrency_mode(ConcurrencyMode::ExclusiveWriter);
            builder.create(path)?
        },
        Err(error) => return Err(error.into()),
    };
    ensure_schema(&db)?;
    Ok(db)
}

fn open_existing_redb(path: &Path) -> Result<Database, redb::Error> {
    let preferred = preferred_concurrency_mode();

    // Verify checksum integrity read-only first so a cleanly closed database
    // pays no unnecessary write+fsync and a corrupted file is rejected before
    // opening read-write. Unclean databases requiring crash recovery fall
    // through to the writable open below.
    let mut ro_builder = Database::builder();
    ro_builder.set_cache_size(CACHE_SIZE);
    ro_builder.set_concurrency_mode(preferred);
    ro_builder.set_check_integrity_on_open(true);
    let ro_result = match ro_builder.open_read_only(path) {
        Err(error)
            if preferred != ConcurrencyMode::ExclusiveWriter &&
                is_concurrency_mode_unsupported(&error) =>
        {
            ro_builder.set_concurrency_mode(ConcurrencyMode::ExclusiveWriter);
            ro_builder.open_read_only(path)
        },
        other => other,
    };
    match ro_result {
        Ok(read_only) => {
            let _ = read_only.close();
        },
        Err(error @ DatabaseError::Storage(StorageError::Corrupted(_))) => {
            return Err(error.into());
        },
        Err(_) => {},
    }

    let mut builder = Database::builder();
    builder.set_cache_size(CACHE_SIZE);
    builder.set_concurrency_mode(preferred);
    let db = match builder.open(path) {
        Ok(db) => db,
        Err(error)
            if preferred != ConcurrencyMode::ExclusiveWriter &&
                is_concurrency_mode_unsupported(&error) =>
        {
            warn!(
                "Multi-writer redb mode unsupported for {}; falling back to ExclusiveWriter: {error}",
                path.display()
            );
            builder.set_concurrency_mode(ConcurrencyMode::ExclusiveWriter);
            builder.open(path)?
        },
        Err(error) => return Err(error.into()),
    };
    ensure_schema(&db)?;
    Ok(db)
}

fn ensure_schema(db: &Database) -> Result<(), redb::Error> {
    let read_txn = db.begin_read()?;
    let has_bookmarks = read_txn.open_table(BOOKMARKS_TABLE).is_ok();
    let has_meta = read_txn.open_table(META_TABLE).is_ok();
    drop(read_txn);
    if has_bookmarks && has_meta {
        return Ok(());
    }

    let write_txn = db.begin_write()?;
    {
        write_txn.open_table(BOOKMARKS_TABLE)?;
        write_txn.open_table(META_TABLE)?;
    }
    write_txn.commit()?;
    Ok(())
}

/// Migrate a legacy `favorites.json` (`Vec<String>` of URLs) into a PID-unique
/// staging redb database and publish it to `db_path` without clobbering any
/// concurrently created database. The legacy `favorites.json` file is read-only
/// and never modified or deleted.
fn migrate_legacy_favorites(legacy_path: &Path, db_path: &Path) -> Result<Database, redb::Error> {
    let legacy_urls = read_legacy_favorites(legacy_path)?;
    let parent = db_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let staging_path = loop {
        let seq = MIGRATING_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!("{MIGRATING_FILE_NAME}.{pid}.{seq}"));
        if std::fs::symlink_metadata(&candidate).is_err() {
            break candidate;
        }
    };

    let build_result = (|| -> Result<(), redb::Error> {
        let db = create_new_redb(&staging_path)?;
        let now_ms = unix_now_ms();
        let write_txn = db.begin_write()?;
        {
            let mut bookmarks = write_txn.open_table(BOOKMARKS_TABLE)?;
            let mut meta = write_txn.open_table(META_TABLE)?;
            let mut next_id = 1u64;
            let mut next_position = 0u64;

            for url in &legacy_urls {
                let entry = BookmarkEntry {
                    id: next_id,
                    url: url.clone(),
                    title: fallback_title_for_url(url),
                    folder: DEFAULT_FOLDER.to_owned(),
                    created_at_ms: now_ms,
                    position: next_position,
                };
                if let Ok(encoded) = serde_json::to_vec(&entry) {
                    bookmarks.insert(url.as_str(), encoded.as_slice())?;
                    next_id = next_id.saturating_add(1);
                    next_position = next_position.saturating_add(1);
                }
            }
            meta.insert(META_NEXT_ID, next_id)?;
            meta.insert(META_NEXT_POSITION, next_position)?;
        }
        write_txn.commit()?;
        db.close()?;
        Ok(())
    })();

    if let Err(error) = build_result {
        let _ = std::fs::remove_file(&staging_path);
        return Err(error);
    }

    match std::fs::hard_link(&staging_path, db_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&staging_path);
        },
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // Another process published `db_path` concurrently; preserve it.
            let _ = std::fs::remove_file(&staging_path);
        },
        Err(_) => {
            // Fallback for filesystems without hard-link support (e.g. FAT32/exFAT):
            // avoid clobbering a concurrently created `db_path`.
            if has_usable_file(db_path) {
                let _ = std::fs::remove_file(&staging_path);
            } else if let Err(rename_err) = std::fs::rename(&staging_path, db_path) {
                let _ = std::fs::remove_file(&staging_path);
                return Err(rename_err.into());
            }
        },
    }

    open_existing_redb(db_path)
}

/// Read legacy `favorites.json` (`Vec<String>` of URLs):
/// - Propagates I/O read errors so transient failures do not publish an empty
///   `bookmarks.redb` that permanently suppresses migration.
/// - Tolerates malformed JSON by logging a warning and yielding an empty list.
/// - Skips invalid or duplicate URLs while preserving insertion order.
fn read_legacy_favorites(path: &Path) -> io::Result<Vec<String>> {
    let contents = std::fs::read_to_string(path)?;
    let raw_urls = match serde_json::from_str::<Vec<String>>(&contents) {
        Ok(urls) => urls,
        Err(error) => {
            warn!(
                "Could not parse legacy favorites file {}: {error}; starting empty",
                path.display()
            );
            return Ok(Vec::new());
        },
    };

    let mut seen = FxHashSet::default();
    let mut normalized = Vec::with_capacity(raw_urls.len());
    for raw_url in raw_urls {
        match normalize_url(&raw_url) {
            Some(url) => {
                if seen.insert(url.clone()) {
                    normalized.push(url);
                }
            },
            None => {
                warn!(
                    "Ignoring invalid legacy favorite URL {raw_url:?} in {}",
                    path.display()
                );
            },
        }
    }
    Ok(normalized)
}

fn read_all_entries(db: &Database) -> Result<Vec<BookmarkEntry>, redb::Error> {
    let read_txn = db.begin_read()?;
    let table = read_txn.open_table(BOOKMARKS_TABLE)?;
    let cap = usize::try_from(table.len().unwrap_or(0)).unwrap_or(0);
    let mut entries = Vec::with_capacity(cap);
    for row in table.iter()? {
        let (key, value) = row?;
        match serde_json::from_slice::<BookmarkEntry>(value.value()) {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                warn!(
                    "Skipping corrupt bookmark record for {:?}: {error}",
                    key.value()
                );
            },
        }
    }
    Ok(entries)
}

fn next_counter(
    meta: &mut redb::Table<'_, &'static str, u64>,
    key: &str,
    default_start: u64,
) -> io::Result<u64> {
    let current = match meta.get(key).map_err(redb_error_to_io)? {
        Some(guard) => guard.value(),
        None => default_start,
    };
    meta.insert(key, current.saturating_add(1))
        .map_err(redb_error_to_io)?;
    Ok(current)
}

fn write_html_folder(
    html: &mut String,
    folder_name: &str,
    is_toolbar_folder: bool,
    entries: &[BookmarkEntry],
) {
    if is_toolbar_folder {
        html.push_str("    <DT><H3 PERSONAL_TOOLBAR_FOLDER=\"true\">");
    } else {
        html.push_str("    <DT><H3>");
    }
    push_escaped_html(html, folder_name);
    html.push_str("</H3>\n    <DL><p>\n");
    for entry in entries {
        let add_date_secs = entry.created_at_ms / 1000;
        html.push_str("        <DT><A HREF=\"");
        push_escaped_html(html, &entry.url);
        let _ = write!(html, "\" ADD_DATE=\"{add_date_secs}\">");
        push_escaped_html(html, &entry.title);
        html.push_str("</A>\n");
    }
    html.push_str("    </DL><p>\n");
}

fn push_escaped_html(out: &mut String, input: &str) {
    let bytes = input.as_bytes();
    let mut last = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        let replacement = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#39;",
            _ => continue,
        };
        if idx > last {
            out.push_str(&input[last..idx]);
        }
        out.push_str(replacement);
        last = idx + 1;
    }
    if last < input.len() {
        out.push_str(&input[last..]);
    }
}

#[inline]
fn ascii_starts_with_ignore_case(haystack: &str, prefix_lower: &str) -> bool {
    haystack.len() >= prefix_lower.len() &&
        haystack.as_bytes()[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower.as_bytes())
}

#[inline]
fn ascii_contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let needle = needle_lower.as_bytes();
    if needle.is_empty() {
        return true;
    }
    let hay = haystack.as_bytes();
    if needle.len() > hay.len() {
        return false;
    }
    let first = needle[0];
    let last_start = hay.len() - needle.len();
    for i in 0..=last_start {
        if hay[i].to_ascii_lowercase() == first &&
            hay[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            return true;
        }
    }
    false
}

fn has_usable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0)
}

fn normalize_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Url::parse(trimmed).ok().map(|parsed| parsed.to_string())
}

fn normalize_folder(folder: Option<&str>) -> String {
    match folder.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value.to_owned(),
        None => DEFAULT_FOLDER.to_owned(),
    }
}

fn normalize_title(title: &str, normalized_url: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        fallback_title_for_url(normalized_url)
    } else {
        trimmed.to_owned()
    }
}

fn fallback_title_for_url(url: &str) -> String {
    if let Ok(parsed) = Url::parse(url) &&
        let Some(host) = parsed.host_str()
    {
        let path = parsed.path();
        if path.is_empty() || path == "/" {
            return host.to_owned();
        }
        return format!("{host}{path}");
    }
    url.to_owned()
}

fn encode_entry(entry: &BookmarkEntry) -> io::Result<Vec<u8>> {
    serde_json::to_vec(entry).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn decode_entry(bytes: &[u8]) -> io::Result<BookmarkEntry> {
    serde_json::from_slice(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cold]
fn redb_error_to_io(error: impl Into<redb::Error>) -> io::Error {
    match error.into() {
        redb::Error::Io(io_error) => io_error,
        other => io::Error::other(other.to_string()),
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let unique = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "servoshell-bookmarks-test-{label}-{}-{unique}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create test temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn in_memory_add_query_rename_move_remove() {
        let store = BookmarkStore::open(None);
        assert!(store.entries().is_empty());
        assert!(!store.is_bookmarked("https://example.com"));

        assert!(
            store
                .add("https://example.com", "Example", None)
                .expect("add first bookmark")
        );
        // Normalized duplicate is idempotent.
        assert!(
            !store
                .add("https://example.com/", "Duplicate", Some("Other"))
                .expect("duplicate add returns false")
        );
        assert!(store.is_bookmarked("https://example.com"));
        assert!(store.is_bookmarked("https://example.com/"));

        assert!(
            store
                .add("https://rust-lang.org/learn", "Rust", Some("Dev"))
                .expect("add second bookmark")
        );

        let entries = store.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, 1);
        assert_eq!(entries[0].position, 0);
        assert_eq!(entries[0].url, "https://example.com/");
        assert_eq!(entries[0].title, "Example");
        assert_eq!(entries[0].folder, DEFAULT_FOLDER);
        assert_eq!(entries[1].id, 2);
        assert_eq!(entries[1].position, 1);
        assert_eq!(entries[1].folder, "Dev");

        assert!(
            store
                .rename("https://example.com", "Example Domain")
                .expect("rename existing bookmark")
        );
        assert!(
            !store
                .rename("https://example.com", "Example Domain")
                .expect("unchanged rename returns false")
        );
        assert!(
            !store
                .rename("https://missing.example", "Nope")
                .expect("rename missing returns false")
        );

        assert!(
            store
                .move_to_folder("https://example.com", "Reading")
                .expect("move folder")
        );
        assert_eq!(
            store.folders(),
            vec!["Dev".to_owned(), "Reading".to_owned()]
        );

        assert!(
            store
                .remove("https://example.com")
                .expect("remove existing")
        );
        assert!(!store.remove("https://example.com").expect("remove missing"));
        assert!(!store.is_bookmarked("https://example.com"));
        assert_eq!(store.entries().len(), 1);
    }

    #[test]
    fn invalid_url_is_rejected_and_empty_title_falls_back() {
        let store = BookmarkStore::open(None);
        let err = store
            .add("not a valid url", "Title", None)
            .expect_err("invalid URL must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        assert!(
            store
                .add("https://docs.rs/redb", "   ", None)
                .expect("empty title uses fallback")
        );
        let entries = store.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "docs.rs/redb");
    }

    #[test]
    fn persists_across_reopen_and_preserves_monotonic_counters() {
        let dir = TestDir::new("persist");
        {
            let store = BookmarkStore::open(Some(dir.path()));
            assert!(store.add("https://servo.org", "Servo", None).unwrap());
            assert!(
                store
                    .add("https://rust-lang.org", "Rust", Some("Languages"))
                    .unwrap()
            );
            assert!(store.remove("https://servo.org").unwrap());
        }

        assert!(dir.path().join(REDB_FILE_NAME).exists());

        let reopened = BookmarkStore::open(Some(dir.path()));
        let entries = reopened.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://rust-lang.org/");
        assert_eq!(entries[0].id, 2);
        assert_eq!(entries[0].folder, "Languages");

        assert!(reopened.add("https://crates.io", "Crates", None).unwrap());
        let entries = reopened.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].id, 3);
        assert_eq!(entries[1].position, 2);
    }

    #[test]
    fn migrates_legacy_favorites_json_once_without_deleting_it() {
        let dir = TestDir::new("migrate-legacy");
        let legacy_path = dir.path().join(LEGACY_FAVORITES_FILE_NAME);
        let legacy_json = serde_json::to_string_pretty(&vec![
            "https://servo.org",
            "https://example.com/docs",
            "not-a-valid-url",
            "https://servo.org/",
        ])
        .unwrap();
        std::fs::write(&legacy_path, &legacy_json).unwrap();

        {
            let store = BookmarkStore::open(Some(dir.path()));
            let entries = store.entries();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].url, "https://servo.org/");
            assert_eq!(entries[0].title, "servo.org");
            assert_eq!(entries[0].folder, DEFAULT_FOLDER);
            assert_eq!(entries[1].url, "https://example.com/docs");
            assert_eq!(entries[1].title, "example.com/docs");

            // Legacy file must remain completely untouched on disk.
            assert!(legacy_path.exists());
            assert_eq!(std::fs::read_to_string(&legacy_path).unwrap(), legacy_json);

            // Delete one migrated bookmark to ensure it is not resurrected on reopen.
            assert!(store.remove("https://servo.org").unwrap());
        }

        assert!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(MIGRATING_FILE_NAME))
        );

        let reopened = BookmarkStore::open(Some(dir.path()));
        let entries = reopened.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://example.com/docs");
        assert!(legacy_path.exists());
    }

    #[test]
    fn legacy_read_io_error_does_not_publish_empty_bookmarks_db() {
        let dir = TestDir::new("legacy-io-error");
        let legacy_path = dir.path().join(LEGACY_FAVORITES_FILE_NAME);
        // Creating a directory at `favorites.json` forces an I/O read error
        // portably even when running as root.
        std::fs::create_dir(&legacy_path).unwrap();

        assert!(read_legacy_favorites(&legacy_path).is_err());

        // `open` falls back to in-memory without publishing an empty `bookmarks.redb`
        // that would permanently suppress migration on a subsequent run.
        let _store = BookmarkStore::open(Some(dir.path()));
        assert!(!dir.path().join(REDB_FILE_NAME).exists());
    }

    #[test]
    fn migrate_does_not_clobber_concurrently_published_database() {
        let dir = TestDir::new("migrate-no-clobber");
        let db_path = dir.path().join(REDB_FILE_NAME);
        let legacy_path = dir.path().join(LEGACY_FAVORITES_FILE_NAME);

        {
            let existing = BookmarkStore::open(Some(dir.path()));
            assert!(
                existing
                    .add("https://already-published.example", "Existing", None)
                    .unwrap()
            );
        }

        std::fs::write(&legacy_path, r#"["https://legacy-only.example"]"#).unwrap();

        // Calling `migrate_legacy_favorites` directly when `db_path` already exists
        // must preserve the existing database rather than replacing it.
        let db = migrate_legacy_favorites(&legacy_path, &db_path).expect("open existing db");
        let entries = read_all_entries(&db).expect("read entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://already-published.example/");
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn multi_writer_allows_concurrent_store_handles() {
        let dir = TestDir::new("multi-writer");
        let first = BookmarkStore::open(Some(dir.path()));
        assert!(first.add("https://first.example", "First", None).unwrap());

        let second = BookmarkStore::open(Some(dir.path()));
        assert!(second.is_bookmarked("https://first.example"));
        assert!(
            second
                .add("https://second.example", "Second", None)
                .unwrap()
        );

        assert!(first.is_bookmarked("https://second.example"));
        assert_eq!(first.entries().len(), 2);
    }

    #[test]
    fn malformed_legacy_favorites_json_gracefully_starts_empty() {
        let dir = TestDir::new("malformed-legacy");
        let legacy_path = dir.path().join(LEGACY_FAVORITES_FILE_NAME);
        std::fs::write(&legacy_path, "{ definitely not json").unwrap();

        let store = BookmarkStore::open(Some(dir.path()));
        assert!(store.entries().is_empty());
        assert!(legacy_path.exists());
        assert!(store.add("https://example.com", "Example", None).unwrap());
        assert_eq!(store.entries().len(), 1);
    }

    #[test]
    fn search_ranks_and_limits_matches() {
        let store = BookmarkStore::open(None);
        store
            .add(
                "https://example.com/articles",
                "Weekly Digest",
                Some("Rust"),
            )
            .unwrap();
        store
            .add("https://doc.rust-lang.org", "The Rust Book", Some("Dev"))
            .unwrap();
        store
            .add("https://rust-lang.org", "Rust Programming", Some("Dev"))
            .unwrap();

        let results = store.search("rust", 2);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, "https://rust-lang.org/");
        assert_eq!(results[1].url, "https://doc.rust-lang.org/");

        let multi_token = store.search("rust book", 10);
        assert_eq!(multi_token.len(), 1);
        assert_eq!(multi_token[0].url, "https://doc.rust-lang.org/");

        assert!(store.search("rust", 0).is_empty());
    }

    #[test]
    fn export_html_produces_escaped_netscape_format() {
        let store = BookmarkStore::open(None);
        store
            .add("https://example.com/?a=1&b=2", "R&D <Alpha> \"Test\"", None)
            .unwrap();
        store
            .add("https://rust-lang.org", "Rust", Some("Work & Dev"))
            .unwrap();

        let html = store.export_html();
        assert!(html.starts_with("<!DOCTYPE NETSCAPE-Bookmark-file-1>"));
        assert!(html.contains("<H3 PERSONAL_TOOLBAR_FOLDER=\"true\">Bookmarks Bar</H3>"));
        assert!(html.contains("<H3>Work &amp; Dev</H3>"));
        assert!(html.contains("HREF=\"https://example.com/?a=1&amp;b=2\""));
        assert!(html.contains("R&amp;D &lt;Alpha&gt; &quot;Test&quot;"));
        assert!(html.contains("ADD_DATE=\""));
    }

    #[test]
    fn import_urls_deduplicates_and_skips_invalid() {
        let store = BookmarkStore::open(None);
        store
            .add("https://existing.example", "Existing", None)
            .unwrap();

        let batch = vec![
            ("https://existing.example/".to_owned(), "Dup".to_owned()),
            ("https://one.example".to_owned(), "One".to_owned()),
            ("invalid-url".to_owned(), "Bad".to_owned()),
            ("https://one.example/".to_owned(), "Dup in batch".to_owned()),
            ("https://two.example".to_owned(), String::new()),
        ];

        let imported = store.import_urls(&batch).expect("bulk import succeeds");
        assert_eq!(imported, 2);

        let entries = store.entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].url, "https://one.example/");
        assert_eq!(entries[1].title, "One");
        assert_eq!(entries[2].url, "https://two.example/");
        assert_eq!(entries[2].title, "two.example");
    }

    #[test]
    fn corrupt_redb_falls_back_to_memory_without_overwriting_disk() {
        let dir = TestDir::new("corrupt-db");
        let db_path = dir.path().join(REDB_FILE_NAME);
        let garbage = b"not a valid redb database file";
        std::fs::write(&db_path, garbage).unwrap();

        let store = BookmarkStore::open(Some(dir.path()));
        assert!(store.entries().is_empty());
        assert!(
            store
                .add("https://fallback.example", "Fallback", None)
                .unwrap()
        );
        assert!(store.is_bookmarked("https://fallback.example"));

        // Corrupt on-disk file must not be destroyed or silently overwritten.
        assert_eq!(std::fs::read(&db_path).unwrap(), garbage);
    }
}
