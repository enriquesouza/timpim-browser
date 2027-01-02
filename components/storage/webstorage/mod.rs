/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod engines;

use std::borrow::ToOwned;
use std::collections::BTreeMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use log::warn;
use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;
use net_traits::pub_domains::registered_domain_name;
use profile_traits::mem::{
    ProcessReports, ProfilerChan as MemProfilerChan, Report, ReportKind, perform_memory_report,
};
use profile_traits::path;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use servo_base::id::WebViewId;
use servo_base::threadpool::ThreadPool;
use servo_base::{read_json_from_file, write_json_to_file};
use servo_url::{ImmutableOrigin, ServoUrl};
use storage_traits::webstorage_thread::{OriginDescriptor, WebStorageThreadMsg, WebStorageType};
use url::Host;
use uuid::Uuid;

use crate::webstorage::engines::WebStorageEngine;
use crate::webstorage::engines::WebStorageError;
use crate::webstorage::engines::redb::RedbEngine;

const QUOTA_SIZE_LIMIT: usize = 5 * 1024 * 1024;
/// Maximum number of disk-backed `localStorage` environments (open `redb` databases +
/// cached `OriginEntry`s) retained simultaneously. Least-recently-used origins are dropped
/// and reloaded transparently from disk on next access.
const MAX_OPEN_ENVIRONMENTS: usize = 16;

pub trait WebStorageThreadFactory {
    fn new(
        storage_directory: Option<PathBuf>,
        mem_profiler_chan: MemProfilerChan,
        reporter_name: String,
    ) -> Self;
}

impl WebStorageThreadFactory for GenericSender<WebStorageThreadMsg> {
    fn new(
        storage_directory: Option<PathBuf>,
        mem_profiler_chan: MemProfilerChan,
        reporter_name: String,
    ) -> GenericSender<WebStorageThreadMsg> {
        let (chan, port) = generic_channel::channel().unwrap();
        let chan2 = chan.clone();
        thread::Builder::new()
            .name("WebStorageManager".to_owned())
            .spawn(move || {
                mem_profiler_chan.run_with_memory_reporting(
                    || WebStorageManager::new(port, storage_directory).start(),
                    reporter_name,
                    chan2,
                    WebStorageThreadMsg::CollectMemoryReport,
                );
            })
            .expect("Thread spawning failed");
        chan
    }
}

#[derive(Default, Deserialize, MallocSizeOf, Serialize)]
pub struct StorageOrigins {
    // TODO: Consider grouping by eTLD+1
    // TODO: Consider ImmutableOrigin instead of String for tracking origins
    origin_descriptors: FxHashMap<String, OriginDescriptor>,
}

impl StorageOrigins {
    fn new() -> Self {
        StorageOrigins {
            origin_descriptors: FxHashMap::default(),
        }
    }

    /// Ensures that an origin descriptor exists for the given origin.
    ///
    /// Returns `true` if a new origin descriptor was created, or `false` if
    /// one already existed.
    fn ensure_origin_descriptor(&mut self, origin: &ImmutableOrigin) -> bool {
        let serialized = origin.ascii_serialization();
        if self.origin_descriptors.contains_key(serialized.as_ref()) {
            return false;
        }
        let owned = serialized.into_owned();
        self.origin_descriptors
            .insert(owned.clone(), OriginDescriptor::new(owned));
        true
    }

    fn remove_origin(&mut self, origin: &ImmutableOrigin) {
        let serialized = origin.ascii_serialization();
        self.origin_descriptors.remove(serialized.as_ref());
    }

    fn shrink_if_oversized(&mut self) {
        if self.origin_descriptors.capacity() > 16
            && self.origin_descriptors.len() * 4 < self.origin_descriptors.capacity()
        {
            self.origin_descriptors.shrink_to_fit();
        }
    }

    fn origin_descriptors(&self) -> Vec<OriginDescriptor> {
        self.origin_descriptors.values().cloned().collect()
    }

