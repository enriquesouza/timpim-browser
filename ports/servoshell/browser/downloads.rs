/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust streaming Downloads Manager for timpim.
//!
//! Responsibilities:
//! - Safe filename parsing (RFC 6266 / RFC 5987 `Content-Disposition`), sanitization,
//!   collision-free numbering (`report (1).pdf`), and atomic `.timpim.part` reservation
//!   via `OpenOptions::create_new(true)`.
//! - Classification of HTTP responses that should trigger a download (`attachment`
//!   disposition and non-inline binary/archive/installer MIME types).
//! - Background HTTP/HTTPS streaming downloads built on `hyper` + `hyper-rustls` +
//!   `hyper-util` with bounded redirect following (up to 10 hops), scheme validation,
//!   live progress updates, instant cancellation via `AtomicBool` + `Notify`, and
//!   atomic rename on completion (removing `.timpim.part` on cancel or failure).
//! - Atomic history persistence to `<config_dir>/downloads.json`, strictly skipping
//!   persistence for private downloads (`is_private == true`).
//! - Platform file-manager reveal and file-open helpers.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Poll;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Empty};
use hyper::body::{Body as _, Bytes};
use hyper::{HeaderMap, Method, Request, StatusCode, Uri, header};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use log::warn;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc};
use url::Url;

/// Maximum number of HTTP redirects followed for a single download.
const MAX_REDIRECTS: usize = 10;

/// Maximum byte length of a sanitized filename (preserving extension).
const MAX_FILENAME_BYTES: usize = 200;

/// Maximum collision counter attempts (`name (1).ext` .. `name (10000).ext`).
const MAX_COLLISION_ATTEMPTS: u32 = 10_000;

/// Maximum number of finished download history items kept on disk.
const MAX_HISTORY_ITEMS: usize = 1_000;

/// Per-request timeout when waiting for HTTP response headers.
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum idle time waiting for the next body chunk before failing a stalled download.
const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Buffer size for streaming chunks to disk.
const WRITE_BUFFER_BYTES: usize = 64 * 1024;

/// Minimum interval between progress wake callbacks to avoid flooding the UI loop.
const PROGRESS_WAKE_INTERVAL: Duration = Duration::from_millis(50);

/// Suffix appended to in-progress download files before atomic finalization.
const PART_FILE_SUFFIX: &str = ".timpim.part";

/// Atomic counter for unique temporary files during JSON history saves and fallbacks.
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Shared background Tokio runtime used when `start_download` (or background update checks)
/// is called from a non-Tokio thread (such as the desktop `winit` UI event loop).
///
/// Stored in a `Mutex<Option<_>>` so [`shutdown`] can stop the worker threads
/// cleanly before process exit (required on macOS where `deinit(true)` waits
/// until `thread_count == 1`).
static DOWNLOAD_RUNTIME: Mutex<Option<tokio::runtime::Runtime>> = Mutex::new(None);

/// Shared HTTP/HTTPS client tied to [`DOWNLOAD_RUNTIME`]'s lifecycle so TLS root stores
/// and HTTP/2 connection pools are reused across transfers and dropped on [`shutdown`].
static DOWNLOAD_HTTP_CLIENT: Mutex<Option<DownloadHttpClient>> = Mutex::new(None);

type DownloadHttpClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// Unique identifier for a download managed by [`DownloadManager`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DownloadId(pub u64);

/// Lifecycle state of a download.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DownloadState {
    InProgress,
    Completed,
    Failed(String),
    Cancelled,
}

impl DownloadState {
    /// Returns `true` when the download has reached a terminal state.
    pub fn is_finished(&self) -> bool {
        !matches!(self, Self::InProgress)
    }
}

/// Serializable metadata and progress for a single download.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadItem {
    pub id: DownloadId,
    pub url: String,
    pub filename: String,
    pub save_path: PathBuf,
    pub total_bytes: Option<u64>,
    pub received_bytes: u64,
    pub state: DownloadState,
    pub started_at_ms: u64,
    pub completed_at_ms: Option<u64>,
    pub mime_type: Option<String>,
}

impl DownloadItem {
    /// Returns `true` while this download is still actively transferring.
    pub fn is_active(&self) -> bool {
        matches!(self.state, DownloadState::InProgress)
    }

    /// Returns progress in `0.0..=1.0` when the server reported a positive `total_bytes`.
    pub fn progress(&self) -> Option<f32> {
        let total = self.total_bytes.filter(|&bytes| bytes > 0)?;
        Some((self.received_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }
}

/// An atomically reserved `.timpim.part` file paired with its target destination path.
#[derive(Debug)]
pub struct ReservedDownloadFile {
    pub final_path: PathBuf,
    pub part_path: PathBuf,
    pub filename: String,
    pub part_file: File,
}

struct ActiveTransfer {
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
}

struct DownloadEntry {
    item: DownloadItem,
    is_private: bool,
    active: Option<ActiveTransfer>,
}

struct DownloadManagerInner {
    next_id: u64,
    entries: Vec<DownloadEntry>,
    history_path: Option<PathBuf>,
}

impl DownloadManagerInner {
    fn prune_finished_entries(&mut self) {
        let mut public_finished = 0usize;
        let mut private_finished = 0usize;
        for entry in &self.entries {
            if entry.item.state.is_finished() {
                if entry.is_private {
                    private_finished += 1;
                } else {
                    public_finished += 1;
                }
            }
        }

        let mut drop_public = public_finished.saturating_sub(MAX_HISTORY_ITEMS);
        let mut drop_private = private_finished.saturating_sub(MAX_HISTORY_ITEMS);
        if drop_public == 0 && drop_private == 0 {
            return;
        }

        self.entries.retain(|entry| {
            if !entry.item.state.is_finished() {
                return true;
            }
            if entry.is_private {
                if drop_private > 0 {
                    drop_private -= 1;
                    return false;
                }
            } else if drop_public > 0 {
                drop_public -= 1;
                return false;
            }
            true
        });

        if self.entries.capacity() > MAX_HISTORY_ITEMS * 2 &&
            self.entries.len().saturating_mul(4) < self.entries.capacity()
        {
            self.entries.shrink_to(MAX_HISTORY_ITEMS);
        }
    }

    fn count_active(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.item.is_active())
            .count()
    }
}

/// Thread-safe streaming download manager with atomic JSON history persistence.
#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<Mutex<DownloadManagerInner>>,
    active_count: Arc<AtomicUsize>,
    /// Serializes disk writes so concurrent updates can never overwrite newer state.
    /// Lock ordering invariant: ALWAYS acquire `persist_lock` before `inner`.
    persist_lock: Arc<Mutex<()>>,
}

