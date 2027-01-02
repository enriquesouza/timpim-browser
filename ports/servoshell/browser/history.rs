/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust browsing history storage and omnibox frecency ranking backed by [`redb`].
//!
//! History lives in `<config_dir>/history.redb` (with an automatic in-memory fallback
//! when `config_dir` is `None` or the on-disk database cannot be opened). Visits from
//! private browsing windows (`is_private == true`) and non-navigable internal/inline
//! schemes (`about:`, `data:`, `javascript:`, `blob:`, `view-source:`) are strictly
//! ignored and never touch the database, and embedded URL credentials are stripped
//! before storing.

use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{error, warn};
use redb::{
    ConcurrencyMode, Database, DatabaseError, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, StorageError, TableDefinition,
};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use url::Url;

use super::bookmarks::BookmarkEntry;

/// Name of the redb database file inside `<config_dir>`.
const REDB_FILE_NAME: &str = "history.redb";
/// Bounded cache cap (2 MiB) so the store never claims redb's 1 GiB default.
const CACHE_SIZE: usize = 2 * 1024 * 1024;
/// Maximum number of unique URLs retained in `history.redb` (oldest pruned on overflow).
pub const MAX_HISTORY_ENTRIES: usize = 20_000;

/// Primary table mapping normalized URL string -> JSON-encoded [`HistoryEntry`].
const HISTORY_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("history");

/// Half-life scale (72 hours) for recency decay in omnibox frecency ranking.
const RECENCY_HALF_LIFE_HOURS: f64 = 72.0;
const MS_PER_HOUR: f64 = 3_600_000.0;

/// Match-tier base scores guaranteeing: prefix match > host match > title/substring match.
const TIER_PREFIX_BASE: f64 = 1000.0;
const TIER_HOST_BASE: f64 = 600.0;
const TIER_TITLE_PREFIX_BASE: f64 = 260.0;
const TIER_TITLE_SUBSTRING_BASE: f64 = 230.0;
const TIER_URL_SUBSTRING_BASE: f64 = 200.0;

/// Maximum frecency weight components (sum < 235.0 so tiers never invert).
const VISIT_WEIGHT_MAX: f64 = 120.0;
const RECENCY_WEIGHT_MAX: f64 = 80.0;
const BOOKMARK_BONUS: f64 = 35.0;

/// One visited URL tracked in browsing history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub visit_count: u64,
    pub last_visited_ms: u64,
    pub first_visited_ms: u64,
}

/// Ranked omnibox autocomplete candidate combining history and bookmarks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OmniboxSuggestion {
    pub url: String,
    pub title: String,
    pub score: f64,
    pub is_bookmark: bool,
}

/// Persistent (or in-memory) browsing history store backed by [`redb::Database`].
pub struct HistoryStore {
    db: Option<Database>,
}