    fn take_origins_for_sites(&mut self, sites: &[String]) -> Vec<ImmutableOrigin> {
        // TODO: This can use `extract_if` once MSVR is bumbed (>=1.88)
        let site_set: FxHashSet<&str> = sites.iter().map(String::as_str).collect();
        let mut result = Vec::new();

        self.origin_descriptors.retain(|_, descriptor| {
            let url =
                ServoUrl::parse(&descriptor.name).expect("Should always be able to parse origins.");

            let Some(domain) = registered_domain_name(&url) else {
                warn!("Failed to get a registered domain name for: {url}");
                return true;
            };
            let matched = match &domain {
                Host::Domain(host) => site_set.contains(host.as_str()),
                other => site_set.contains(other.to_string().as_str()),
            };

            if matched {
                result.push(url.origin());
                false
            } else {
                true
            }
        });

        self.shrink_if_oversized();
        result
    }
}

#[derive(Clone, Default, MallocSizeOf)]
pub struct OriginEntry {
    tree: BTreeMap<String, String>,
    size: usize,
}

impl OriginEntry {
    #[inline]
    pub fn inner(&self) -> &BTreeMap<String, String> {
        &self.tree
    }

    pub fn insert(&mut self, key: String, value: String) -> Option<String> {
        let key_len = key.len();
        let value_len = value.len();
        let old_value = self.tree.insert(key, value);
        let size_change = match &old_value {
            Some(old) => value_len as isize - old.len() as isize,
            None => (key_len + value_len) as isize,
        };
        self.size = (self.size as isize + size_change) as usize;
        old_value
    }

    pub fn remove(&mut self, key: &str) -> Option<String> {
        let old_value = self.tree.remove(key);
        if let Some(old) = &old_value {
            self.size -= key.len() + old.len();
        }
        old_value
    }

    pub fn clear(&mut self) {
        self.tree.clear();
        self.size = 0;
    }

    #[inline]
    pub fn size(&self) -> usize {
        self.size
    }
}

struct WebStorageEnvironment<E: WebStorageEngine> {
    engine: E,
    data: OriginEntry,
    /// Only set when an incremental engine write failed and a full flush on `Drop` is needed.
    dirty: bool,
    last_used: u64,
}

impl<E: WebStorageEngine> MallocSizeOf for WebStorageEnvironment<E> {
    fn size_of(&self, ops: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        self.data.size_of(ops) + self.engine.cache_size_bytes()
    }
}

impl<E: WebStorageEngine> WebStorageEnvironment<E> {
    fn new(engine: E, last_used: u64) -> Self {
        WebStorageEnvironment {
            data: engine.load().unwrap_or_default(),
            engine,
            dirty: false,
            last_used,
        }
    }

    fn clear(&mut self) {
        self.data.clear();
        self.dirty = self.engine.clear().is_err();
    }

    fn delete(&mut self, key: &str) {
        if self.engine.delete(key).is_err() {
            self.dirty = true;
        }
    }

    fn set(&mut self, key: &str, value: &str) {
        if self.engine.set(key, value).is_err() {
            self.dirty = true;
        }
    }

    fn discard_pending_save(&mut self) {
        self.dirty = false;
    }
}

impl<E: WebStorageEngine> Drop for WebStorageEnvironment<E> {
    fn drop(&mut self) {
        if self.dirty {
            self.engine.save(&self.data);
        }
    }
}

fn get_origin_location(
    storage_directory: &Option<PathBuf>,
    origin: &ImmutableOrigin,
) -> Option<PathBuf> {
    match storage_directory {
        Some(storage_directory) => {
            const NAMESPACE_SERVO_WEBSTORAGE: &uuid::Uuid = &Uuid::from_bytes([
                0x37, 0x9e, 0x56, 0xb0, 0x1a, 0x76, 0x44, 0xc5, 0xa4, 0xdb, 0xe2, 0x18, 0xc5, 0xc8,
                0xa3, 0x5d,
            ]);
            let origin_uuid = Uuid::new_v5(
                NAMESPACE_SERVO_WEBSTORAGE,
                origin.ascii_serialization().as_bytes(),
            );
            Some(
                storage_directory
                    .join("webstorage")
                    .join(origin_uuid.to_string()),
            )
        },
        None => None,
    }
}