impl DownloadManager {
    /// Opens (or initializes) a `DownloadManager` backed by `<config_dir>/downloads.json`.
    ///
    /// Pass `None` for an in-memory-only manager (e.g. unit tests or ephemeral sessions).
    /// Any `InProgress` items found in a persisted file from a prior crashed session are
    /// reconciled to `DownloadState::Failed("Download interrupted")`.
    pub fn open(config_dir: Option<&Path>) -> Self {
        let history_path = config_dir.map(|dir| dir.join("downloads.json"));
        let mut entries = Vec::new();
        let mut max_id: u64 = 0;

        if let Some(path) = history_path.as_ref() {
            match fs::read_to_string(path) {
                Ok(contents) => match serde_json::from_str::<Vec<DownloadItem>>(&contents) {
                    Ok(items) => {
                        let now = now_epoch_ms();
                        entries.reserve(items.len().min(MAX_HISTORY_ITEMS));
                        for mut item in items {
                            max_id = max_id.max(item.id.0);
                            if matches!(item.state, DownloadState::InProgress) {
                                item.state =
                                    DownloadState::Failed("Download interrupted".to_string());
                                item.completed_at_ms = item.completed_at_ms.or(Some(now));
                            }
                            entries.push(DownloadEntry {
                                item,
                                is_private: false,
                                active: None,
                            });
                        }
                        entries.sort_by_key(|entry| entry.item.id);
                    },
                    Err(err) => {
                        warn!(
                            "Could not parse downloads history {}: {err}; starting empty",
                            path.display()
                        );
                    },
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => {},
                Err(err) => {
                    warn!(
                        "Could not read downloads history {}: {err}; starting empty",
                        path.display()
                    );
                },
            }
        }

        let mut inner = DownloadManagerInner {
            next_id: max_id.saturating_add(1).max(1),
            entries,
            history_path,
        };
        inner.prune_finished_entries();

        Self {
            inner: Arc::new(Mutex::new(inner)),
            active_count: Arc::new(AtomicUsize::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Creates an in-memory `DownloadManager` that never reads or writes `downloads.json`.
    pub fn in_memory() -> Self {
        Self::open(None)
    }

    /// Returns the configured `<config_dir>/downloads.json` path, if any.
    pub fn history_path(&self) -> Option<PathBuf> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.history_path.clone()
    }

    /// Starts a background streaming HTTP/HTTPS download and immediately returns its [`DownloadId`].
    ///
    /// Precedence for the final filename:
    /// 1. Explicit non-empty `suggested_filename` (e.g. `<a download="...">` or user Save As).
    /// 2. Server `Content-Disposition` filename (`filename*` RFC 5987, then `filename`).
    /// 3. Last non-empty path segment of the final URL (after redirects), then original URL.
    /// 4. `"download"` fallback.
    ///
    /// When `is_private == true`, the download is tracked in memory for the current session
    /// only and is never written to `<config_dir>/downloads.json`.
    pub fn start_download(
        &self,
        url: Url,
        suggested_filename: Option<String>,
        downloads_dir: PathBuf,
        is_private: bool,
        wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> DownloadId {
        let now = now_epoch_ms();
        let initial_raw_name = suggested_filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| filename_from_url(&url))
            .unwrap_or_else(|| "download".to_string());
        let initial_filename = sanitize_filename(&initial_raw_name);
        let initial_save_path = unique_destination_path(&downloads_dir, &initial_filename);

        let scheme_error = if !is_allowed_scheme(url.scheme()) {
            Some(format!("Unsupported URL scheme: {}", url.scheme()))
        } else {
            None
        };

        let active_handles = if scheme_error.is_none() {
            Some((Arc::new(AtomicBool::new(false)), Arc::new(Notify::new())))
        } else {
            None
        };

        let (id, state) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let id = DownloadId(inner.next_id);
            inner.next_id = inner.next_id.saturating_add(1);

            let (state, completed_at_ms) = match scheme_error {
                Some(reason) => (DownloadState::Failed(reason), Some(now)),
                None => (DownloadState::InProgress, None),
            };

            let item = DownloadItem {
                id,
                url: url.to_string(),
                filename: initial_filename,
                save_path: initial_save_path,
                total_bytes: None,
                received_bytes: 0,
                state: state.clone(),
                started_at_ms: now,
                completed_at_ms,
                mime_type: None,
            };

            let active =
                active_handles
                    .as_ref()
                    .map(|(cancel_flag, cancel_notify)| ActiveTransfer {
                        cancel_flag: cancel_flag.clone(),
                        cancel_notify: cancel_notify.clone(),
                    });

            inner.entries.push(DownloadEntry {
                item,
                is_private,
                active,
            });
            inner.prune_finished_entries();
            self.active_count
                .store(inner.count_active(), Ordering::Release);
            (id, state)
        };

        if !is_private {
            self.persist_now();
        }
        invoke_wake(&wake_cb);

        let Some((cancel_flag, cancel_notify)) = active_handles else {
            return id;
        };
        if state.is_finished() {
            return id;
        }

        let manager = self.clone();
        let spawn_result = spawn_download_future(async move {
            manager
                .run_download_task(
                    id,
                    url,
                    suggested_filename,
                    downloads_dir,
                    is_private,
                    cancel_flag,
                    cancel_notify,
                    wake_cb,
                )
                .await;
        });

        if let Err(err) = spawn_result {
            self.mark_terminal(id, DownloadState::Failed(err), is_private);
        }

        id
    }

    /// Cancels an active download, interrupting its network stream and deleting its `.timpim.part` file.
    ///
    /// Calling `cancel` on an unknown or already-finished download is a safe no-op.
    pub fn cancel(&self, id: DownloadId) {
        let (changed, should_persist) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner.entries.iter_mut().find(|entry| entry.item.id == id) else {
                return;
            };
            if !entry.item.is_active() {
                return;
            }
            if let Some(active) = entry.active.take() {
                active.cancel_flag.store(true, Ordering::Release);
                active.cancel_notify.notify_waiters();
            }
            entry.item.state = DownloadState::Cancelled;
            entry.item.completed_at_ms = Some(now_epoch_ms());
            let should_persist = !entry.is_private;
            inner.prune_finished_entries();
            self.active_count
                .store(inner.count_active(), Ordering::Release);
            (true, should_persist)
        };

        if changed && should_persist {
            self.persist_now();
        }
    }

    /// Returns a snapshot of all tracked downloads, ordered newest-first.
    pub fn list(&self) -> Vec<DownloadItem> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .entries
            .iter()
            .rev()
            .map(|entry| entry.item.clone())
            .collect()
    }

