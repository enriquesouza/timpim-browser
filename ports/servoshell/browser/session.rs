/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): pure-Rust session persistence and recently-closed tab stack.
//!
//! Open windows and tabs are persisted atomically to `<config_dir>/session.json`
//! using a sibling temporary file + `fsync` + `rename` so crashes never leave
//! a truncated file. Recently closed tabs are kept in an in-memory bounded ring
//! buffer of [`MAX_CLOSED_TABS`] entries for `Cmd+Shift+T` / `Ctrl+Shift+T`.
//!
//! Privacy invariant: private windows and non-allowlisted or credential-bearing
//! URLs (`about:*`, `data:`, `javascript:`, `blob:`, `view-source:`, embedded
//! `user:pass@` URLs, or invalid URLs) are never written to `session.json` or
//! recorded in `closed_tabs`.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use log::warn;
use serde::{Deserialize, Serialize};
use url::Url;

/// Schema version written into `session.json`.
pub const SESSION_SCHEMA_VERSION: u32 = 1;

/// Maximum number of recently closed tabs kept for undo-close (`Cmd+Shift+T`).
pub const MAX_CLOSED_TABS: usize = 50;

/// Maximum UTF-8 byte length persisted or retained in RAM for a tab title.
pub const MAX_SAVED_TITLE_BYTES: usize = 512;

/// Maximum UTF-8 byte length persisted or retained in RAM for a tab URL.
pub const MAX_SAVED_URL_BYTES: usize = 8 * 1024;

const SESSION_FILENAME: &str = "session.json";

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A single tab persisted inside a [`SavedWindow`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub pinned: bool,
}

/// A browser window and its ordered tabs persisted inside a [`SessionSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWindow {
    pub tabs: Vec<SavedTab>,
    #[serde(default)]
    pub active_tab_index: usize,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

/// A recently closed non-private tab stored in the undo-close stack.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedTab {
    pub url: String,
    pub title: String,
    pub closed_at_ms: u64,
}

/// On-disk JSON envelope stored in `<config_dir>/session.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub version: u32,
    pub saved_at_ms: u64,
    pub windows: Vec<SavedWindow>,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            version: SESSION_SCHEMA_VERSION,
            saved_at_ms: 0,
            windows: Vec::new(),
        }
    }
}

/// Manages atomic session persistence (`session.json`) and the bounded LIFO
/// recently-closed tab stack (`Cmd+Shift+T`).
#[derive(Clone, Debug)]
pub struct SessionStore {
    path: Option<PathBuf>,
    snapshot: SessionSnapshot,
    closed_tabs: VecDeque<ClosedTab>,
}