struct WebStorageManager {
    port: GenericReceiver<WebStorageThreadMsg>,
    session_storage_origins: StorageOrigins,
    local_storage_origins: StorageOrigins,
    session_data: FxHashMap<WebViewId, FxHashMap<ImmutableOrigin, OriginEntry>>,
    storage_directory: Option<PathBuf>,
    thread_pool: Arc<ThreadPool>,
    environments: FxHashMap<ImmutableOrigin, WebStorageEnvironment<RedbEngine>>,
    access_tick: u64,
}

impl WebStorageManager {
    fn new(
        port: GenericReceiver<WebStorageThreadMsg>,
        storage_directory: Option<PathBuf>,
    ) -> WebStorageManager {
        let local_storage_origins = storage_directory
            .as_ref()
            .and_then(|storage_directory| {
                read_json_from_file(storage_directory, "localstorage.json").ok()
            })
            .unwrap_or_default();

        WebStorageManager {
            port,
            session_storage_origins: StorageOrigins::new(),
            local_storage_origins,
            session_data: FxHashMap::default(),
            storage_directory,
            thread_pool: ThreadPool::global(),
            environments: FxHashMap::default(),
            access_tick: 0,
        }
    }
}

impl WebStorageManager {
    fn start(&mut self) {
        loop {
            match self.port.recv().unwrap() {
                WebStorageThreadMsg::Length(sender, storage_type, webview_id, url) => {
                    self.length(sender, storage_type, webview_id, url)
                },
                WebStorageThreadMsg::Key(sender, storage_type, webview_id, url, index) => {
                    self.key(sender, storage_type, webview_id, url, index)
                },
                WebStorageThreadMsg::Keys(sender, storage_type, webview_id, url) => {
                    self.keys(sender, storage_type, webview_id, url)
                },
                WebStorageThreadMsg::SetItem(
                    sender,
                    storage_type,
                    webview_id,
                    url,
                    name,
                    value,
                ) => {
                    self.set_item(sender, storage_type, webview_id, url, name, value);
                },
                WebStorageThreadMsg::GetItem(sender, storage_type, webview_id, url, name) => {
                    self.request_item(sender, storage_type, webview_id, url, name)
                },
                WebStorageThreadMsg::RemoveItem(sender, storage_type, webview_id, url, name) => {
                    self.remove_item(sender, storage_type, webview_id, url, name);
                },
                WebStorageThreadMsg::Clear(sender, storage_type, webview_id, url) => {
                    self.clear(sender, storage_type, webview_id, url);
                },
                WebStorageThreadMsg::Clone {
                    sender,
                    src: src_webview_id,
                    dest: dest_webview_id,
                } => {
                    self.clone(src_webview_id, dest_webview_id);
                    let _ = sender.send(());
                },
                WebStorageThreadMsg::ListOrigins(sender, storage_type) => {
                    let _ = sender.send(self.origin_descriptors(storage_type));
                },
                WebStorageThreadMsg::ClearDataForSites(sender, storage_type, sites) => {
                    self.clear_data_for_sites(storage_type, &sites);
                    let _ = sender.send(());
                },
                WebStorageThreadMsg::RemoveWebView(webview_id) => {
                    self.remove_webview(webview_id);
                },
                WebStorageThreadMsg::TrimMemory => {
                    self.trim_memory();
                },
                WebStorageThreadMsg::CollectMemoryReport(sender) => {
                    let reports = self.collect_memory_reports();
                    sender.send(ProcessReports::new(reports));
                },
                WebStorageThreadMsg::Exit(sender) => {
                    // Drop the environments (releasing their redb database file locks) before
                    // acknowledging shutdown.
                    self.environments.clear();
                    let _ = sender.send(());
                    break;
                },
            }
        }
    }