    /// Returns a snapshot of a single download by ID, if present.
    pub fn get(&self, id: DownloadId) -> Option<DownloadItem> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .entries
            .binary_search_by_key(&id, |entry| entry.item.id)
            .ok()
            .map(|idx| inner.entries[idx].item.clone())
    }

    /// Returns the number of currently active (`InProgress`) downloads.
    #[inline]
    pub fn active_count(&self) -> usize {
        self.active_count.load(Ordering::Acquire)
    }

    /// Removes all finished (`Completed`, `Failed`, `Cancelled`) entries while keeping
    /// active `InProgress` downloads intact.
    pub fn clear_finished(&self) {
        let should_persist = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let had_non_private_finished = inner
                .entries
                .iter()
                .any(|entry| !entry.is_private && entry.item.state.is_finished());
            inner
                .entries
                .retain(|entry| !entry.item.state.is_finished());
            if inner.entries.capacity() > 32 {
                inner.entries.shrink_to_fit();
            }
            self.active_count
                .store(inner.count_active(), Ordering::Release);
            had_non_private_finished
        };

        if should_persist {
            self.persist_now();
        }
    }

    /// Removes a download entry by ID. If it is currently `InProgress`, it is cancelled first
    /// so its network transfer stops and its `.timpim.part` file is cleaned up.
    pub fn remove(&self, id: DownloadId) {
        let should_persist = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Ok(pos) = inner
                .entries
                .binary_search_by_key(&id, |entry| entry.item.id)
            else {
                return;
            };
            let mut entry = inner.entries.remove(pos);
            if entry.item.is_active() &&
                let Some(active) = entry.active.take()
            {
                active.cancel_flag.store(true, Ordering::Release);
                active.cancel_notify.notify_waiters();
            }
            if inner.entries.is_empty() && inner.entries.capacity() > 32 {
                inner.entries.shrink_to_fit();
            }
            self.active_count
                .store(inner.count_active(), Ordering::Release);
            !entry.is_private
        };

        if should_persist {
            self.persist_now();
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_download_task(
        self,
        id: DownloadId,
        initial_url: Url,
        suggested_filename: Option<String>,
        downloads_dir: PathBuf,
        is_private: bool,
        cancel_flag: Arc<AtomicBool>,
        cancel_notify: Arc<Notify>,
        wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let outcome = self
            .execute_streaming_download(
                id,
                initial_url,
                suggested_filename,
                downloads_dir,
                &cancel_flag,
                &cancel_notify,
                &wake_cb,
            )
            .await;

        match outcome {
            DownloadOutcome::Completed {
                final_path,
                filename,
                received_bytes,
            } => {
                {
                    let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Ok(idx) = inner.entries.binary_search_by_key(&id, |e| e.item.id) {
                        let entry = &mut inner.entries[idx];
                        entry.active = None;
                        entry.item.save_path = final_path;
                        entry.item.filename = filename;
                        entry.item.received_bytes = received_bytes;
                        if entry.item.total_bytes.is_none() {
                            entry.item.total_bytes = Some(received_bytes);
                        }
                        entry.item.state = DownloadState::Completed;
                        entry.item.completed_at_ms = Some(now_epoch_ms());
                    }
                    inner.prune_finished_entries();
                    self.active_count
                        .store(inner.count_active(), Ordering::Release);
                }
                if !is_private {
                    self.persist_now();
                }
                invoke_wake(&wake_cb);
            },
            DownloadOutcome::Cancelled => {
                self.mark_terminal(id, DownloadState::Cancelled, is_private);
                invoke_wake(&wake_cb);
            },
            DownloadOutcome::Failed(reason) => {
                if cancel_flag.load(Ordering::Acquire) {
                    self.mark_terminal(id, DownloadState::Cancelled, is_private);
                } else {
                    self.mark_terminal(id, DownloadState::Failed(reason), is_private);
                }
                invoke_wake(&wake_cb);
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_streaming_download(
        &self,
        id: DownloadId,
        initial_url: Url,
        suggested_filename: Option<String>,
        downloads_dir: PathBuf,
        cancel_flag: &AtomicBool,
        cancel_notify: &Notify,
        wake_cb: &Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> DownloadOutcome {
        if cancel_flag.load(Ordering::Acquire) {
            return DownloadOutcome::Cancelled;
        }

        let client = match shared_http_client() {
            Ok(client) => client,
            Err(err) => return DownloadOutcome::Failed(err),
        };

        let mut current_url = initial_url.clone();
        let mut redirect_count = 0usize;

        let response = loop {
            if cancel_flag.load(Ordering::Acquire) {
                return DownloadOutcome::Cancelled;
            }
            if !is_allowed_scheme(current_url.scheme()) {
                return DownloadOutcome::Failed(format!(
                    "Unsupported URL scheme: {}",
                    current_url.scheme()
                ));
            }

            let uri: Uri = match current_url.as_str().parse() {
                Ok(uri) => uri,
                Err(err) => return DownloadOutcome::Failed(format!("Invalid download URI: {err}")),
            };

            let req = match Request::builder()
                .method(Method::GET)
                .uri(uri)
                .header(header::USER_AGENT, download_user_agent())
                .header(header::ACCEPT, "*/*")
                .body(Empty::<Bytes>::new())
            {
                Ok(req) => req,
                Err(err) => {
                    return DownloadOutcome::Failed(format!("Failed to build request: {err}"));
                },
            };

            let resp_res = match race_cancel(
                cancel_flag,
                cancel_notify,
                tokio::time::timeout(HEADER_TIMEOUT, client.request(req)),
            )
            .await
            {
                None => return DownloadOutcome::Cancelled,
                Some(Err(_elapsed)) => {
                    return DownloadOutcome::Failed("Connection timed out".to_string());
                },
                Some(Ok(res)) => res,
            };

            let resp = match resp_res {
                Ok(resp) => resp,
                Err(err) => return DownloadOutcome::Failed(format!("Network error: {err}")),
            };

            let status = resp.status();
            if is_redirect_status(status) {
                if redirect_count >= MAX_REDIRECTS {
                    return DownloadOutcome::Failed(format!(
                        "Too many redirects (exceeded {MAX_REDIRECTS})"
                    ));
                }
                let Some(location) = resp
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                else {
                    return DownloadOutcome::Failed(format!(
                        "Redirect response ({}) missing valid Location header",
                        status.as_u16()
                    ));
                };
                let next_url = match current_url.join(location) {
                    Ok(url) => url,
                    Err(err) => {
                        return DownloadOutcome::Failed(format!("Invalid redirect URL: {err}"));
                    },
                };
                if !is_allowed_scheme(next_url.scheme()) {
                    return DownloadOutcome::Failed(format!(
                        "Blocked redirect to unsupported scheme: {}",
                        next_url.scheme()
                    ));
                }
                if is_insecure_redirect_downgrade(current_url.scheme(), next_url.scheme()) {
                    return DownloadOutcome::Failed(
                        "Blocked insecure redirect downgrade from https to http".to_string(),
                    );
                }
                current_url = next_url;
                redirect_count += 1;
                continue;
            }

            if !status.is_success() {
                return DownloadOutcome::Failed(format!("HTTP error {}", status.as_u16()));
            }

            break resp;
        };

        let content_length = parse_content_length(response.headers())
            .or_else(|| response.body().size_hint().exact());
        let mime_type = extract_mime_type(response.headers());
        let cd_filename = response
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_disposition_filename);

        let raw_filename = suggested_filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or(cd_filename)
            .or_else(|| filename_from_url(&current_url))
            .or_else(|| filename_from_url(&initial_url))
            .unwrap_or_else(|| "download".to_string());

        let reserved = match reserve_unique_destination(&downloads_dir, &raw_filename) {
            Ok(reserved) => reserved,
            Err(err) => {
                return DownloadOutcome::Failed(format!("Could not create download file: {err}"));
            },
        };

        let ReservedDownloadFile {
            final_path,
            part_path,
            filename,
            part_file,
        } = reserved;

        // Guard ensures the `.timpim.part` file is deleted on any early exit or panic,
        // unless explicitly disarmed after atomic commit.
        let mut part_guard = PartFileGuard::new(part_path.clone());

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = inner.entries.iter_mut().find(|e| e.item.id == id) {
                entry.item.filename = filename.clone();
                entry.item.save_path = final_path.clone();
                entry.item.total_bytes = content_length;
                entry.item.mime_type = mime_type;
            }
        }
        invoke_wake(wake_cb);

        let (tx, mut rx) = mpsc::channel::<Bytes>(32);
        let writer_handle = tokio::task::spawn_blocking(move || -> io::Result<()> {
            let mut writer = BufWriter::with_capacity(WRITE_BUFFER_BYTES, part_file);
            while let Some(chunk) = rx.blocking_recv() {
                writer.write_all(&chunk)?;
            }
            writer.flush()?;
            let file = writer.into_inner().map_err(|err| err.into_error())?;
            file.sync_data()?;
            Ok(())
        });

        let mut body = response.into_body();
        let mut received_bytes: u64 = 0;
        let mut last_wake_at = Instant::now();
        let mut stream_error: Option<String> = None;
        let mut was_cancelled = false;

        loop {
            if cancel_flag.load(Ordering::Acquire) {
                was_cancelled = true;
                break;
            }

            let next_frame = match race_cancel(
                cancel_flag,
                cancel_notify,
                tokio::time::timeout(CHUNK_IDLE_TIMEOUT, body.frame()),
            )
            .await
            {
                None => {
                    was_cancelled = true;
                    break;
                },
                Some(Err(_elapsed)) => {
                    stream_error = Some(format!(
                        "Download stalled (no data received for {}s)",
                        CHUNK_IDLE_TIMEOUT.as_secs()
                    ));
                    break;
                },
                Some(Ok(frame)) => frame,
            };

            let Some(frame_result) = next_frame else {
                break;
            };

            if cancel_flag.load(Ordering::Acquire) {
                was_cancelled = true;
                break;
            }

            match frame_result {
                Ok(frame) => {
                    let Ok(data) = frame.into_data() else {
                        continue;
                    };
                    if data.is_empty() {
                        continue;
                    }
                    let chunk_len = data.len() as u64;
                    if tx.send(data).await.is_err() {
                        stream_error = Some("Disk writer terminated unexpectedly".to_string());
                        break;
                    }
                    received_bytes = received_bytes.saturating_add(chunk_len);

                    {
                        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if let Ok(idx) = inner.entries.binary_search_by_key(&id, |e| e.item.id) {
                            inner.entries[idx].item.received_bytes = received_bytes;
                        }
                    }

                    if last_wake_at.elapsed() >= PROGRESS_WAKE_INTERVAL {
                        last_wake_at = Instant::now();
                        invoke_wake(wake_cb);
                    }
                },
                Err(err) => {
                    stream_error = Some(format!("Download stream error: {err}"));
                    break;
                },
            }
        }

        // Always close the channel and wait for the writer to release the file handle
        // before attempting to delete or rename `part_path`.
        drop(tx);
        let writer_result = writer_handle.await;

        if was_cancelled || cancel_flag.load(Ordering::Acquire) {
            part_guard.remove_now();
            return DownloadOutcome::Cancelled;
        }

        if let Some(err) = stream_error {
            // Surface concrete disk I/O error if the writer failed before the stream broke.
            let final_err = match writer_result {
                Ok(Err(io_err)) => format!("Disk write error: {io_err}"),
                _ => err,
            };
            part_guard.remove_now();
            return DownloadOutcome::Failed(final_err);
        }

        match writer_result {
            Ok(Ok(())) => {},
            Ok(Err(io_err)) => {
                part_guard.remove_now();
                return DownloadOutcome::Failed(format!("Disk write error: {io_err}"));
            },
            Err(join_err) => {
                part_guard.remove_now();
                return DownloadOutcome::Failed(format!("Disk writer task failed: {join_err}"));
            },
        }

        if cancel_flag.load(Ordering::Acquire) {
            part_guard.remove_now();
            return DownloadOutcome::Cancelled;
        }

        match finalize_part_file(&part_path, &final_path) {
            Ok(committed_path) => {
                part_guard.disarm();
                let committed_filename = committed_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
                    .unwrap_or(filename);
                DownloadOutcome::Completed {
                    final_path: committed_path,
                    filename: committed_filename,
                    received_bytes,
                }
            },
            Err(err) => {
                part_guard.remove_now();
                DownloadOutcome::Failed(format!("Could not finalize downloaded file: {err}"))
            },
        }
    }

    fn mark_terminal(&self, id: DownloadId, state: DownloadState, is_private: bool) {
        let updated = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok(idx) = inner.entries.binary_search_by_key(&id, |e| e.item.id) {
                let entry = &mut inner.entries[idx];
                entry.active = None;
                if !matches!(entry.item.state, DownloadState::Cancelled) ||
                    matches!(state, DownloadState::Cancelled)
                {
                    entry.item.state = state;
                }
                entry.item.completed_at_ms =
                    entry.item.completed_at_ms.or_else(|| Some(now_epoch_ms()));
                inner.prune_finished_entries();
                self.active_count
                    .store(inner.count_active(), Ordering::Release);
                true
            } else {
                false
            }
        };

        if updated && !is_private {
            self.persist_now();
        }
    }

    fn persist_now(&self) {
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (path, mut snapshot) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(path) = inner.history_path.clone() else {
                return;
            };
            let items: Vec<DownloadItem> = inner
                .entries
                .iter()
                .filter(|entry| !entry.is_private)
                .map(|entry| entry.item.clone())
                .collect();
            (path, items)
        };

        // Prune oldest finished entries if history exceeds MAX_HISTORY_ITEMS.
        if snapshot.len() > MAX_HISTORY_ITEMS {
            let excess = snapshot.len() - MAX_HISTORY_ITEMS;
            let mut dropped = 0usize;
            snapshot.retain(|item| {
                if dropped < excess && item.state.is_finished() {
                    dropped += 1;
                    false
                } else {
                    true
                }
            });
        }

        if let Err(err) = atomic_write_json(&path, &snapshot) {
            warn!(
                "Failed to persist downloads history to {}: {err}",
                path.display()
            );
        }
    }
}

enum DownloadOutcome {
    Completed {
        final_path: PathBuf,
        filename: String,
        received_bytes: u64,
    },
    Cancelled,
    Failed(String),
}

struct PartFileGuard {
    path: Option<PathBuf>,
}

impl PartFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }

    fn remove_now(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        self.remove_now();
    }
}

/// Returns the default user downloads directory for the current platform.
pub fn default_downloads_dir() -> PathBuf {
    #[cfg(not(any(target_os = "android", target_env = "ohos")))]
    {
        if let Some(dir) = dirs::download_dir() {
            return dir;
        }
        if let Some(home) = dirs::home_dir() {
            return home.join("Downloads");
        }
    }
    std::env::temp_dir()
}