impl HistoryStore {
    /// Open (or create) the history store inside `config_dir`.
    ///
    /// - When `config_dir` is `None`, opens an ephemeral in-memory `redb` database.
    /// - When `config_dir` is `Some(dir)`, opens `<dir>/history.redb`.
    /// - If the on-disk database cannot be opened, logs an error and falls back
    ///   to an in-memory database without overwriting the file on disk.
    pub fn open(config_dir: Option<&Path>) -> Self {
        let db = match config_dir {
            Some(dir) => match open_or_create_on_disk(dir) {
                Ok(db) => Some(db),
                Err(error) => {
                    error!(
                        "Could not open history database in {}: {error}; \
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

    /// Record a navigation visit to `url`.
    ///
    /// Strictly skips recording when `is_private` is `true` or when `url` is
    /// invalid or uses a non-recordable scheme (`about:`, `data:`, `javascript:`,
    /// `blob:`, `view-source:`), and strips any embedded URL credentials.
    pub fn record_visit(&self, url: &str, title: &str, is_private: bool) {
        self.record_visit_at(url, title, is_private, unix_now_ms());
    }

    /// Update the stored page title for an existing history entry.
    ///
    /// Strictly skips when `is_private` is `true`, when `url` is non-recordable,
    /// when `title` is empty/whitespace, or when `url` has no recorded history entry.
    pub fn update_title(&self, url: &str, title: &str, is_private: bool) {
        if is_private {
            return;
        }
        let trimmed_title = title.trim();
        if trimmed_title.is_empty() {
            return;
        }
        let Some(normalized_url) = recordable_url(url) else {
            return;
        };
        let Some(db) = self.db.as_ref() else {
            return;
        };

        let result = (|| -> io::Result<()> {
            let write_txn = db.begin_write().map_err(redb_error_to_io)?;
            let changed = {
                let mut table = write_txn
                    .open_table(HISTORY_TABLE)
                    .map_err(redb_error_to_io)?;
                let existing = match table
                    .get(normalized_url.as_str())
                    .map_err(redb_error_to_io)?
                {
                    Some(guard) => decode_entry(guard.value())?,
                    None => return Ok(()),
                };
                if existing.title == trimmed_title {
                    false
                } else {
                    let updated = HistoryEntry {
                        title: trimmed_title.to_owned(),
                        ..existing
                    };
                    let encoded = encode_entry(&updated)?;
                    table
                        .insert(normalized_url.as_str(), encoded.as_slice())
                        .map_err(redb_error_to_io)?;
                    true
                }
            };
            if changed {
                write_txn.commit().map_err(redb_error_to_io)?;
            }
            Ok(())
        })();

        if let Err(error) = result {
            error!("Could not update history title for {normalized_url:?}: {error}");
        }
    }

    /// Return the most recently visited history entries (up to `limit`),
    /// ordered by `last_visited_ms` descending.
    pub fn recent(&self, limit: usize) -> Vec<HistoryEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let mut entries = self.all_entries();
        let cmp = |a: &HistoryEntry, b: &HistoryEntry| {
            b.last_visited_ms
                .cmp(&a.last_visited_ms)
                .then_with(|| b.visit_count.cmp(&a.visit_count))
                .then_with(|| a.url.cmp(&b.url))
        };
        if entries.len() > limit {
            entries.select_nth_unstable_by(limit - 1, cmp);
            entries.truncate(limit);
        }
        entries.sort_by(cmp);
        entries
    }

    /// Search history entries case-insensitively across URL and title.
    ///
    /// An empty query delegates to [`Self::recent`]. Multi-word queries require
    /// every whitespace-separated token to match either URL or title.
    pub fn search(&self, query: &str, limit: usize) -> Vec<HistoryEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.recent(limit);
        }

        let query_lower = trimmed.to_lowercase();
        let tokens: Vec<&str> = query_lower.split_whitespace().collect();
        let now_ms = unix_now_ms();

        let mut scored: Vec<(f64, HistoryEntry)> = self
            .all_entries()
            .into_iter()
            .filter_map(|entry| {
                let tier = match_tier_score(&entry.url, &entry.title, &query_lower, &tokens)?;
                let frecency =
                    frecency_weight(entry.visit_count, entry.last_visited_ms, false, now_ms);
                Some((tier + frecency, entry))
            })
            .collect();

        scored.sort_by(|(score_a, entry_a), (score_b, entry_b)| {
            score_b
                .total_cmp(score_a)
                .then_with(|| entry_b.last_visited_ms.cmp(&entry_a.last_visited_ms))
                .then_with(|| entry_a.url.cmp(&entry_b.url))
        });
        scored
            .into_iter()
            .take(limit)
            .map(|(_, entry)| entry)
            .collect()
    }

    /// Suggest omnibox completions combining browsing history and `bookmarks`.
    ///
    /// Results are deduplicated by normalized URL and ranked by frecency:
    /// `prefix match > host match > title/substring match`, weighted by visit
    /// count, recency, and bookmark status.
    pub fn suggest_omnibox(
        &self,
        query: &str,
        bookmarks: &[BookmarkEntry],
        limit: usize,
    ) -> Vec<OmniboxSuggestion> {
        self.suggest_omnibox_at(query, bookmarks, limit, unix_now_ms())
    }

    /// Delete a single URL from history. Returns `Ok(true)` if an entry existed.
    pub fn delete_url(&self, url: &str) -> io::Result<bool> {
        let Some(normalized_url) = normalize_url(url) else {
            return Ok(false);
        };
        let db = self.require_db()?;
        let write_txn = db.begin_write().map_err(redb_error_to_io)?;
        let removed = {
            let mut table = write_txn
                .open_table(HISTORY_TABLE)
                .map_err(redb_error_to_io)?;
            table
                .remove(normalized_url.as_str())
                .map_err(redb_error_to_io)?
                .is_some()
        };
        if removed {
            write_txn.commit().map_err(redb_error_to_io)?;
        }
        Ok(removed)
    }

    /// Delete all history entries whose `last_visited_ms >= since_ms`.
    ///
    /// Returns the number of entries removed.
    pub fn clear_since(&self, since_ms: u64) -> io::Result<usize> {
        let db = self.require_db()?;
        let write_txn = db.begin_write().map_err(redb_error_to_io)?;
        let mut removed = 0usize;
        {
            let mut table = write_txn
                .open_table(HISTORY_TABLE)
                .map_err(redb_error_to_io)?;
            table
                .retain(|_key, value| {
                    let should_remove = serde_json::from_slice::<HistoryEntry>(value)
                        .map(|entry| entry.last_visited_ms >= since_ms)
                        .unwrap_or(since_ms == 0);
                    if should_remove {
                        removed += 1;
                        false
                    } else {
                        true
                    }
                })
                .map_err(redb_error_to_io)?;
        }
        if removed > 0 {
            write_txn.commit().map_err(redb_error_to_io)?;
        }
        Ok(removed)
    }

    /// Delete every entry in the history store.
    pub fn clear_all(&self) -> io::Result<()> {
        let db = self.require_db()?;
        let write_txn = db.begin_write().map_err(redb_error_to_io)?;
        {
            let mut table = write_txn
                .open_table(HISTORY_TABLE)
                .map_err(redb_error_to_io)?;
            table.retain(|_, _| false).map_err(redb_error_to_io)?;
        }
        write_txn.commit().map_err(redb_error_to_io)?;
        Ok(())
    }

    fn record_visit_at(&self, url: &str, title: &str, is_private: bool, timestamp_ms: u64) {
        self.record_visit_at_with_cap(url, title, is_private, timestamp_ms, MAX_HISTORY_ENTRIES);
    }

    fn record_visit_at_with_cap(
        &self,
        url: &str,
        title: &str,
        is_private: bool,
        timestamp_ms: u64,
        max_entries: usize,
    ) {
        if is_private {
            return;
        }
        let Some(normalized_url) = recordable_url(url) else {
            return;
        };
        let Some(db) = self.db.as_ref() else {
            return;
        };
        let trimmed_title = title.trim();

        let result = (|| -> io::Result<()> {
            let write_txn = db.begin_write().map_err(redb_error_to_io)?;
            {
                let mut table = write_txn
                    .open_table(HISTORY_TABLE)
                    .map_err(redb_error_to_io)?;
                let existing = match table
                    .get(normalized_url.as_str())
                    .map_err(redb_error_to_io)?
                {
                    Some(guard) => serde_json::from_slice::<HistoryEntry>(guard.value()).ok(),
                    None => None,
                };
                let is_new = existing.is_none();
                let entry = match existing {
                    Some(prev) => HistoryEntry {
                        url: normalized_url.clone(),
                        title: if trimmed_title.is_empty() {
                            prev.title
                        } else {
                            trimmed_title.to_owned()
                        },
                        visit_count: prev.visit_count.saturating_add(1),
                        last_visited_ms: timestamp_ms.max(prev.last_visited_ms),
                        first_visited_ms: prev.first_visited_ms,
                    },
                    None => HistoryEntry {
                        url: normalized_url.clone(),
                        title: trimmed_title.to_owned(),
                        visit_count: 1,
                        last_visited_ms: timestamp_ms,
                        first_visited_ms: timestamp_ms,
                    },
                };
                let encoded = encode_entry(&entry)?;
                table
                    .insert(normalized_url.as_str(), encoded.as_slice())
                    .map_err(redb_error_to_io)?;

                if is_new && max_entries > 0 {
                    let current_len =
                        usize::try_from(table.len().map_err(redb_error_to_io)?).unwrap_or(0);
                    if current_len > max_entries {
                        prune_oldest_history_entries(&mut table, current_len - max_entries)?;
                    }
                }
            }
            write_txn.commit().map_err(redb_error_to_io)?;
            Ok(())
        })();

        if let Err(error) = result {
            error!("Could not record history visit for {normalized_url:?}: {error}");
        }
    }

    fn suggest_omnibox_at(
        &self,
        query: &str,
        bookmarks: &[BookmarkEntry],
        limit: usize,
        now_ms: u64,
    ) -> Vec<OmniboxSuggestion> {
        if limit == 0 {
            return Vec::new();
        }

        struct CandidateMeta {
            title: String,
            visit_count: u64,
            last_visited_ms: u64,
            is_bookmark: bool,
        }

        let history_entries = self.all_entries();
        let mut candidates: FxHashMap<String, CandidateMeta> = FxHashMap::with_capacity_and_hasher(
            history_entries.len().saturating_add(bookmarks.len()),
            Default::default(),
        );
        for entry in history_entries {
            candidates.insert(
                entry.url,
                CandidateMeta {
                    title: entry.title,
                    visit_count: entry.visit_count,
                    last_visited_ms: entry.last_visited_ms,
                    is_bookmark: false,
                },
            );
        }

        for bookmark in bookmarks {
            let normalized_url =
                normalize_url(&bookmark.url).unwrap_or_else(|| bookmark.url.clone());
            let bookmark_title = bookmark.title.trim();
            candidates
                .entry(normalized_url)
                .and_modify(|candidate| {
                    candidate.is_bookmark = true;
                    if !bookmark_title.is_empty() {
                        candidate.title = bookmark_title.to_owned();
                    }
                    if candidate.last_visited_ms == 0 {
                        candidate.last_visited_ms = bookmark.created_at_ms;
                    }
                })
                .or_insert_with(|| CandidateMeta {
                    title: bookmark_title.to_owned(),
                    visit_count: 0,
                    last_visited_ms: bookmark.created_at_ms,
                    is_bookmark: true,
                });
        }

        let trimmed = query.trim();
        let query_lower = trimmed.to_lowercase();
        let tokens: Vec<&str> = query_lower.split_whitespace().collect();

        let mut suggestions: Vec<OmniboxSuggestion> = candidates
            .into_iter()
            .filter_map(|(url, candidate)| {
                let tier_score = if tokens.is_empty() {
                    0.0
                } else {
                    match_tier_score(&url, &candidate.title, &query_lower, &tokens)?
                };
                let frecency = frecency_weight(
                    candidate.visit_count,
                    candidate.last_visited_ms,
                    candidate.is_bookmark,
                    now_ms,
                );
                Some(OmniboxSuggestion {
                    url,
                    title: candidate.title,
                    score: tier_score + frecency,
                    is_bookmark: candidate.is_bookmark,
                })
            })
            .collect();

        let cmp = |a: &OmniboxSuggestion, b: &OmniboxSuggestion| {
            b.score.total_cmp(&a.score).then_with(|| a.url.cmp(&b.url))
        };
        if suggestions.len() > limit {
            suggestions.select_nth_unstable_by(limit - 1, cmp);
            suggestions.truncate(limit);
        }
        suggestions.sort_by(cmp);
        suggestions
    }

    fn all_entries(&self) -> Vec<HistoryEntry> {
        let Some(db) = self.db.as_ref() else {
            return Vec::new();
        };
        let result = (|| -> Result<Vec<HistoryEntry>, redb::Error> {
            let read_txn = db.begin_read()?;
            let table = read_txn.open_table(HISTORY_TABLE)?;
            let cap = usize::try_from(table.len().unwrap_or(0)).unwrap_or(0);
            let mut entries = Vec::with_capacity(cap);
            for row in table.iter()? {
                let (key, value) = row?;
                match serde_json::from_slice::<HistoryEntry>(value.value()) {
                    Ok(entry) => entries.push(entry),
                    Err(error) => {
                        warn!(
                            "Skipping corrupt history record for {:?}: {error}",
                            key.value()
                        );
                    },
                }
            }
            Ok(entries)
        })();
        match result {
            Ok(entries) => entries,
            Err(error) => {
                error!("Could not read history entries: {error}");
                Vec::new()
            },
        }
    }

    fn require_db(&self) -> io::Result<&Database> {
        self.db
            .as_ref()
            .ok_or_else(|| io::Error::other("history database is unavailable"))
    }
}

fn prune_oldest_history_entries(
    table: &mut redb::Table<'_, &str, &[u8]>,
    excess: usize,
) -> io::Result<()> {
    if excess == 0 {
        return Ok(());
    }
    if excess == 1 {
        let mut oldest: Option<(u64, u64, String)> = None;
        for row in table.iter().map_err(redb_error_to_io)? {
            let (key, value) = row.map_err(redb_error_to_io)?;
            let (last_ms, first_ms) = serde_json::from_slice::<HistoryEntry>(value.value())
                .map(|e| (e.last_visited_ms, e.first_visited_ms))
                .unwrap_or((0, 0));
            let key_str = key.value();
            let is_older = match &oldest {
                None => true,
                Some((best_last, best_first, best_key)) => {
                    (last_ms, first_ms, key_str) < (*best_last, *best_first, best_key.as_str())
                },
            };
            if is_older {
                oldest = Some((last_ms, first_ms, key_str.to_owned()));
            }
        }
        if let Some((_, _, oldest_key)) = oldest {
            table
                .remove(oldest_key.as_str())
                .map_err(redb_error_to_io)?;
        }
        return Ok(());
    }

    let cap = usize::try_from(table.len().unwrap_or(0)).unwrap_or(0);
    let mut keys_by_age: Vec<(u64, u64, String)> = Vec::with_capacity(cap);
    for row in table.iter().map_err(redb_error_to_io)? {
        let (key, value) = row.map_err(redb_error_to_io)?;
        let (last_ms, first_ms) = serde_json::from_slice::<HistoryEntry>(value.value())
            .map(|e| (e.last_visited_ms, e.first_visited_ms))
            .unwrap_or((0, 0));
        keys_by_age.push((last_ms, first_ms, key.value().to_owned()));
    }
    let to_remove = excess.min(keys_by_age.len());
    if to_remove < keys_by_age.len() {
        keys_by_age.select_nth_unstable(to_remove - 1);
    }
    for (_, _, key) in keys_by_age.into_iter().take(to_remove) {
        table.remove(key.as_str()).map_err(redb_error_to_io)?;
    }
    Ok(())
}

/// Score the match quality between `(url, title)` and a lowercased query.
///
/// Returns `None` if any token in `tokens` fails to match either `url` or `title`.
/// Strictly preserves: prefix match > host match > title/substring match.
fn match_tier_score(url: &str, title: &str, query_lower: &str, tokens: &[&str]) -> Option<f64> {
    if url.is_ascii() && title.is_ascii() && query_lower.is_ascii() {
        if !tokens.iter().all(|&token| {
            ascii_contains_ignore_case(url, token) || ascii_contains_ignore_case(title, token)
        }) {
            return None;
        }

        let without_scheme = strip_scheme(url);
        let without_www = if ascii_starts_with_ignore_case(without_scheme, "www.") {
            &without_scheme[4..]
        } else {
            without_scheme
        };

        if ascii_starts_with_ignore_case(url, query_lower) ||
            ascii_starts_with_ignore_case(without_scheme, query_lower) ||
            ascii_starts_with_ignore_case(without_www, query_lower)
        {
            return Some(TIER_PREFIX_BASE);
        }

        let host = slice_host_from_url(url);
        if !host.is_empty() &&
            (ascii_contains_ignore_case(host, query_lower) ||
                tokens
                    .iter()
                    .all(|&token| ascii_contains_ignore_case(host, token)))
        {
            return Some(TIER_HOST_BASE);
        }

        if ascii_starts_with_ignore_case(title, query_lower) {
            return Some(TIER_TITLE_PREFIX_BASE);
        }
        if ascii_contains_ignore_case(title, query_lower) ||
            tokens
                .iter()
                .all(|&token| ascii_contains_ignore_case(title, token))
        {
            return Some(TIER_TITLE_SUBSTRING_BASE);
        }

        return Some(TIER_URL_SUBSTRING_BASE);
    }

    let url_lower = url.to_lowercase();
    let title_lower = title.to_lowercase();

    if !tokens
        .iter()
        .all(|&token| url_lower.contains(token) || title_lower.contains(token))
    {
        return None;
    }

    let without_scheme = strip_scheme(&url_lower);
    let without_www = without_scheme
        .strip_prefix("www.")
        .unwrap_or(without_scheme);

    if url_lower.starts_with(query_lower) ||
        without_scheme.starts_with(query_lower) ||
        without_www.starts_with(query_lower)
    {
        return Some(TIER_PREFIX_BASE);
    }

    let host_lower = slice_host_from_url(&url_lower);
    if !host_lower.is_empty() &&
        (host_lower.contains(query_lower) ||
            tokens.iter().all(|&token| host_lower.contains(token)))
    {
        return Some(TIER_HOST_BASE);
    }

    if title_lower.starts_with(query_lower) {
        return Some(TIER_TITLE_PREFIX_BASE);
    }
    if title_lower.contains(query_lower) || tokens.iter().all(|&token| title_lower.contains(token))
    {
        return Some(TIER_TITLE_SUBSTRING_BASE);
    }

    Some(TIER_URL_SUBSTRING_BASE)
}

#[inline]
fn slice_host_from_url(url: &str) -> &str {
    let Some((_, after_scheme)) = url.split_once("://") else {
        return "";
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.is_empty() {
        return "";
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.starts_with('[') {
        if let Some(close) = host_port.find(']') {
            return &host_port[..=close];
        }
        return host_port;
    }
    host_port
        .split_once(':')
        .map(|(host, _)| host)
        .unwrap_or(host_port)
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

/// Compute a bounded frecency weight combining visit count, recency decay, and
/// bookmark status. Always finite and strictly less than 235.0 so tier ordering
/// (`prefix > host > title/substring`) is preserved.
#[inline]
fn frecency_weight(visit_count: u64, last_visited_ms: u64, is_bookmark: bool, now_ms: u64) -> f64 {
    let visit_ln = (visit_count as f64).ln_1p();
    let visit_norm = visit_ln / (visit_ln + 3.0);
    let visit_score = VISIT_WEIGHT_MAX * visit_norm;

    let recency_score = if last_visited_ms == 0 {
        0.0
    } else {
        let age_hours = now_ms.saturating_sub(last_visited_ms) as f64 / MS_PER_HOUR;
        let decay = 1.0 / (1.0 + (age_hours / RECENCY_HALF_LIFE_HOURS));
        RECENCY_WEIGHT_MAX * decay
    };

    let bookmark_score = if is_bookmark { BOOKMARK_BONUS } else { 0.0 };
    visit_score + recency_score + bookmark_score
}

fn strip_scheme(url_lower: &str) -> &str {
    url_lower
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url_lower)
}

fn open_or_create_on_disk(config_dir: &Path) -> Result<Database, redb::Error> {
    std::fs::create_dir_all(config_dir)?;
    let db_path = config_dir.join(REDB_FILE_NAME);

    if has_usable_file(&db_path) {
        return open_existing_redb(&db_path);
    }

    if std::fs::metadata(&db_path).is_ok_and(|metadata| metadata.len() == 0) {
        let _ = std::fs::remove_file(&db_path);
    }
    create_new_redb(&db_path)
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
    let has_table = read_txn.open_table(HISTORY_TABLE).is_ok();
    drop(read_txn);
    if has_table {
        return Ok(());
    }

    let write_txn = db.begin_write()?;
    {
        write_txn.open_table(HISTORY_TABLE)?;
    }
    write_txn.commit()?;
    Ok(())
}

fn has_usable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0)
}

fn strip_credentials(parsed: &mut Url) -> bool {
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("");
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(None);
    }
    parsed.username().is_empty() && parsed.password().is_none()
}

fn normalize_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parsed = Url::parse(trimmed).ok()?;
    if !strip_credentials(&mut parsed) {
        return None;
    }
    Some(parsed.to_string())
}