impl SessionStore {
    /// Load an existing session from `<config_dir>/session.json`, or start
    /// empty when no config directory is given, the file does not exist, or
    /// the stored JSON is corrupt.
    ///
    /// Loaded windows are sanitized through [`is_persistable_url`] so
    /// non-restorable or sensitive URLs can never be restored even from a
    /// hand-edited file.
    pub fn load(config_dir: Option<&Path>) -> Self {
        let path = config_dir.map(|dir| dir.join(SESSION_FILENAME));
        let mut snapshot = SessionSnapshot::default();

        if let Some(ref session_path) = path {
            match fs::read_to_string(session_path) {
                Ok(contents) => match serde_json::from_str::<SessionSnapshot>(&contents) {
                    Ok(parsed) if parsed.version == SESSION_SCHEMA_VERSION => {
                        snapshot = SessionSnapshot {
                            version: SESSION_SCHEMA_VERSION,
                            saved_at_ms: parsed.saved_at_ms,
                            windows: sanitize_windows(parsed.windows),
                        };
                    },
                    Ok(parsed) => {
                        warn!(
                            "Ignoring session file with unsupported schema version {}",
                            parsed.version
                        );
                    },
                    Err(error) => {
                        warn!("Failed to parse session.json, starting with empty session: {error}");
                    },
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                Err(error) => {
                    warn!("Failed to read session.json, starting with empty session: {error}");
                },
            }
        }

        Self {
            path,
            snapshot,
            closed_tabs: VecDeque::new(),
        }
    }

    /// Persist the given non-private windows atomically to `session.json`.
    ///
    /// Non-persistable tabs (`about:blank`, `about:passwords`, `javascript:`,
    /// etc.) are stripped before writing, `active_tab_index` is adjusted to
    /// remain valid, and windows with no remaining tabs are omitted.
    pub fn save_windows(&mut self, windows: Vec<SavedWindow>) -> io::Result<()> {
        let sanitized = sanitize_windows(windows);
        let next_snapshot = SessionSnapshot {
            version: SESSION_SCHEMA_VERSION,
            saved_at_ms: now_unix_ms(),
            windows: sanitized,
        };

        if let Some(ref session_path) = self.path {
            let bytes = serde_json::to_vec(&next_snapshot)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            atomic_write(session_path, &bytes)?;
        }

        self.snapshot = next_snapshot;
        Ok(())
    }

    /// Convenience wrapper over [`Self::save_windows`] that accepts
    /// `(window, is_private)` pairs and drops every private window before
    /// sanitizing and persisting.
    pub fn save_windows_filtering_private(
        &mut self,
        windows: Vec<(SavedWindow, bool)>,
    ) -> io::Result<()> {
        let public_windows = windows
            .into_iter()
            .filter_map(|(window, is_private)| (!is_private).then_some(window))
            .collect();
        self.save_windows(public_windows)
    }

    /// Return the windows currently available to restore.
    pub fn restore_windows(&self) -> &[SavedWindow] {
        &self.snapshot.windows
    }

    /// Return the full in-memory [`SessionSnapshot`].
    pub fn snapshot(&self) -> &SessionSnapshot {
        &self.snapshot
    }

    /// Return the backing `session.json` path, if disk persistence is enabled.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Push a closed tab onto the bounded LIFO undo-close stack.
    ///
    /// Private tabs and non-persistable URLs (`about:blank`, `about:passwords`,
    /// `javascript:`, etc.) are silently ignored. When the buffer is at
    /// [`MAX_CLOSED_TABS`], the oldest entry is evicted.
    pub fn record_closed_tab(&mut self, url: &str, title: &str, is_private: bool) {
        if is_private {
            return;
        }
        let Some(bounded_url) = sanitize_and_bound_url(url) else {
            return;
        };

        if self.closed_tabs.len() >= MAX_CLOSED_TABS {
            self.closed_tabs.pop_front();
        }

        self.closed_tabs.push_back(ClosedTab {
            url: bounded_url.to_owned(),
            title: truncate_utf8_bytes(title, MAX_SAVED_TITLE_BYTES).to_owned(),
            closed_at_ms: now_unix_ms(),
        });
    }

    /// Pop the most recently closed tab (LIFO order for `Cmd+Shift+T`).
    pub fn pop_closed_tab(&mut self) -> Option<ClosedTab> {
        let popped = self.closed_tabs.pop_back();
        if self.closed_tabs.is_empty() && self.closed_tabs.capacity() > 16 {
            self.closed_tabs.shrink_to_fit();
        }
        popped
    }

    /// Return how many closed tabs are currently held in the undo-close stack.
    pub fn closed_tabs_count(&self) -> usize {
        self.closed_tabs.len()
    }

    /// Clear all in-memory session state and recently closed tabs, and delete
    /// `<config_dir>/session.json` if it exists on disk.
    pub fn clear_session(&mut self) -> io::Result<()> {
        self.snapshot = SessionSnapshot::default();
        self.closed_tabs.clear();
        self.closed_tabs.shrink_to_fit();

        if let Some(ref session_path) = self.path {
            match fs::remove_file(session_path) {
                Ok(()) => {},
                Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }
}

/// Return `true` if `url` is allowed to be stored in `session.json` or
/// `closed_tabs`.
///
/// Uses an explicit scheme allowlist after [`Url::parse`]: only `http`/`https`
/// URLs with a host and `file` URLs without embedded username/password
/// credentials or ASCII control characters are persistable. Rejects all
/// `about:`, `data:`, `javascript:`, `blob:`, `view-source:`, other schemes,
/// and invalid URLs.
pub fn is_persistable_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control()) {
        return false;
    }

    let Ok(parsed) = Url::parse(trimmed) else {
        return false;
    };

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }

    match parsed.scheme() {
        "http" | "https" => parsed.has_host(),
        "file" => true,
        _ => false,
    }
}

#[inline]
pub(crate) fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn sanitize_and_bound_url(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    let bounded = truncate_utf8_bytes(trimmed, MAX_SAVED_URL_BYTES);
    is_persistable_url(bounded).then_some(bounded)
}

fn truncate_string_in_place(value: &mut String, max_bytes: usize) {
    if value.len() > max_bytes {
        let len = truncate_utf8_bytes(value, max_bytes).len();
        value.truncate(len);
        value.shrink_to_fit();
    }
}

fn sanitize_windows(windows: Vec<SavedWindow>) -> Vec<SavedWindow> {
    windows.into_iter().filter_map(sanitize_window).collect()
}

fn sanitize_window(window: SavedWindow) -> Option<SavedWindow> {
    let mut filtered_tabs = Vec::with_capacity(window.tabs.len());
    let mut exact_active = None;
    let mut kept_before_active = 0usize;

    for (old_index, mut tab) in window.tabs.into_iter().enumerate() {
        let Some(bounded_url) = sanitize_and_bound_url(&tab.url) else {
            continue;
        };
        if bounded_url.len() != tab.url.len() {
            tab.url = bounded_url.to_owned();
        }
        truncate_string_in_place(&mut tab.title, MAX_SAVED_TITLE_BYTES);

        if old_index == window.active_tab_index {
            exact_active = Some(filtered_tabs.len());
        } else if old_index < window.active_tab_index {
            kept_before_active += 1;
        }

        filtered_tabs.push(tab);
    }

    if filtered_tabs.is_empty() {
        return None;
    }

    let active_tab_index =
        exact_active.unwrap_or_else(|| kept_before_active.min(filtered_tabs.len() - 1));

    Some(SavedWindow {
        tabs: filtered_tabs,
        active_tab_index,
        width: window.width,
        height: window.height,
    })
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Atomically write `bytes` to `path` via a unique sibling temporary file,
/// `sync_all`, and `rename`.
fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(SESSION_FILENAME);
    let pid = std::process::id();
    let mut ensured_parent = false;

    let (tmp_path, mut file) = loop {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !ensured_parent => {
                fs::create_dir_all(parent)?;
                ensured_parent = true;
            },
            Err(error) => return Err(error),
        }
    };

    let write_result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }

    if let Err(error) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "timpim-session-test-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn atomic_save_and_reload_round_trip() {
        let dir = TestDir::new("roundtrip");
        let mut store = SessionStore::load(Some(dir.path()));
        assert!(store.restore_windows().is_empty());

        let windows = vec![
            SavedWindow {
                tabs: vec![
                    SavedTab {
                        url: "https://alugue.io/".to_owned(),
                        title: "Alugue.io".to_owned(),
                        pinned: true,
                    },
                    SavedTab {
                        url: "https://docs.rs/url".to_owned(),
                        title: "url - Rust".to_owned(),
                        pinned: false,
                    },
                ],
                active_tab_index: 1,
                width: Some(1440),
                height: Some(900),
            },
            SavedWindow {
                tabs: vec![SavedTab {
                    url: "https://servo.org/".to_owned(),
                    title: "Servo".to_owned(),
                    pinned: false,
                }],
                active_tab_index: 0,
                width: None,
                height: None,
            },
        ];

        store
            .save_windows(windows.clone())
            .expect("save session.json");

        // Ensure no temporary files were left behind next to session.json.
        let entries: Vec<String> = fs::read_dir(dir.path())
            .expect("read test dir")
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![SESSION_FILENAME.to_owned()]);

        let reloaded = SessionStore::load(Some(dir.path()));
        assert_eq!(reloaded.restore_windows(), windows.as_slice());
        assert_eq!(reloaded.snapshot().version, SESSION_SCHEMA_VERSION);
        assert!(reloaded.snapshot().saved_at_ms > 0);
    }

    #[test]
    fn corrupt_json_recovers_gracefully_and_can_be_overwritten() {
        let dir = TestDir::new("corrupt");
        let session_path = dir.path().join(SESSION_FILENAME);
        fs::write(&session_path, "{ this is not valid json !!!").expect("write corrupt json");

        let mut store = SessionStore::load(Some(dir.path()));
        assert!(store.restore_windows().is_empty());

        // Unsupported future schema version should also recover cleanly.
        fs::write(
            &session_path,
            r#"{"version": 999, "saved_at_ms": 1, "windows": []}"#,
        )
        .expect("write unsupported version");
        let future = SessionStore::load(Some(dir.path()));
        assert!(future.restore_windows().is_empty());

        // Next save heals the corrupt file atomically.
        store
            .save_windows(vec![SavedWindow {
                tabs: vec![SavedTab {
                    url: "https://example.com/".to_owned(),
                    title: "Example".to_owned(),
                    pinned: false,
                }],
                active_tab_index: 0,
                width: Some(1280),
                height: Some(800),
            }])
            .expect("overwrite corrupt file");

        let healed = SessionStore::load(Some(dir.path()));
        assert_eq!(healed.restore_windows().len(), 1);
        assert_eq!(
            healed.restore_windows()[0].tabs[0].url,
            "https://example.com/"
        );
    }

    #[test]
    fn excludes_private_and_sensitive_urls_from_session_and_closed_tabs() {
        let dir = TestDir::new("privacy");
        let mut store = SessionStore::load(Some(dir.path()));

        // Private tabs and blocked URLs must never enter closed_tabs.
        store.record_closed_tab("https://secret.example/", "Secret", true);
        store.record_closed_tab("about:blank", "Blank", false);
        store.record_closed_tab("ABOUT:BLANK#top", "Blank Upper", false);
        store.record_closed_tab("about:passwords", "Passwords", false);
        store.record_closed_tab("About:Passwords?x=1", "Passwords Query", false);
        store.record_closed_tab("javascript:alert(1)", "JS", false);
        store.record_closed_tab("  JavaScript:void(0)", "JS Space", false);
        store.record_closed_tab("java\tscript:alert(1)", "JS Tab", false);
        store.record_closed_tab("blob:https://example.com/1234", "Blob", false);
        store.record_closed_tab("   ", "Empty", false);
        assert_eq!(store.closed_tabs_count(), 0);
        assert!(store.pop_closed_tab().is_none());

        // Private windows and blocked tabs must never reach session.json.
        let windows_with_privacy = vec![
            (
                SavedWindow {
                    tabs: vec![
                        SavedTab {
                            url: "about:blank".to_owned(),
                            title: "Blank".to_owned(),
                            pinned: false,
                        },
                        SavedTab {
                            url: "about:passwords".to_owned(),
                            title: "Passwords".to_owned(),
                            pinned: false,
                        },
                        SavedTab {
                            url: "https://alugue.io/salas".to_owned(),
                            title: "Salas".to_owned(),
                            pinned: false,
                        },
                        SavedTab {
                            url: "javascript:alert(document.cookie)".to_owned(),
                            title: "XSS".to_owned(),
                            pinned: false,
                        },
                        SavedTab {
                            url: "https://rust-lang.org/".to_owned(),
                            title: "Rust".to_owned(),
                            pinned: true,
                        },
                    ],
                    // Originally pointing at `https://rust-lang.org/` (index 4).
                    active_tab_index: 4,
                    width: Some(1200),
                    height: Some(800),
                },
                false,
            ),
            (
                SavedWindow {
                    tabs: vec![SavedTab {
                        url: "https://private-window.example/".to_owned(),
                        title: "Private Window".to_owned(),
                        pinned: false,
                    }],
                    active_tab_index: 0,
                    width: Some(1000),
                    height: Some(700),
                },
                true,
            ),
            (
                // Window containing only non-persistable tabs must be dropped entirely.
                SavedWindow {
                    tabs: vec![SavedTab {
                        url: "about:blank".to_owned(),
                        title: "Only Blank".to_owned(),
                        pinned: false,
                    }],
                    active_tab_index: 0,
                    width: None,
                    height: None,
                },
                false,
            ),
        ];

        store
            .save_windows_filtering_private(windows_with_privacy)
            .expect("save filtered windows");

        let raw_json =
            fs::read_to_string(dir.path().join(SESSION_FILENAME)).expect("read raw session.json");
        assert!(!raw_json.contains("about:blank"));
        assert!(!raw_json.contains("about:passwords"));
        assert!(!raw_json.contains("javascript:"));
        assert!(!raw_json.contains("private-window.example"));

        let reloaded = SessionStore::load(Some(dir.path()));
        assert_eq!(reloaded.restore_windows().len(), 1);
        let win = &reloaded.restore_windows()[0];
        assert_eq!(win.tabs.len(), 2);
        assert_eq!(win.tabs[0].url, "https://alugue.io/salas");
        assert_eq!(win.tabs[1].url, "https://rust-lang.org/");
        // Active tab index shifted from 4 to 1 so it still points at rust-lang.org.
        assert_eq!(win.active_tab_index, 1);
    }

    #[test]
    fn closed_tabs_lifo_order_and_ring_buffer_bound() {
        let mut store = SessionStore::load(None);

        store.record_closed_tab("https://first.example/", "First", false);
        store.record_closed_tab("https://second.example/", "Second", false);
        store.record_closed_tab("https://third.example/", "Third", false);
        assert_eq!(store.closed_tabs_count(), 3);

        assert_eq!(
            store.pop_closed_tab().map(|tab| tab.url),
            Some("https://third.example/".to_owned())
        );
        assert_eq!(
            store.pop_closed_tab().map(|tab| tab.url),
            Some("https://second.example/".to_owned())
        );
        assert_eq!(
            store.pop_closed_tab().map(|tab| tab.url),
            Some("https://first.example/".to_owned())
        );
        assert!(store.pop_closed_tab().is_none());

        // Fill beyond MAX_CLOSED_TABS (50) and verify oldest entries are evicted.
        for i in 1..=60 {
            store.record_closed_tab(
                &format!("https://tab-{i}.example/"),
                &format!("Tab {i}"),
                false,
            );
        }
        assert_eq!(store.closed_tabs_count(), MAX_CLOSED_TABS);

        // Most recent (60) pops first down to 11; tabs 1..=10 were evicted.
        for expected in (11..=60).rev() {
            let popped = store.pop_closed_tab().expect("expected closed tab");
            assert_eq!(popped.url, format!("https://tab-{expected}.example/"));
            assert_eq!(popped.title, format!("Tab {expected}"));
        }
        assert_eq!(store.closed_tabs_count(), 0);
        assert!(store.pop_closed_tab().is_none());
    }

    #[test]
    fn clear_session_removes_disk_file_and_memory_state() {
        let dir = TestDir::new("clear");
        let mut store = SessionStore::load(Some(dir.path()));

        store
            .save_windows(vec![SavedWindow {
                tabs: vec![SavedTab {
                    url: "https://example.com/".to_owned(),
                    title: "Example".to_owned(),
                    pinned: false,
                }],
                active_tab_index: 0,
                width: None,
                height: None,
            }])
            .expect("save session");
        store.record_closed_tab("https://closed.example/", "Closed", false);

        assert!(dir.path().join(SESSION_FILENAME).exists());
        assert_eq!(store.restore_windows().len(), 1);
        assert_eq!(store.closed_tabs_count(), 1);

        store.clear_session().expect("clear session");
        assert!(!dir.path().join(SESSION_FILENAME).exists());
        assert!(store.restore_windows().is_empty());
        assert_eq!(store.closed_tabs_count(), 0);

        // Clearing an already-cleared session is idempotent.
        store.clear_session().expect("second clear is ok");
    }

    #[test]
    fn allowlist_rejects_disallowed_schemes_credentials_and_invalid_urls() {
        // Allowed schemes
        assert!(is_persistable_url("https://alugue.io/salas"));
        assert!(is_persistable_url("http://localhost:8080/health"));
        assert!(is_persistable_url("  file:///tmp/page.html  "));

        // Rejected schemes, credentials, control chars, and invalid URLs
        for blocked in [
            "",
            "   ",
            "not-a-url",
            "https://",
            "about:blank",
            "about:crash",
            "about:newtab",
            "about:passwords",
            "data:text/html,<h1>Hi</h1>",
            "javascript:alert(1)",
            "blob:https://example.com/1234",
            "view-source:https://example.com/",
            "view-source:about:passwords",
            "ftp://example.com/file.zip",
            "https://user:pass@example.com/secret",
            "https://token@example.com/api",
            "https://:pass@example.com/",
            "https://example.com/\nfoo",
        ] {
            assert!(
                !is_persistable_url(blocked),
                "expected {blocked:?} to be rejected"
            );
        }
    }

    #[test]
    fn atomic_write_retries_past_existing_temp_file() {
        let dir = TestDir::new("atomic-retry");
        let target = dir.path().join(SESSION_FILENAME);
        let pid = std::process::id();

        // Pre-create the next several temp paths that `atomic_write` could try
        // to simulate stale files left behind by a recycled PID.
        let base_seq = TEMP_FILE_COUNTER.load(Ordering::Relaxed);
        for offset in 0..4 {
            let stale = dir.path().join(format!(
                ".{SESSION_FILENAME}.{pid}.{}.tmp",
                base_seq + offset
            ));
            fs::write(&stale, b"stale").expect("create stale temp file");
        }

        atomic_write(&target, br#"{"ok":true}"#).expect("atomic write should skip stale temp");
        assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"ok":true}"#);
    }

    #[test]
    fn truncates_oversized_titles_and_urls_and_writes_compact_json() {
        let dir = TestDir::new("truncate-bounds");
        let mut store = SessionStore::load(Some(dir.path()));

        let huge_title = "é".repeat(1000); // 2000 UTF-8 bytes
        let huge_url = format!("https://example.com/{}", "a".repeat(20_000));

        store.record_closed_tab(&huge_url, &huge_title, false);
        let closed = store.pop_closed_tab().expect("closed tab recorded");
        assert!(closed.title.len() <= MAX_SAVED_TITLE_BYTES);
        assert!(closed.url.len() <= MAX_SAVED_URL_BYTES);

        store
            .save_windows(vec![SavedWindow {
                tabs: vec![SavedTab {
                    url: huge_url,
                    title: huge_title,
                    pinned: false,
                }],
                active_tab_index: 0,
                width: None,
                height: None,
            }])
            .expect("save bounded session");

        let raw = fs::read_to_string(dir.path().join(SESSION_FILENAME)).unwrap();
        assert!(!raw.contains('\n'), "session.json should use compact JSON");

        let reloaded = SessionStore::load(Some(dir.path()));
        let tab = &reloaded.restore_windows()[0].tabs[0];
        assert!(tab.title.len() <= MAX_SAVED_TITLE_BYTES);
        assert!(tab.url.len() <= MAX_SAVED_URL_BYTES);
    }
}