/// Parses a `Content-Disposition` HTTP header value and extracts the suggested filename.
///
/// Follows RFC 6266 / RFC 5987:
/// - `filename*` (extended parameter with charset/language and percent-encoding, e.g.
///   `filename*=UTF-8''relat%C3%B3rio.pdf`) takes precedence over `filename`.
/// - Supports quoted `filename="..."` (including backslash-escaped quotes and embedded
///   semicolons) and unquoted `filename=...`.
/// - Callers must pass the returned value through [`sanitize_filename`] before using it
///   on the filesystem.
pub fn parse_content_disposition_filename(header: &str) -> Option<String> {
    let mut filename_star: Option<String> = None;
    let mut filename_plain: Option<String> = None;

    for param in split_header_params(header).into_iter().skip(1) {
        let Some((raw_key, raw_val)) = param.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim();

        if key == "filename*" {
            if let Some(decoded) = parse_rfc5987_ext_value(val) &&
                !decoded.trim().is_empty()
            {
                filename_star = Some(decoded);
            }
        } else if key == "filename" && filename_plain.is_none() {
            let parsed = parse_header_param_value(val);
            if !parsed.trim().is_empty() {
                filename_plain = Some(parsed);
            }
        }
    }

    filename_star.or(filename_plain)
}

/// Sanitizes an untrusted filename for safe filesystem storage inside a target directory.
///
/// Guarantees:
/// - Strips directory components and path separators (`/`, `\`).
/// - Removes traversal sequences (`..`), NUL bytes, ASCII/Unicode control characters,
///   Unicode BiDi override characters, and Windows-forbidden punctuation.
/// - Strips leading dots (preventing hidden files like `.env`) and trailing dots/spaces.
/// - Avoids Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`LPT9`).
/// - Falls back to `"download"` if nothing safe remains.
/// - Caps UTF-8 byte length to 200 bytes while preserving the file extension (including
///   compound archive extensions like `.tar.gz`).
pub fn sanitize_filename(raw: &str) -> String {
    // Take the final non-empty path segment after splitting on both Unix and Windows separators
    // so headers like `C:\Users\alice\report.pdf` or `../../etc/passwd` yield only the leaf name.
    let leaf = raw
        .split(['/', '\\'])
        .rev()
        .find(|segment| !segment.trim().is_empty())
        .unwrap_or("");

    let mut cleaned = String::with_capacity(leaf.len().min(MAX_FILENAME_BYTES));
    let mut prev_dot = false;
    for ch in leaf.chars() {
        if ch == '\0' ||
            ch.is_control() ||
            is_bidi_control(ch) ||
            matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
        {
            continue;
        }
        if ch == '.' {
            if prev_dot {
                continue;
            }
            prev_dot = true;
        } else {
            prev_dot = false;
        }
        cleaned.push(ch);
    }

    let trimmed = cleaned
        .trim_matches(|ch: char| ch.is_whitespace() || ch == '.')
        .to_string();

    let mut candidate = if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed
    };

    if is_windows_reserved_name(&candidate) {
        candidate.insert(0, '_');
    }

    if candidate.len() > MAX_FILENAME_BYTES {
        candidate = truncate_filename_preserving_ext(&candidate, MAX_FILENAME_BYTES);
    }

    let final_trimmed = candidate.trim_matches(|ch: char| ch.is_whitespace() || ch == '.');
    if final_trimmed.is_empty() {
        "download".to_string()
    } else if final_trimmed.len() == candidate.len() {
        candidate
    } else {
        final_trimmed.to_string()
    }
}

/// Returns the `.timpim.part` staging path associated with `final_path`.
pub fn part_path_for(final_path: &Path) -> PathBuf {
    let mut os: OsString = final_path.as_os_str().to_os_string();
    os.push(PART_FILE_SUFFIX);
    PathBuf::from(os)
}

/// Computes a collision-free destination path inside `dir` for `filename`.
///
/// If `report.pdf` (or its active `report.pdf.timpim.part`) already exists, tries
/// `report (1).pdf`, `report (2).pdf`, etc., preserving compound extensions such as `.tar.gz`.
pub fn unique_destination_path(dir: &Path, filename: &str) -> PathBuf {
    let clean = sanitize_filename(filename);
    let first = dir.join(&clean);
    if !path_entry_exists(&first) && !path_entry_exists(&part_path_for(&first)) {
        return first;
    }

    let (stem, ext) = split_stem_and_extension(&clean);
    for index in 1..=MAX_COLLISION_ATTEMPTS {
        let numbered = format_numbered_filename(stem, ext, index);
        let candidate = dir.join(&numbered);
        if !path_entry_exists(&candidate) && !path_entry_exists(&part_path_for(&candidate)) {
            return candidate;
        }
    }

    let fallback = format_unique_fallback_filename(stem, ext);
    dir.join(fallback)
}

/// Atomically creates and opens a unique file inside `dir` using `OpenOptions::create_new(true)`.
///
/// Guarantees no TOCTOU race or accidental overwrite of an existing file.
pub fn reserve_unique_file(dir: &Path, filename: &str) -> io::Result<(PathBuf, File)> {
    fs::create_dir_all(dir)?;
    let clean = sanitize_filename(filename);
    let (stem, ext) = split_stem_and_extension(&clean);

    for index in 0..=MAX_COLLISION_ATTEMPTS {
        let candidate_name = if index == 0 {
            clean.clone()
        } else {
            format_numbered_filename(stem, ext, index)
        };
        let candidate_path = dir.join(&candidate_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate_path)
        {
            Ok(file) => return Ok((candidate_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    let fallback_path = dir.join(format_unique_fallback_filename(stem, ext));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&fallback_path)?;
    Ok((fallback_path, file))
}

/// Atomically reserves a unique `.timpim.part` staging file in `dir` via
/// `OpenOptions::create_new(true)`, skipping names where either the final file
/// or an existing `.timpim.part` file is already present.
pub fn reserve_unique_destination(dir: &Path, filename: &str) -> io::Result<ReservedDownloadFile> {
    fs::create_dir_all(dir)?;
    let clean = sanitize_filename(filename);
    let (stem, ext) = split_stem_and_extension(&clean);

    for index in 0..=MAX_COLLISION_ATTEMPTS {
        let candidate_name = if index == 0 {
            clean.clone()
        } else {
            format_numbered_filename(stem, ext, index)
        };
        let final_path = dir.join(&candidate_name);
        if path_entry_exists(&final_path) {
            continue;
        }
        let part_path = part_path_for(&final_path);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)
        {
            Ok(part_file) => {
                // Re-check final_path in case another process finalized it between
                // our existence check and `create_new`.
                if path_entry_exists(&final_path) {
                    drop(part_file);
                    let _ = fs::remove_file(&part_path);
                    continue;
                }
                return Ok(ReservedDownloadFile {
                    final_path,
                    part_path,
                    filename: candidate_name,
                    part_file,
                });
            },
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    let fallback_name = format_unique_fallback_filename(stem, ext);
    let final_path = dir.join(&fallback_name);
    let part_path = part_path_for(&final_path);
    let part_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)?;
    Ok(ReservedDownloadFile {
        final_path,
        part_path,
        filename: fallback_name,
        part_file,
    })
}

/// Decides whether an HTTP navigation response should be downloaded instead of rendered inline.
///
/// Returns `true` when:
/// - `Content-Disposition` starts with `attachment` (RFC 6266), regardless of `Content-Type`.
/// - `Content-Type` is a non-inline binary, archive, installer, package, or document type
///   (`application/octet-stream`, `application/zip`, `application/x-apple-diskimage`,
///   `application/gzip`, `application/x-tar`, `application/pdf`, etc.).
/// - `Content-Type` is missing or not a known inline web type AND `Content-Disposition`
///   specifies a downloadable binary filename extension (`.dmg`, `.pkg`, `.tar.gz`, `.zip`, etc.).
pub fn should_download_response(
    content_disposition: Option<&str>,
    content_type: Option<&str>,
) -> bool {
    if let Some(cd) = content_disposition {
        let disposition = cd
            .split(';')
            .next()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if disposition == "attachment" {
            return true;
        }
    }

    let mime = content_type
        .and_then(|ct| ct.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    if let Some(ref mime) = mime {
        if is_downloadable_mime(mime) {
            return true;
        }
        if is_inline_web_mime(mime) {
            return false;
        }
    }

    if let Some(cd) = content_disposition &&
        let Some(filename) = parse_content_disposition_filename(cd) &&
        has_downloadable_extension(&filename)
    {
        return true;
    }

    false
}

/// Returns `true` if `filename_or_path` ends with a well-known binary/archive/installer extension.
pub fn has_downloadable_extension(filename_or_path: &str) -> bool {
    let lower = filename_or_path.trim().to_ascii_lowercase();
    const COMPOUND_EXTS: &[&str] = &[
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz", ".tar.lz4",
    ];
    if COMPOUND_EXTS.iter().any(|ext| lower.ends_with(ext)) {
        return true;
    }
    let Some((_, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext,
        "dmg" |
            "pkg" |
            "zip" |
            "tgz" |
            "gz" |
            "bz2" |
            "xz" |
            "zst" |
            "tar" |
            "7z" |
            "rar" |
            "exe" |
            "msi" |
            "deb" |
            "rpm" |
            "appimage" |
            "iso" |
            "apk" |
            "jar" |
            "pdf" |
            "doc" |
            "docx" |
            "xls" |
            "xlsx" |
            "ppt" |
            "pptx" |
            "epub" |
            "torrent"
    )
}

/// Convenience helper that checks whether a URL's path ends in a downloadable binary extension.
pub fn should_download_url(url: &Url) -> bool {
    filename_from_url(url)
        .map(|name| has_downloadable_extension(&name))
        .unwrap_or(false)
}

/// Reveals a downloaded file in the platform's native file manager
/// (`/usr/bin/open -R <path>` on macOS, `xdg-open <parent>` on Linux,
/// `explorer /select,<path>` on Windows).
pub fn reveal_in_file_manager(path: &Path) -> io::Result<()> {
    let target = safe_command_path(path);

    #[cfg(target_os = "macos")]
    {
        if target.exists() {
            return run_macos_open(Command::new("/usr/bin/open").arg("-R").arg(&target), "-R");
        }
        if let Some(parent) = target.parent().filter(|parent| parent.exists()) {
            return run_macos_open(Command::new("/usr/bin/open").arg(parent), "parent");
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Path does not exist: {}", path.display()),
        ));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = if target.is_dir() {
            target.as_path()
        } else {
            target.parent().unwrap_or(target.as_path())
        };
        if !dir.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Directory does not exist: {}", dir.display()),
            ));
        }
        return spawn_and_reap(Command::new("xdg-open").arg(dir));
    }

    #[cfg(target_os = "windows")]
    {
        if target.exists() {
            let mut arg = OsString::from("/select,");
            arg.push(&target);
            return spawn_and_reap(Command::new("explorer").arg(arg));
        }
        if let Some(parent) = target.parent().filter(|parent| parent.exists()) {
            return spawn_and_reap(Command::new("explorer").arg(parent));
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Path does not exist: {}", path.display()),
        ));
    }

    #[cfg(not(any(target_os = "macos", unix, target_os = "windows")))]
    {
        let _ = target;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "reveal_in_file_manager is not supported on this platform",
        ))
    }
}