    fn collect_memory_reports(&self) -> Vec<Report> {
        let mut reports = vec![];
        perform_memory_report(|ops| {
            reports.push(Report {
                path: path!["storage", "local"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: self.environments.size_of(ops) + self.local_storage_origins.size_of(ops),
            });

            reports.push(Report {
                path: path!["storage", "session"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: self.session_data.size_of(ops) + self.session_storage_origins.size_of(ops),
            });
        });
        reports
    }

    fn save_local_storage_origins(&self) {
        if let Some(ref storage_directory) = self.storage_directory {
            write_json_to_file(
                &self.local_storage_origins,
                storage_directory,
                "localstorage.json",
            );
        }
    }

    #[inline]
    fn next_access_tick(&mut self) -> u64 {
        self.access_tick = self.access_tick.wrapping_add(1);
        self.access_tick
    }

    /// Evicts the least-recently-used disk-backed `localStorage` environment so the number of
    /// simultaneously open `redb` databases stays bounded. Private-mode environments have no
    /// disk backing and are never evicted while non-empty.
    fn evict_lru_environment(&mut self) {
        if self.storage_directory.is_none() {
            return;
        }
        if let Some(lru_origin) = self
            .environments
            .iter()
            .min_by_key(|(_, env)| env.last_used)
            .map(|(origin, _)| origin.clone())
        {
            self.environments.remove(&lru_origin);
        }
    }

    fn get_or_open_environment_mut(
        &mut self,
        origin: &ImmutableOrigin,
    ) -> Result<&mut WebStorageEnvironment<RedbEngine>, WebStorageError> {
        let tick = self.next_access_tick();
        if self.storage_directory.is_some()
            && self.environments.len() >= MAX_OPEN_ENVIRONMENTS
            && !self.environments.contains_key(origin)
        {
            self.evict_lru_environment();
        }
        match self.environments.entry(origin.clone()) {
            Entry::Occupied(entry) => {
                let env = entry.into_mut();
                env.last_used = tick;
                Ok(env)
            },
            Entry::Vacant(entry) => {
                let origin_location = get_origin_location(&self.storage_directory, origin);
                let engine = RedbEngine::new(&origin_location, self.thread_pool.clone())?;
                Ok(entry.insert(WebStorageEnvironment::new(engine, tick)))
            },
        }
    }

    /// Returns the environment for `origin` ONLY if it is already open or has persisted data on
    /// disk. Never creates directories, empty `redb` files, or origin descriptors on read-only
    /// misses.
    fn get_existing_environment_mut(
        &mut self,
        origin: &ImmutableOrigin,
    ) -> Option<&mut WebStorageEnvironment<RedbEngine>> {
        let tick = self.next_access_tick();
        if self.storage_directory.is_none() {
            let env = self.environments.get_mut(origin)?;
            env.last_used = tick;
            return Some(env);
        }
        if !self.environments.contains_key(origin) {
            let origin_location = get_origin_location(&self.storage_directory, origin)?;
            if !RedbEngine::has_existing_storage(&origin_location) {
                return None;
            }
            return match self.get_or_open_environment_mut(origin) {
                Ok(env) => Some(env),
                Err(e) => {
                    warn!("Failed to get storage environment: {:?}", e);
                    None
                },
            };
        }
        let env = self.environments.get_mut(origin)?;
        env.last_used = tick;
        Some(env)
    }

    fn select_data(
        &mut self,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
    ) -> Option<&OriginEntry> {
        match storage_type {
            WebStorageType::Session => self
                .session_data
                .get(&webview_id)
                .and_then(|origin_map| origin_map.get(&origin)),
            WebStorageType::Local => self
                .get_existing_environment_mut(&origin)
                .map(|env| &env.data),
        }
    }

    fn length(
        &mut self,
        sender: GenericSender<usize>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
    ) {
        let data = self.select_data(storage_type, webview_id, origin);
        sender
            .send(data.map_or(0, |entry| entry.inner().len()))
            .unwrap();
    }

    fn key(
        &mut self,
        sender: GenericSender<Option<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
        index: u32,
    ) {
        let data = self.select_data(storage_type, webview_id, origin);
        let key = data
            .and_then(|entry| entry.inner().keys().nth(index as usize))
            .cloned();
        sender.send(key).unwrap();
    }

    fn keys(
        &mut self,
        sender: GenericSender<Vec<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
    ) {
        let data = self.select_data(storage_type, webview_id, origin);
        let keys = data.map_or(vec![], |entry| entry.inner().keys().cloned().collect());

        sender.send(keys).unwrap();
    }

    /// Sends Ok(changed, Some(old_value)) in case there was a previous
    /// value with the same key name but with different value name
    /// otherwise sends Err(()) to indicate that the operation would result in
    /// exceeding the quota limit
    fn set_item(
        &mut self,
        sender: GenericSender<Result<(bool, Option<String>), ()>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
        name: String,
        value: String,
    ) {
        if name.len() + value.len() > QUOTA_SIZE_LIMIT {
            sender.send(Err(())).unwrap();
            return;
        }

        match storage_type {
            WebStorageType::Session => {
                self.session_storage_origins
                    .ensure_origin_descriptor(&origin);
                let entry = self
                    .session_data
                    .entry(webview_id)
                    .or_default()
                    .entry(origin)
                    .or_default();
                let mut new_total_size = entry.size() + value.len();
                if let Some(old_value) = entry.inner().get(&name) {
                    if old_value == &value {
                        sender.send(Ok((false, None))).unwrap();
                        return;
                    }
                    new_total_size -= old_value.len();
                } else {
                    new_total_size += name.len();
                }
                let message = if new_total_size > QUOTA_SIZE_LIMIT {
                    Err(())
                } else {
                    Ok((true, entry.insert(name, value)))
                };
                sender.send(message).unwrap();
            },
            WebStorageType::Local => {
                let env = match self.get_or_open_environment_mut(&origin) {
                    Ok(env) => env,
                    Err(e) => {
                        warn!("Failed to get storage environment: {:?}", e);
                        sender.send(Err(())).unwrap();
                        return;
                    },
                };
                let mut new_total_size = env.data.size() + value.len();
                if let Some(old_value) = env.data.inner().get(&name) {
                    if old_value == &value {
                        sender.send(Ok((false, None))).unwrap();
                        return;
                    }
                    new_total_size -= old_value.len();
                } else {
                    new_total_size += name.len();
                }
                let message = if new_total_size > QUOTA_SIZE_LIMIT {
                    Err(())
                } else {
                    // Persist before moving `name` and `value` into `env.data` so large
                    // localStorage values (up to 5 MiB) are never cloned.
                    env.set(&name, &value);
                    let old_value = env.data.insert(name, value);
                    Ok((true, old_value))
                };
                if message.is_ok() && self.local_storage_origins.ensure_origin_descriptor(&origin) {
                    self.save_local_storage_origins();
                }
                sender.send(message).unwrap();
            },
        }
    }

    fn request_item(
        &mut self,
        sender: GenericSender<Option<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
        name: String,
    ) {
        let data = self.select_data(storage_type, webview_id, origin);
        sender
            .send(data.and_then(|entry| entry.inner().get(&name)).cloned())
            .unwrap();
    }

    /// Sends Some(old_value) in case there was a previous value with the key name, otherwise sends None
    fn remove_item(
        &mut self,
        sender: GenericSender<Option<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
        name: String,
    ) {
        let old_value = match storage_type {
            WebStorageType::Session => self
                .session_data
                .get_mut(&webview_id)
                .and_then(|origin_map| origin_map.get_mut(&origin))
                .and_then(|entry| entry.remove(&name)),
            WebStorageType::Local => {
                let old_value = self.get_existing_environment_mut(&origin).and_then(|env| {
                    let old = env.data.remove(&name);
                    if old.is_some() {
                        env.delete(&name);
                    }
                    old
                });
                if self.storage_directory.is_none()
                    && self
                        .environments
                        .get(&origin)
                        .is_some_and(|env| env.data.inner().is_empty())
                {
                    self.environments.remove(&origin);
                }
                old_value
            },
        };
        sender.send(old_value).unwrap();
    }

    fn clear(
        &mut self,
        sender: GenericSender<bool>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
    ) {
        let changed = match storage_type {
            WebStorageType::Session => self
                .session_data
                .get_mut(&webview_id)
                .and_then(|origin_map| origin_map.get_mut(&origin))
                .is_some_and(|entry| {
                    if !entry.inner().is_empty() {
                        entry.clear();
                        true
                    } else {
                        false
                    }
                }),
            WebStorageType::Local => {
                let changed = self
                    .get_existing_environment_mut(&origin)
                    .is_some_and(|env| {
                        if !env.data.inner().is_empty() {
                            env.clear();
                            true
                        } else {
                            false
                        }
                    });
                if self.storage_directory.is_none() && changed {
                    self.environments.remove(&origin);
                }
                changed
            },
        };
        sender.send(changed).unwrap();
    }

    fn clone(&mut self, src_webview_id: WebViewId, dest_webview_id: WebViewId) {
        let Some(src_origin_entries) = self.session_data.get(&src_webview_id) else {
            return;
        };

        let dest_origin_entries = src_origin_entries.clone();
        self.session_data
            .insert(dest_webview_id, dest_origin_entries);
    }

    fn remove_webview(&mut self, webview_id: WebViewId) {
        let Some(removed_origins) = self.session_data.remove(&webview_id) else {
            return;
        };
        if self.session_data.capacity() > 16
            && self.session_data.len() * 4 < self.session_data.capacity()
        {
            self.session_data.shrink_to_fit();
        }
        for origin in removed_origins.keys() {
            let still_referenced = self
                .session_data
                .values()
                .any(|origins_map| origins_map.contains_key(origin));
            if !still_referenced {
                self.session_storage_origins.remove_origin(origin);
            }
        }
        self.session_storage_origins.shrink_if_oversized();
    }

    fn trim_memory(&mut self) {
        if self.storage_directory.is_some() {
            self.environments.clear();
            self.environments.shrink_to_fit();
        } else {
            self.environments
                .retain(|_, env| !env.data.inner().is_empty());
            if self.environments.capacity() > 16
                && self.environments.len() * 4 < self.environments.capacity()
            {
                self.environments.shrink_to_fit();
            }
        }
        self.session_data.retain(|_, origins_map| {
            origins_map.retain(|_, entry| !entry.inner().is_empty());
            !origins_map.is_empty()
        });
        if self.session_data.capacity() > 16
            && self.session_data.len() * 4 < self.session_data.capacity()
        {
            self.session_data.shrink_to_fit();
        }
        self.session_storage_origins.shrink_if_oversized();
        self.local_storage_origins.shrink_if_oversized();
    }

    fn origin_descriptors(&mut self, storage_type: WebStorageType) -> Vec<OriginDescriptor> {
        match storage_type {
            WebStorageType::Session => self.session_storage_origins.origin_descriptors(),
            WebStorageType::Local => self.local_storage_origins.origin_descriptors(),
        }
    }

    fn clear_data_for_sites(&mut self, storage_type: WebStorageType, sites: &[String]) {
        match storage_type {
            WebStorageType::Session => {
                let origins = self.session_storage_origins.take_origins_for_sites(sites);

                self.session_data.retain(|_, origins_map| {
                    for origin in &origins {
                        origins_map.remove(origin);
                    }
                    !origins_map.is_empty()
                });
                if self.session_data.capacity() > 16
                    && self.session_data.len() * 4 < self.session_data.capacity()
                {
                    self.session_data.shrink_to_fit();
                }
            },
            WebStorageType::Local => {
                let origins = self.local_storage_origins.take_origins_for_sites(sites);

                if self.storage_directory.is_some() {
                    for origin in origins {
                        if let Some(mut env) = self.environments.remove(&origin) {
                            env.discard_pending_save();
                        }

                        let origin_location = get_origin_location(&self.storage_directory, &origin)
                            .expect("Should always be able to get origin location.");

                        if let Err(error) = std::fs::remove_dir_all(&origin_location)
                            && error.kind() != std::io::ErrorKind::NotFound
                        {
                            warn!("Failed to delete origin location: {:?}", error);
                            self.local_storage_origins.ensure_origin_descriptor(&origin);
                        }
                    }

                    self.save_local_storage_origins();
                } else {
                    for origin in origins {
                        if let Some(mut env) = self.environments.remove(&origin) {
                            env.discard_pending_save();
                        }
                    }
                }
                if self.environments.capacity() > 16
                    && self.environments.len() * 4 < self.environments.capacity()
                {
                    self.environments.shrink_to_fit();
                }
            },
        }
    }
}