/// Normalize `raw` if it is a valid URL eligible for browsing history.
///
/// Rejects `about:`, `data:`, `javascript:`, `blob:`, and `view-source:` schemes,
/// and strips embedded username/password credentials before storing.
fn recordable_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parsed = Url::parse(trimmed).ok()?;
    if matches!(
        parsed.scheme(),
        "about" | "data" | "javascript" | "blob" | "view-source"
    ) {
        return None;
    }
    if !strip_credentials(&mut parsed) {
        return None;
    }
    Some(parsed.to_string())
}

fn encode_entry(entry: &HistoryEntry) -> io::Result<Vec<u8>> {
    serde_json::to_vec(entry).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn decode_entry(bytes: &[u8]) -> io::Result<HistoryEntry> {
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
    use std::sync::atomic::{AtomicU64, Ordering};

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
                "servoshell-history-test-{label}-{}-{unique}-{nanos}",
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

    fn make_bookmark(id: u64, url: &str, title: &str, created_at_ms: u64) -> BookmarkEntry {
        BookmarkEntry {
            id,
            url: url.to_owned(),
            title: title.to_owned(),
            folder: "Bookmarks Bar".to_owned(),
            created_at_ms,
            position: id.saturating_sub(1),
        }
    }

    #[test]
    fn skips_private_visits_and_non_recordable_schemes() {
        let store = HistoryStore::open(None);

        store.record_visit("https://secret.example", "Secret", true);
        store.record_visit("about:blank", "Blank", false);
        store.record_visit("ABOUT:passwords", "Passwords", false);
        store.record_visit("data:text/html,<h1>Hi</h1>", "Inline", false);
        store.record_visit("javascript:alert(1)", "JS", false);
        store.record_visit("blob:https://example.com/1234", "Blob", false);
        store.record_visit("view-source:about:passwords", "View Source", false);
        store.record_visit(
            "VIEW-SOURCE:https://example.com/",
            "View Source Upper",
            false,
        );
        store.record_visit("not-a-url", "Invalid", false);

        assert!(store.recent(50).is_empty());

        // Embedded credentials must be stripped before storing in history or omnibox.
        store.record_visit(
            "https://alice:s3cr3t@cred.example/dashboard?tab=1",
            "Dashboard",
            false,
        );
        store.update_title(
            "https://alice:s3cr3t@cred.example/dashboard?tab=1",
            "Updated Dashboard",
            false,
        );
        store.record_visit("https://token-only@token.example/api", "API", false);

        let recent = store.recent(10);
        assert_eq!(recent.len(), 2);
        for entry in &recent {
            assert!(!entry.url.contains("alice"));
            assert!(!entry.url.contains("s3cr3t"));
            assert!(!entry.url.contains("token-only"));
        }
        assert!(recent.iter().any(|entry| {
            entry.url == "https://cred.example/dashboard?tab=1" &&
                entry.title == "Updated Dashboard"
        }));
        assert!(
            recent
                .iter()
                .any(|entry| entry.url == "https://token.example/api")
        );
        let suggestions = store.suggest_omnibox("cred.example", &[], 5);
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].url, "https://cred.example/dashboard?tab=1");
        assert!(
            store
                .delete_url("https://alice:s3cr3t@cred.example/dashboard?tab=1")
                .unwrap()
        );
        assert!(store.delete_url("https://token.example/api").unwrap());

        store.record_visit("https://public.example", "Public", false);
        // Private title update must never overwrite a public entry's title.
        store.update_title("https://public.example", "Leaked Private Title", true);
        let recent = store.recent(10);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].title, "Public");
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn multi_writer_allows_concurrent_history_handles() {
        let dir = TestDir::new("multi-writer");
        let first = HistoryStore::open(Some(dir.path()));
        first.record_visit_at("https://first.example", "First", false, 1_000);

        let second = HistoryStore::open(Some(dir.path()));
        assert_eq!(second.recent(10).len(), 1);
        second.record_visit_at("https://second.example", "Second", false, 2_000);

        let recent = first.recent(10);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].url, "https://second.example/");
        assert_eq!(recent[1].url, "https://first.example/");
    }

    #[test]
    fn tracks_visit_counts_timestamps_and_title_updates() {
        let store = HistoryStore::open(None);

        store.record_visit_at("https://servo.org", "", false, 1_000);
        store.update_title("https://servo.org", "Servo Engine", false);
        store.record_visit_at("https://servo.org/", "", false, 5_000);

        // Updating title for an unvisited URL must not fabricate a visit.
        store.update_title("https://never-visited.example", "Ghost", false);

        let recent = store.recent(10);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].url, "https://servo.org/");
        assert_eq!(recent[0].title, "Servo Engine");
        assert_eq!(recent[0].visit_count, 2);
        assert_eq!(recent[0].first_visited_ms, 1_000);
        assert_eq!(recent[0].last_visited_ms, 5_000);
    }

    #[test]
    fn persists_to_disk_and_supports_delete_clear_since_and_clear_all() {
        let dir = TestDir::new("persist-clear");
        {
            let store = HistoryStore::open(Some(dir.path()));
            store.record_visit_at("https://old.example", "Old", false, 1_000);
            store.record_visit_at("https://mid.example", "Mid", false, 5_000);
            store.record_visit_at("https://new.example", "New", false, 9_000);
        }

        assert!(dir.path().join(REDB_FILE_NAME).exists());

        let reopened = HistoryStore::open(Some(dir.path()));
        let recent = reopened.recent(10);
        assert_eq!(recent.len(), 3);
        assert_eq!(recent[0].url, "https://new.example/");
        assert_eq!(recent[1].url, "https://mid.example/");
        assert_eq!(recent[2].url, "https://old.example/");

        assert!(reopened.delete_url("https://mid.example").unwrap());
        assert!(!reopened.delete_url("https://mid.example").unwrap());
        assert_eq!(reopened.recent(10).len(), 2);

        let removed = reopened.clear_since(5_000).unwrap();
        assert_eq!(removed, 1);
        let remaining = reopened.recent(10);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].url, "https://old.example/");

        reopened.clear_all().unwrap();
        assert!(reopened.recent(10).is_empty());
    }

    #[test]
    fn search_filters_by_url_and_title_tokens() {
        let store = HistoryStore::open(None);
        store.record_visit_at(
            "https://doc.rust-lang.org/book",
            "The Rust Book",
            false,
            2_000,
        );
        store.record_visit_at("https://servo.org/blog", "Servo Blog", false, 3_000);

        let matches = store.search("rust book", 10);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].url, "https://doc.rust-lang.org/book");

        let empty_query = store.search("   ", 1);
        assert_eq!(empty_query.len(), 1);
        assert_eq!(empty_query[0].url, "https://servo.org/blog");

        assert!(store.search("rust", 0).is_empty());
    }

    #[test]
    fn suggest_omnibox_ranks_prefix_over_host_over_title_and_deduplicates() {
        let store = HistoryStore::open(None);
        let now_ms = 1_700_000_000_000u64;

        // Tier 3 (title match only) with very high visit count.
        for i in 0..20 {
            store.record_visit_at(
                "https://news.example/article",
                "Rust Compiler Deep Dive",
                false,
                now_ms - i * 1_000,
            );
        }
        // Tier 2 (host substring match, not prefix) with medium visits.
        for i in 0..5 {
            store.record_visit_at(
                "https://docs.rust-lang.org/std",
                "Standard Library",
                false,
                now_ms - i * 1_000,
            );
        }
        // Tier 1 (URL prefix match after scheme) with 1 visit.
        store.record_visit_at("https://rust-lang.org", "Rust Home", false, now_ms - 60_000);

        // Bookmark overlapping an existing history URL + a bookmark-only URL.
        let bookmarks = vec![
            make_bookmark(
                1,
                "https://rust-lang.org",
                "Rust Official",
                now_ms - 120_000,
            ),
            make_bookmark(2, "https://rustup.rs", "Rustup Installer", now_ms - 10_000),
        ];

        let suggestions = store.suggest_omnibox_at("rust", &bookmarks, 10, now_ms);
        assert_eq!(suggestions.len(), 4);

        // Prefix matches (`rust-lang.org` and `rustup.rs`) must come before host match
        // (`docs.rust-lang.org`), which must come before title-only match (`news.example`).
        let urls: Vec<&str> = suggestions.iter().map(|s| s.url.as_str()).collect();
        assert_eq!(urls[0], "https://rust-lang.org/");
        assert_eq!(urls[1], "https://rustup.rs/");
        assert_eq!(urls[2], "https://docs.rust-lang.org/std");
        assert_eq!(urls[3], "https://news.example/article");

        // Deduplicated bookmark+history URL carries `is_bookmark = true` and bookmark title.
        assert!(suggestions[0].is_bookmark);
        assert_eq!(suggestions[0].title, "Rust Official");
        assert!(suggestions[1].is_bookmark);
        assert!(!suggestions[2].is_bookmark);
        assert!(!suggestions[3].is_bookmark);

        // Strict descending score order.
        for pair in suggestions.windows(2) {
            assert!(pair[0].score >= pair[1].score);
        }
    }

    #[test]
    fn suggest_omnibox_weights_visit_count_and_recency_within_tier() {
        let store = HistoryStore::open(None);
        let now_ms = 1_700_000_000_000u64;
        let one_week_ms = 7 * 24 * 3_600 * 1_000;

        // Same match tier ("ex" prefix): frequent + recent > infrequent + old.
        store.record_visit_at(
            "https://example-old.org",
            "Old",
            false,
            now_ms - one_week_ms,
        );
        store.record_visit_at(
            "https://example-recent.org",
            "Recent",
            false,
            now_ms - 1_000,
        );
        for i in 0..10 {
            store.record_visit_at(
                "https://example-frequent.org",
                "Frequent",
                false,
                now_ms - 1_000 - i,
            );
        }

        let suggestions = store.suggest_omnibox_at("example", &[], 10, now_ms);
        let urls: Vec<&str> = suggestions.iter().map(|s| s.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://example-frequent.org/",
                "https://example-recent.org/",
                "https://example-old.org/",
            ]
        );
    }

    #[test]
    fn suggest_omnibox_empty_query_and_corrupt_disk_fallback() {
        let dir = TestDir::new("corrupt-history");
        let db_path = dir.path().join(REDB_FILE_NAME);
        let garbage = b"not a valid redb database";
        std::fs::write(&db_path, garbage).unwrap();

        let store = HistoryStore::open(Some(dir.path()));
        let now_ms = 1_700_000_000_000u64;
        store.record_visit_at("https://servo.org", "Servo", false, now_ms - 1_000);
        let bookmarks = vec![make_bookmark(
            1,
            "https://rust-lang.org",
            "Rust",
            now_ms - 1_000,
        )];

        let suggestions = store.suggest_omnibox_at("", &bookmarks, 5, now_ms);
        assert_eq!(suggestions.len(), 2);
        assert!(store.suggest_omnibox("", &bookmarks, 0).is_empty());

        // Corrupt on-disk file must remain untouched.
        assert_eq!(std::fs::read(&db_path).unwrap(), garbage);
    }

    #[test]
    fn prunes_oldest_entries_when_cap_exceeded() {
        let store = HistoryStore::open(None);
        assert_eq!(MAX_HISTORY_ENTRIES, 20_000);
        for i in 1..=7u64 {
            store.record_visit_at_with_cap(
                &format!("https://site-{i}.example"),
                &format!("Site {i}"),
                false,
                i * 1_000,
                5,
            );
        }
        // Revisiting an existing URL updates timestamp without exceeding cap.
        store.record_visit_at_with_cap("https://site-3.example", "Site 3", false, 9_000, 5);

        let recent = store.recent(10);
        assert_eq!(recent.len(), 5);
        let urls: Vec<&str> = recent.iter().map(|e| e.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://site-3.example/",
                "https://site-7.example/",
                "https://site-6.example/",
                "https://site-5.example/",
                "https://site-4.example/",
            ]
        );
    }
}