/// Opens a downloaded file with the platform's default application
/// (`/usr/bin/open <path>` on macOS, `xdg-open <path>` on Linux,
/// `explorer <path>` on Windows).
pub fn open_downloaded_file(path: &Path) -> io::Result<()> {
    let target = safe_command_path(path);
    if !target.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Downloaded file does not exist: {}", path.display()),
        ));
    }

    #[cfg(target_os = "macos")]
    {
        return run_macos_open(Command::new("/usr/bin/open").arg(&target), "file");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        return spawn_and_reap(Command::new("xdg-open").arg(&target));
    }

    #[cfg(target_os = "windows")]
    {
        // Invoke explorer.exe directly rather than `cmd /C start` to avoid shell parsing.
        return spawn_and_reap(Command::new("explorer").arg(&target));
    }

    #[cfg(not(any(target_os = "macos", unix, target_os = "windows")))]
    {
        let _ = target;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "open_downloaded_file is not supported on this platform",
        ))
    }
}

/// Shut down the shared background download Tokio runtime (and pooled HTTP client)
/// so its worker threads exit cleanly before process teardown (e.g. macOS `deinit`
/// and cross-platform `App::exiting`).
pub fn shutdown() {
    {
        let mut client_guard = DOWNLOAD_HTTP_CLIENT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = client_guard.take();
    }
    let runtime = {
        let mut guard = DOWNLOAD_RUNTIME
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.take()
    };
    if let Some(runtime) = runtime {
        runtime.shutdown_timeout(Duration::from_secs(2));
    }
}

#[cfg(target_os = "macos")]
fn run_macos_open(cmd: &mut Command, _action_desc: &str) -> io::Result<()> {
    spawn_and_reap(cmd)
}

#[cfg(any(unix, target_os = "windows"))]
fn spawn_and_reap(cmd: &mut Command) -> io::Result<()> {
    let child = Arc::new(Mutex::new(Some(cmd.spawn()?)));
    let child_for_thread = Arc::clone(&child);
    if let Err(err) = std::thread::Builder::new()
        .name("timpim-open-reaper".to_owned())
        .spawn(move || {
            if let Some(mut c) = child_for_thread
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = c.wait();
            }
        })
    {
        warn!("Could not spawn child reaper thread ({err}); waiting synchronously");
        if let Some(mut c) = child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = c.wait();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn shared_http_client() -> Result<DownloadHttpClient, String> {
    let mut guard = DOWNLOAD_HTTP_CLIENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.clone());
    }
    let created = build_http_client()?;
    *guard = Some(created.clone());
    Ok(created)
}

fn build_http_client() -> Result<DownloadHttpClient, String> {
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));

    let https = HttpsConnectorBuilder::new()
        .with_provider_and_webpki_roots(provider)
        .map_err(|err| format!("Failed to initialize TLS connector: {err}"))?
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build();

    Ok(Client::builder(TokioExecutor::new())
        .timer(TokioTimer::new())
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .build(https))
}

pub(crate) fn spawn_background_future<F>(fut: F) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    spawn_download_future(fut)
}

fn spawn_download_future<F>(fut: F) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    let mut guard = DOWNLOAD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        let created = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("timpim-downloads")
            .enable_all()
            .build()
            .map_err(|err| format!("Failed to start download runtime: {err}"))?;
        *guard = Some(created);
    }
    guard
        .as_ref()
        .expect("download runtime initialized above")
        .spawn(fut);
    Ok(())
}

/// Races `fut` against an `AtomicBool` + `Notify` cancellation signal without requiring
/// `tokio/macros`. Returns `None` if cancelled before `fut` completes.
async fn race_cancel<F, T>(cancel_flag: &AtomicBool, cancel_notify: &Notify, fut: F) -> Option<T>
where
    F: Future<Output = T>,
{
    if cancel_flag.load(Ordering::Acquire) {
        return None;
    }

    let mut fut = pin!(fut);
    let mut notified = pin!(cancel_notify.notified());
    // Register waiter before re-checking `cancel_flag` to eliminate lost wakeups.
    let _ = notified.as_mut().enable();
    if cancel_flag.load(Ordering::Acquire) {
        return None;
    }

    std::future::poll_fn(|cx| {
        if cancel_flag.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }
        if let Poll::Ready(value) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(value));
        }
        if notified.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Poll::Pending
    })
    .await
}

fn is_allowed_scheme(scheme: &str) -> bool {
    matches!(scheme, "http" | "https")
}

fn is_insecure_redirect_downgrade(from_scheme: &str, to_scheme: &str) -> bool {
    from_scheme.eq_ignore_ascii_case("https") && to_scheme.eq_ignore_ascii_case("http")
}

/// Returns `true` if any directory entry exists at `path`, including dangling symlinks.
fn path_entry_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY |
            StatusCode::FOUND |
            StatusCode::SEE_OTHER |
            StatusCode::TEMPORARY_REDIRECT |
            StatusCode::PERMANENT_REDIRECT
    )
}

fn download_user_agent() -> &'static str {
    static USER_AGENT: OnceLock<String> = OnceLock::new();
    USER_AGENT
        .get_or_init(|| format!("timpim/{}", crate::TIMPIM_VERSION))
        .as_str()
}

fn parse_content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
}

fn extract_mime_type(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.split(';').next())
        .map(|essence| essence.trim().to_ascii_lowercase())
        .filter(|essence| !essence.is_empty())
}

fn filename_from_url(url: &Url) -> Option<String> {
    let segment = url
        .path_segments()?
        .rev()
        .find(|seg| !seg.trim().is_empty())?;
    let bytes = percent_decode_bytes(segment);
    let decoded = String::from_utf8_lossy(&bytes).trim().to_string();
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

fn invoke_wake(wake_cb: &Option<Arc<dyn Fn() + Send + Sync>>) {
    if let Some(cb) = wake_cb {
        cb();
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| u64::try_from(dur.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Atomically moves `part_path` to `desired_final_path`, never overwriting an existing file.
///
/// Uses `fs::hard_link` + `fs::remove_file` first so an existing file at the destination
/// returns `AlreadyExists` atomically (triggering a ` (N)` suffix bump). Falls back to
/// `fs::rename` on filesystems that do not support hard links (e.g. FAT32 / exFAT).
fn finalize_part_file(part_path: &Path, desired_final_path: &Path) -> io::Result<PathBuf> {
    let dir = desired_final_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let base_name = desired_final_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(sanitize_filename)
        .unwrap_or_else(|| "download".to_string());
    let (stem, ext) = split_stem_and_extension(&base_name);

    for index in 0..=MAX_COLLISION_ATTEMPTS {
        let candidate = if index == 0 {
            desired_final_path.to_path_buf()
        } else {
            dir.join(format_numbered_filename(stem, ext, index))
        };

        match fs::hard_link(part_path, &candidate) {
            Ok(()) => {
                if let Err(err) = fs::remove_file(part_path) {
                    warn!(
                        "Could not remove staging file {} after link: {err}",
                        part_path.display()
                    );
                }
                return Ok(candidate);
            },
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // Hard links may be unsupported on FAT32/exFAT or certain sandboxes.
                if path_entry_exists(&candidate) {
                    continue;
                }
                fs::rename(part_path, &candidate)?;
                return Ok(candidate);
            },
        }
    }

    let fallback = dir.join(format_unique_fallback_filename(stem, ext));
    fs::rename(part_path, &fallback)?;
    Ok(fallback)
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() &&
        !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let json = serde_json::to_string_pretty(value).map_err(io::Error::other)?;
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "downloads history path must name a file",
        )
    })?;

    let (temp_path, mut file) = loop {
        let mut temp_name = file_name.to_os_string();
        temp_name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let temp_path = path.with_file_name(temp_name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp_path) {
            Ok(file) => break (temp_path, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };

    let write_result = (|| -> io::Result<()> {
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    Ok(())
}

/// Ensures relative paths starting with `-` cannot be misinterpreted as CLI flags by `open`/`xdg-open`.
fn safe_command_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    if let Ok(cwd) = std::env::current_dir() {
        return cwd.join(path);
    }
    Path::new(".").join(path)
}

fn split_header_params(header: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in header.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&header[start..idx]);
                start = idx + 1;
            },
            _ => {},
        }
    }
    parts.push(&header[start..]);
    parts
}

fn parse_header_param_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::with_capacity(rest.len());
        let mut escaped = false;
        for ch in rest.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

fn parse_rfc5987_ext_value(raw: &str) -> Option<String> {
    // Some non-compliant servers wrap `filename*` in quotes; accept that gracefully.
    let unquoted = raw
        .trim()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw.trim());

    let (charset, rest) = unquoted.split_once('\'')?;
    let (_language, encoded) = rest.split_once('\'')?;
    if encoded.is_empty() {
        return None;
    }

    let bytes = percent_decode_bytes(encoded);
    let charset_lower = charset.trim().to_ascii_lowercase();
    let decoded = if charset_lower.is_empty() || charset_lower == "utf-8" || charset_lower == "utf8"
    {
        String::from_utf8(bytes)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
    } else if matches!(
        charset_lower.as_str(),
        "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1"
    ) {
        bytes.into_iter().map(char::from).collect()
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };

    Some(decoded)
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' &&
            i + 2 < bytes.len() &&
            let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{200E}' |
            '\u{200F}' |
            '\u{202A}'..='\u{202E}' |
            '\u{2066}'..='\u{2069}'
    )
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    RESERVED
        .iter()
        .any(|candidate| stem.eq_ignore_ascii_case(candidate))
}

/// Splits a sanitized filename into `(stem, ext)` where `ext` includes the leading `.`
/// (preserving known compound archive extensions such as `.tar.gz`).
fn split_stem_and_extension(filename: &str) -> (&str, &str) {
    const COMPOUND_EXTS: &[&str] = &[
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz", ".tar.lz4",
    ];
    for compound in COMPOUND_EXTS {
        if filename.len() > compound.len() {
            let split_at = filename.len() - compound.len();
            if filename.is_char_boundary(split_at) &&
                filename[split_at..].eq_ignore_ascii_case(compound)
            {
                return (&filename[..split_at], &filename[split_at..]);
            }
        }
    }

    if let Some(dot_idx) = filename.rfind('.') {
        let stem = &filename[..dot_idx];
        let ext = &filename[dot_idx..];
        // Ignore pathologically long "extensions" (e.g. `a.` followed by 300 chars).
        if !stem.is_empty() && ext.len() > 1 && ext.len() <= 32 {
            return (stem, ext);
        }
    }

    (filename, "")
}

/// Truncates `s` to at most `max_bytes` bytes on a valid UTF-8 character boundary.
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn truncate_filename_preserving_ext(filename: &str, max_bytes: usize) -> String {
    let (stem, ext) = split_stem_and_extension(filename);
    if ext.is_empty() || ext.len() >= max_bytes {
        return truncate_utf8_bytes(filename, max_bytes).to_string();
    }
    let max_stem = max_bytes - ext.len();
    let truncated_stem = truncate_utf8_bytes(stem, max_stem)
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    if truncated_stem.is_empty() {
        let fallback_stem = truncate_utf8_bytes("download", max_stem);
        format!("{fallback_stem}{ext}")
    } else {
        format!("{truncated_stem}{ext}")
    }
}

fn format_numbered_filename(stem: &str, ext: &str, index: u32) -> String {
    let suffix = format!(" ({index}){ext}");
    if stem.len() + suffix.len() <= MAX_FILENAME_BYTES {
        format!("{stem}{suffix}")
    } else {
        let max_stem = MAX_FILENAME_BYTES.saturating_sub(suffix.len());
        let trimmed_stem = truncate_utf8_bytes(stem, max_stem)
            .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
        let safe_stem = if trimmed_stem.is_empty() {
            "download"
        } else {
            trimmed_stem
        };
        format!("{safe_stem}{suffix}")
    }
}

fn format_unique_fallback_filename(stem: &str, ext: &str) -> String {
    let tag = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let suffix = format!(" ({}_{tag}){ext}", now_epoch_ms());
    let max_stem = MAX_FILENAME_BYTES.saturating_sub(suffix.len());
    let trimmed_stem = truncate_utf8_bytes(stem, max_stem)
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    let safe_stem = if trimmed_stem.is_empty() {
        "download"
    } else {
        trimmed_stem
    };
    format!("{safe_stem}{suffix}")
}

fn is_downloadable_mime(mime: &str) -> bool {
    if mime.starts_with("application/vnd.openxmlformats-officedocument.") ||
        mime.starts_with("application/vnd.oasis.opendocument.")
    {
        return true;
    }

    matches!(
        mime,
        "application/octet-stream" |
            "application/force-download" |
            "application/x-download" |
            "binary/octet-stream" |
            "application/zip" |
            "application/x-zip" |
            "application/x-zip-compressed" |
            "application/gzip" |
            "application/x-gzip" |
            "application/x-tar" |
            "application/tar" |
            "application/x-gtar" |
            "application/x-bzip" |
            "application/x-bzip2" |
            "application/x-xz" |
            "application/zstd" |
            "application/x-zstd" |
            "application/x-7z-compressed" |
            "application/vnd.rar" |
            "application/x-rar" |
            "application/x-rar-compressed" |
            "application/x-compress" |
            "application/x-lzip" |
            "application/x-lzma" |
            "application/x-apple-diskimage" |
            "application/vnd.apple.installer+xml" |
            "application/x-xar" |
            "application/x-newton-compatible-pkg" |
            "application/x-msdownload" |
            "application/x-msdos-program" |
            "application/x-dosexec" |
            "application/vnd.microsoft.portable-executable" |
            "application/x-msi" |
            "application/x-debian-package" |
            "application/vnd.debian.binary-package" |
            "application/x-rpm" |
            "application/x-redhat-package-manager" |
            "application/vnd.appimage" |
            "application/x-iso9660-image" |
            "application/vnd.android.package-archive" |
            "application/java-archive" |
            "application/x-java-archive" |
            "application/pdf" |
            "application/msword" |
            "application/vnd.ms-excel" |
            "application/vnd.ms-powerpoint" |
            "application/epub+zip" |
            "application/rtf" |
            "application/x-bittorrent" |
            "application/x-sqlite3" |
            "application/vnd.sqlite3"
    )
}

fn is_inline_web_mime(mime: &str) -> bool {
    if mime.starts_with("text/") ||
        mime.starts_with("image/") ||
        mime.starts_with("audio/") ||
        mime.starts_with("video/") ||
        mime.starts_with("font/") ||
        mime.starts_with("multipart/")
    {
        return true;
    }

    matches!(
        mime,
        "application/xhtml+xml" |
            "application/xml" |
            "application/json" |
            "application/javascript" |
            "application/ecmascript" |
            "application/x-javascript" |
            "application/svg+xml" |
            "application/wasm"
    ) || mime.ends_with("+json") ||
        mime.ends_with("+xml")
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::thread;

    use super::*;

    fn unique_test_dir(label: &str) -> PathBuf {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "timpim-downloads-test-{label}-{}-{counter}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test temp dir");
        dir
    }

    fn read_http_request(stream: &mut TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 512];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn content_disposition_quoted_unquoted_and_rfc5987() {
        assert_eq!(
            parse_content_disposition_filename(r#"attachment; filename="report.pdf""#).as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            parse_content_disposition_filename("attachment; filename=report.pdf").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            parse_content_disposition_filename(
                r#"attachment; filename="fallback.pdf"; filename*=UTF-8''relat%C3%B3rio%20final.pdf"#
            )
            .as_deref(),
            Some("relatório final.pdf")
        );
        assert_eq!(
            parse_content_disposition_filename(
                "ATTACHMENT; FILENAME*=utf-8'pt-BR'nota%20fiscal.pdf; filename=old.pdf"
            )
            .as_deref(),
            Some("nota fiscal.pdf")
        );
        assert_eq!(
            parse_content_disposition_filename("attachment; filename*=ISO-8859-1''%A3%20rates.pdf")
                .as_deref(),
            Some("£ rates.pdf")
        );
        assert_eq!(
            parse_content_disposition_filename(r#"attachment; filename="a;b\"c.txt""#).as_deref(),
            Some(r#"a;b"c.txt"#)
        );
        // Non-compliant server wrapping filename* in quotes.
        assert_eq!(
            parse_content_disposition_filename(
                r#"attachment; filename*="UTF-8''hello%20world.zip""#
            )
            .as_deref(),
            Some("hello world.zip")
        );
        // Empty filename* falls back to plain filename.
        assert_eq!(
            parse_content_disposition_filename(
                r#"attachment; filename*=UTF-8''; filename="backup.zip""#
            )
            .as_deref(),
            Some("backup.zip")
        );
        assert_eq!(parse_content_disposition_filename("inline"), None);
        assert_eq!(
            parse_content_disposition_filename(r#"attachment; filename="""#),
            None
        );
    }

    #[test]
    fn sanitize_filename_blocks_traversal_controls_hidden_and_caps_length() {
        let trav = sanitize_filename("../../etc/passwd");
        assert_eq!(trav, "passwd");
        assert!(!trav.contains('/'));
        assert!(!trav.contains('\\'));
        assert!(!trav.contains(".."));

        let win_trav = sanitize_filename(r"..\..\windows\system32\cmd.exe");
        assert_eq!(win_trav, "cmd.exe");

        assert_eq!(sanitize_filename("../../../"), "download");
        assert_eq!(sanitize_filename(".."), "download");
        assert_eq!(sanitize_filename("..."), "download");
        assert_eq!(sanitize_filename("   "), "download");
        assert_eq!(sanitize_filename(""), "download");

        // NULs, control characters, and BiDi RTLO spoofing.
        assert_eq!(
            sanitize_filename("hello\0world\r\n\t.pdf"),
            "helloworld.pdf"
        );
        assert_eq!(
            sanitize_filename("invoice\u{202E}fdp.exe"),
            "invoicefdp.exe"
        );

        // Leading dots (hidden files).
        assert_eq!(sanitize_filename(".env"), "env");
        assert_eq!(sanitize_filename("...secret.txt"), "secret.txt");

        // Internal double dots collapsed.
        let collapsed = sanitize_filename("foo..bar.txt");
        assert!(!collapsed.contains(".."));
        assert_eq!(collapsed, "foo.bar.txt");

        // Windows reserved device names.
        assert_eq!(sanitize_filename("CON"), "_CON");
        assert_eq!(sanitize_filename("nul.txt"), "_nul.txt");

        // Length cap <= 200 bytes preserving simple and compound UTF-8 extensions.
        let long_ascii = format!("{}.pdf", "a".repeat(260));
        let capped_ascii = sanitize_filename(&long_ascii);
        assert!(capped_ascii.len() <= MAX_FILENAME_BYTES);
        assert!(capped_ascii.ends_with(".pdf"));

        let long_utf8 = format!("{}.tar.gz", "ç".repeat(150)); // 300 bytes stem
        let capped_utf8 = sanitize_filename(&long_utf8);
        assert!(capped_utf8.len() <= MAX_FILENAME_BYTES);
        assert!(capped_utf8.ends_with(".tar.gz"));
        assert!(!capped_utf8.contains(".."));
    }

    #[test]
    fn unique_destination_numbering_and_atomic_reservation() {
        let dir = unique_test_dir("unique");

        let p0 = unique_destination_path(&dir, "report.pdf");
        assert_eq!(p0, dir.join("report.pdf"));

        fs::write(&p0, b"first").expect("write report.pdf");
        let p1 = unique_destination_path(&dir, "report.pdf");
        assert_eq!(p1, dir.join("report (1).pdf"));

        fs::write(&p1, b"second").expect("write report (1).pdf");
        let p2 = unique_destination_path(&dir, "report.pdf");
        assert_eq!(p2, dir.join("report (2).pdf"));

        // Active `.timpim.part` also causes collision avoidance.
        fs::write(part_path_for(&p2), b"partial").expect("write part");
        let p3 = unique_destination_path(&dir, "report.pdf");
        assert_eq!(p3, dir.join("report (3).pdf"));

        // Compound extensions number before `.tar.gz`.
        let tar0 = dir.join("archive.tar.gz");
        fs::write(&tar0, b"tar").expect("write archive.tar.gz");
        assert_eq!(
            unique_destination_path(&dir, "archive.tar.gz"),
            dir.join("archive (1).tar.gz")
        );

        // Atomic `create_new(true)` reservation produces distinct staging files.
        let r1 = reserve_unique_destination(&dir, "bundle.zip").expect("reserve #1");
        let r2 = reserve_unique_destination(&dir, "bundle.zip").expect("reserve #2");
        assert_eq!(r1.filename, "bundle.zip");
        assert_eq!(r2.filename, "bundle (1).zip");
        assert_ne!(r1.part_path, r2.part_path);
        assert!(r1.part_path.exists());
        assert!(r2.part_path.exists());

        // `reserve_unique_file` atomically creates numbered files directly.
        let (f1_path, _f1) = reserve_unique_file(&dir, "README").expect("reserve README #1");
        let (f2_path, _f2) = reserve_unique_file(&dir, "README").expect("reserve README #2");
        assert_eq!(f1_path, dir.join("README"));
        assert_eq!(f2_path, dir.join("README (1)"));

        // Finalizing never clobbers a file that appeared externally at `final_path`.
        drop(r1.part_file);
        fs::write(&r1.final_path, b"external").expect("simulate external file");
        let committed = finalize_part_file(&r1.part_path, &r1.final_path).expect("finalize");
        assert_ne!(committed, r1.final_path);
        assert_eq!(
            fs::read(&r1.final_path).expect("read external"),
            b"external"
        );
        assert!(!r1.part_path.exists());

        drop(r2.part_file);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_download_response_classification() {
        // Attachment disposition always triggers download.
        assert!(should_download_response(
            Some(r#"attachment; filename="page.html""#),
            Some("text/html; charset=utf-8")
        ));
        assert!(should_download_response(Some("ATTACHMENT"), None));

        // Non-inline binary / archive / installer / document MIME types.
        assert!(should_download_response(None, Some("application/zip")));
        assert!(should_download_response(
            None,
            Some("application/octet-stream")
        ));
        assert!(should_download_response(
            None,
            Some("application/x-apple-diskimage")
        ));
        assert!(should_download_response(
            None,
            Some("application/vnd.apple.installer+xml")
        ));
        assert!(should_download_response(None, Some("application/gzip")));
        assert!(should_download_response(None, Some("application/x-tar")));
        assert!(should_download_response(
            None,
            Some("application/x-7z-compressed")
        ));
        assert!(should_download_response(
            None,
            Some("application/x-msdownload")
        ));
        assert!(should_download_response(None, Some("application/pdf")));
        assert!(should_download_response(
            None,
            Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
        ));

        // Extension-based fallback when Content-Type is missing or unknown.
        assert!(should_download_response(
            Some(r#"inline; filename="timpim.dmg""#),
            None
        ));
        assert!(should_download_response(
            Some(r#"inline; filename="timpim.pkg""#),
            Some("application/x-custom-binary")
        ));
        assert!(should_download_response(
            Some(r#"inline; filename="release.tar.gz""#),
            None
        ));

        // Normal inline web resources must NOT trigger download.
        assert!(!should_download_response(
            None,
            Some("text/html; charset=utf-8")
        ));
        assert!(!should_download_response(
            Some(r#"inline; filename="index.html""#),
            Some("text/html")
        ));
        assert!(!should_download_response(None, Some("text/plain")));
        assert!(!should_download_response(None, Some("image/png")));
        assert!(!should_download_response(None, Some("image/svg+xml")));
        assert!(!should_download_response(None, Some("video/mp4")));
        assert!(!should_download_response(None, Some("application/json")));
        assert!(!should_download_response(
            None,
            Some("application/javascript")
        ));
        assert!(!should_download_response(None, None));

        // URL extension helper.
        assert!(should_download_url(
            &Url::parse("https://example.com/releases/timpim-0.2.0.dmg").unwrap()
        ));
        assert!(should_download_url(
            &Url::parse("https://example.com/releases/source.tar.gz?sig=1").unwrap()
        ));
        assert!(!should_download_url(
            &Url::parse("https://example.com/docs/index.html").unwrap()
        ));
    }

    #[test]
    fn private_downloads_never_persist_and_corrupt_json_recovers() {
        let config_dir = unique_test_dir("private-persist");
        let downloads_dir = unique_test_dir("private-dl");

        let mgr = DownloadManager::open(Some(&config_dir));
        // Unsupported scheme finishes synchronously without network, perfect for persistence check.
        let private_id = mgr.start_download(
            Url::parse("ftp://example.com/secret.zip").unwrap(),
            Some("secret.zip".to_string()),
            downloads_dir.clone(),
            true,
            None,
        );
        assert_eq!(mgr.list().len(), 1);
        assert_eq!(mgr.get(private_id).unwrap().filename, "secret.zip");
        // Private download must not even create downloads.json.
        assert!(!config_dir.join("downloads.json").exists());

        // Adding a non-private download writes downloads.json containing ONLY the public entry.
        let public_id = mgr.start_download(
            Url::parse("ftp://example.com/public.zip").unwrap(),
            Some("public.zip".to_string()),
            downloads_dir.clone(),
            false,
            None,
        );
        assert_eq!(mgr.list().len(), 2);
        let raw_json = fs::read_to_string(config_dir.join("downloads.json"))
            .expect("downloads.json created for public entry");
        assert!(raw_json.contains("public.zip"));
        assert!(!raw_json.contains("secret.zip"));

        // Reopening restores only the non-private download and advances next_id past it.
        let reopened = DownloadManager::open(Some(&config_dir));
        let restored = reopened.list();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, public_id);
        assert_eq!(restored[0].filename, "public.zip");

        let next_id = reopened.start_download(
            Url::parse("ftp://example.com/next.zip").unwrap(),
            None,
            downloads_dir.clone(),
            false,
            None,
        );
        assert!(next_id.0 > public_id.0);

        // Corrupt JSON recovers cleanly instead of panicking.
        fs::write(config_dir.join("downloads.json"), b"{ not valid json")
            .expect("write corrupt json");
        let recovered = DownloadManager::open(Some(&config_dir));
        assert!(recovered.list().is_empty());

        // Stale InProgress entry from a prior crashed session is reconciled to Failed.
        let stale = vec![DownloadItem {
            id: DownloadId(42),
            url: "https://example.com/unfinished.iso".to_string(),
            filename: "unfinished.iso".to_string(),
            save_path: downloads_dir.join("unfinished.iso"),
            total_bytes: Some(1000),
            received_bytes: 500,
            state: DownloadState::InProgress,
            started_at_ms: 1_700_000_000_000,
            completed_at_ms: None,
            mime_type: Some("application/x-iso9660-image".to_string()),
        }];
        assert_eq!(stale[0].progress(), Some(0.5));
        atomic_write_json(&config_dir.join("downloads.json"), &stale).expect("write stale");
        let reconciled = DownloadManager::open(Some(&config_dir));
        let reconciled_item = reconciled.get(DownloadId(42)).expect("restored item");
        assert!(matches!(reconciled_item.state, DownloadState::Failed(_)));
        assert!(reconciled_item.completed_at_ms.is_some());
        assert_eq!(reconciled.active_count(), 0);

        let _ = fs::remove_dir_all(&config_dir);
        let _ = fs::remove_dir_all(&downloads_dir);
    }

    #[test]
    fn streaming_download_follows_redirect_and_cancellation_deletes_part() {
        let config_dir = unique_test_dir("stream-cfg");
        let downloads_dir = unique_test_dir("stream-dl");
        let mgr = DownloadManager::open(Some(&config_dir));

        // 1. Successful download following a 302 redirect with RFC 5987 Content-Disposition.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let payload = b"timpim-stream-payload-0123456789";

        let server_thread = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let req_str = read_http_request(&mut stream);
                if req_str.starts_with("GET /redirect ") {
                    let resp = concat!(
                        "HTTP/1.1 302 Found\r\n",
                        "Location: /payload\r\n",
                        "Content-Length: 0\r\n",
                        "Connection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let headers = format!(
                        concat!(
                            "HTTP/1.1 200 OK\r\n",
                            "Content-Type: application/zip\r\n",
                            "Content-Disposition: attachment; filename*=UTF-8''relat%C3%B3rio.zip\r\n",
                            "Content-Length: {}\r\n",
                            "Connection: close\r\n\r\n"
                        ),
                        payload.len()
                    );
                    let _ = stream.write_all(headers.as_bytes());
                    let _ = stream.write_all(payload);
                }
                let _ = stream.flush();
            }
        });

        let wake_hits = Arc::new(AtomicUsize::new(0));
        let wake_hits_cb = wake_hits.clone();
        let wake_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_hits_cb.fetch_add(1, AtomicOrdering::Relaxed);
        });

        let id = mgr.start_download(
            Url::parse(&format!("http://{addr}/redirect")).unwrap(),
            None,
            downloads_dir.clone(),
            false,
            Some(wake_cb),
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        let completed = loop {
            let item = mgr.get(id).expect("download item exists");
            if item.state.is_finished() {
                break item;
            }
            assert!(Instant::now() < deadline, "download timed out: {item:?}");
            thread::sleep(Duration::from_millis(10));
        };
        let _ = server_thread.join();

        assert_eq!(completed.state, DownloadState::Completed);
        assert_eq!(completed.filename, "relatório.zip");
        assert_eq!(completed.mime_type.as_deref(), Some("application/zip"));
        assert_eq!(completed.total_bytes, Some(payload.len() as u64));
        assert_eq!(completed.received_bytes, payload.len() as u64);
        assert_eq!(completed.progress(), Some(1.0));
        assert!(completed.completed_at_ms.is_some());
        assert_eq!(fs::read(&completed.save_path).expect("read saved"), payload);
        assert!(!part_path_for(&completed.save_path).exists());
        assert!(wake_hits.load(AtomicOrdering::Relaxed) >= 2);
        assert_eq!(mgr.active_count(), 0);

        // 2. Mid-stream cancellation immediately cancels and deletes the `.timpim.part` file.
        let slow_listener = TcpListener::bind("127.0.0.1:0").expect("bind slow loopback");
        let slow_addr = slow_listener.local_addr().expect("slow addr");
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_server_thread = stop_server.clone();

        let slow_thread = thread::spawn(move || {
            if let Ok((mut stream, _)) = slow_listener.accept() {
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let _ = read_http_request(&mut stream);
                let headers = concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Content-Type: application/octet-stream\r\n",
                    "Content-Length: 1048576\r\n",
                    "Connection: close\r\n\r\n"
                );
                let _ = stream.write_all(headers.as_bytes());
                let _ = stream.write_all(&[0xABu8; 4096]);
                let _ = stream.flush();
                // Hold connection open until cancelled by the client.
                let hold_deadline = Instant::now() + Duration::from_secs(5);
                while !stop_server_thread.load(AtomicOrdering::Acquire) &&
                    Instant::now() < hold_deadline
                {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let cancel_id = mgr.start_download(
            Url::parse(&format!("http://{slow_addr}/large.bin")).unwrap(),
            Some("large.bin".to_string()),
            downloads_dir.clone(),
            true,
            None,
        );

        let wait_chunk_deadline = Instant::now() + Duration::from_secs(5);
        while mgr
            .get(cancel_id)
            .map(|item| item.received_bytes < 4096 && item.is_active())
            .unwrap_or(false)
        {
            assert!(
                Instant::now() < wait_chunk_deadline,
                "timed out waiting for first chunk"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(mgr.active_count(), 1);

        let save_path_before_cancel = mgr.get(cancel_id).unwrap().save_path;
        let part_path = part_path_for(&save_path_before_cancel);
        assert!(
            part_path.exists(),
            ".timpim.part must exist while download is streaming"
        );

        mgr.cancel(cancel_id);
        stop_server.store(true, AtomicOrdering::Release);
        let _ = slow_thread.join();

        assert_eq!(mgr.active_count(), 0);
        assert_eq!(mgr.get(cancel_id).unwrap().state, DownloadState::Cancelled);

        // Wait briefly for the background worker to finish removing `.timpim.part`.
        let cleanup_deadline = Instant::now() + Duration::from_secs(5);
        while part_path.exists() && Instant::now() < cleanup_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !part_path.exists(),
            ".timpim.part should be deleted on cancellation"
        );
        assert!(!save_path_before_cancel.exists());

        // 3. Redirect to non-http(s) scheme is blocked cleanly.
        let evil_listener = TcpListener::bind("127.0.0.1:0").expect("bind evil loopback");
        let evil_addr = evil_listener.local_addr().expect("evil addr");
        let evil_thread = thread::spawn(move || {
            if let Ok((mut stream, _)) = evil_listener.accept() {
                let _ = read_http_request(&mut stream);
                let resp = concat!(
                    "HTTP/1.1 302 Found\r\n",
                    "Location: file:///etc/passwd\r\n",
                    "Content-Length: 0\r\n",
                    "Connection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let evil_id = mgr.start_download(
            Url::parse(&format!("http://{evil_addr}/bounce")).unwrap(),
            None,
            downloads_dir.clone(),
            true,
            None,
        );
        let evil_deadline = Instant::now() + Duration::from_secs(5);
        let evil_done = loop {
            let item = mgr.get(evil_id).expect("evil item");
            if item.state.is_finished() {
                break item;
            }
            assert!(Instant::now() < evil_deadline, "evil redirect timed out");
            thread::sleep(Duration::from_millis(10));
        };
        let _ = evil_thread.join();
        assert!(
            matches!(evil_done.state, DownloadState::Failed(ref msg) if msg.contains("unsupported scheme")),
            "expected blocked scheme failure, got {:?}",
            evil_done.state
        );

        // `clear_finished` and `remove` manage list cleanly.
        mgr.clear_finished();
        assert!(mgr.list().is_empty());

        let rem_id = mgr.start_download(
            Url::parse("ftp://example.com/nope.bin").unwrap(),
            None,
            downloads_dir.clone(),
            false,
            None,
        );
        assert_eq!(mgr.list().len(), 1);
        mgr.remove(rem_id);
        assert!(mgr.list().is_empty());

        // Shut down the background runtime cleanly and verify idempotence.
        shutdown();
        assert!(DOWNLOAD_RUNTIME.lock().unwrap().is_none());
        shutdown();

        let _ = fs::remove_dir_all(&config_dir);
        let _ = fs::remove_dir_all(&downloads_dir);
    }

    #[test]
    fn download_user_agent_and_https_downgrade_checks() {
        assert_eq!(
            download_user_agent(),
            format!("timpim/{}", crate::TIMPIM_VERSION)
        );
        assert!(is_insecure_redirect_downgrade("https", "http"));
        assert!(is_insecure_redirect_downgrade("HTTPS", "HTTP"));
        assert!(!is_insecure_redirect_downgrade("https", "https"));
        assert!(!is_insecure_redirect_downgrade("http", "https"));
        assert!(!is_insecure_redirect_downgrade("http", "http"));
    }

    #[cfg(unix)]
    #[test]
    fn downloads_json_permissions_and_dangling_symlink_protection() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = unique_test_dir("unix-perms-symlink");
        let history_path = dir.join("downloads.json");
        atomic_write_json(&history_path, &Vec::<DownloadItem>::new()).expect("write json");
        let mode = fs::metadata(&history_path)
            .expect("stat downloads.json")
            .permissions()
            .mode() &
            0o777;
        assert_eq!(mode, 0o600, "downloads.json must be 0600 on Unix");

        // A dangling symlink at the desired destination must not be overwritten.
        let dangling = dir.join("report.pdf");
        symlink(dir.join("nonexistent-target.pdf"), &dangling).expect("create dangling symlink");
        assert!(!dangling.exists());
        assert!(path_entry_exists(&dangling));

        assert_eq!(
            unique_destination_path(&dir, "report.pdf"),
            dir.join("report (1).pdf")
        );
        let reserved = reserve_unique_destination(&dir, "report.pdf").expect("reserve");
        assert_eq!(reserved.filename, "report (1).pdf");
        drop(reserved.part_file);
        let committed = finalize_part_file(&reserved.part_path, &dangling).expect("finalize");
        assert_eq!(committed, dir.join("report (1).pdf"));
        assert!(fs::symlink_metadata(&dangling).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }
}
