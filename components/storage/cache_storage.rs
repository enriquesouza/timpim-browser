/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fs, thread};

use crossbeam_channel::{Receiver, Sender, select, unbounded};
use http::Method;
use indexmap::IndexMap;
use log::{error, warn};
use net_traits::fetch::headers::{get_decode_and_split_header_name, get_value_from_header_list};
use net_traits::fetch::{
    CrossOriginResourcePolicy, ForNavigation, cross_origin_resource_policy_check,
};
use net_traits::request::{Origin, RequestBuilder, RequestClient};
use net_traits::response::{Response, ResponseType};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender, RoutedReceiver};
use servo_url::ImmutableOrigin;
use storage_traits::cache_storage::{
    CacheHandle, CacheMatchError, CacheMatchMode, CacheName, CacheOperation,
    CacheOperationResponse, CacheQueryOptions, CacheStorageError, CacheStorageThreadHandle,
    CacheStorageThreadMessage, CacheStorageThreadResponse, CachedResponse,
};
use storage_traits::client_storage::StorageProxyMap;
use url::Position;

trait CacheStorageEngine {
    type Error: Debug;

    /// Runs a queued operation or releases a cache after its last reference is dropped.
    fn handle_event(&mut self, event: CacheEvent);

    /// Load persisted caches for `origin` before its first operation in this
    /// session, so has/keys/delete see caches created before a restart.
    /// Default keeps the previous in-memory-only behaviour.
    fn ensure_persisted_loaded(&mut self, _origin: &ImmutableOrigin, _proxy_map: &StorageProxyMap) {
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    fn has_cache(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &[u16],
    ) -> Result<bool, CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    fn open_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: CacheName,
        proxy_map: &StorageProxyMap,
    ) -> Result<CacheHandle, CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    fn cache_names(&self, origin: &ImmutableOrigin) -> Vec<CacheName>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-match>
    /// The parallel steps: the first response the caches hold for `request`,
    /// asked in the order the caches were created, and only the one named by
    /// `cache_name` when it is given.
    fn match_across_caches(
        &mut self,
        origin: &ImmutableOrigin,
        request: &RequestBuilder,
        options: &CacheQueryOptions,
        cache_name: Option<&CacheName>,
        client: &RequestClient,
    ) -> Result<Option<CachedResponse>, CacheMatchError>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    fn delete_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &[u16],
        proxy_map: &StorageProxyMap,
    ) -> Result<bool, CacheStorageError<Self::Error>>;
}

/// <https://w3c.github.io/ServiceWorker/#dfn-request-response-list>
struct RequestResponseList {
    /// A list of tuples consisting of a request (a request) and a response (a response)
    list: Vec<(RequestBuilder, CachedResponse)>,
}

/// File holding a cache's entries inside the per-database directory owned
/// by the client storage registry. The directory's lifetime decides
/// persistence: the public storage directory survives restarts, the
/// private one is temporary.
const SNAPSHOT_FILE: &str = "cache-data.postcard";
const SNAPSHOT_VERSION: u32 = 1;

#[derive(Deserialize, Serialize)]
struct StoredCacheSnapshot {
    version: u32,
    entries: Vec<(RequestBuilder, CachedResponse)>,
}

/// Load a cache's persisted entries, if a readable snapshot exists.
fn load_snapshot(dir: &Path) -> Vec<(RequestBuilder, CachedResponse)> {
    let path = dir.join(SNAPSHOT_FILE);
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };
    match postcard::from_bytes::<StoredCacheSnapshot>(&bytes) {
        Ok(snapshot) if snapshot.version == SNAPSHOT_VERSION => snapshot
            .entries
            .into_iter()
            .map(|(mut request, response)| {
                // Clients and request bodies are session-scoped and must not
                // be revived from disk.
                request.client = None;
                request.body = None;
                (request, response)
            })
            .collect(),
        Ok(_) => {
            warn!("Ignoring cache snapshot with unknown version: {path:?}");
            Vec::new()
        },
        Err(error) => {
            warn!("Ignoring unreadable cache snapshot {path:?}: {error}");
            Vec::new()
        },
    }
}

/// Persist a cache's entries atomically (write to a temp file, then rename).
fn save_snapshot(dir: &Path, list: &[(RequestBuilder, CachedResponse)]) -> Result<(), String> {
    let snapshot = StoredCacheSnapshot {
        version: SNAPSHOT_VERSION,
        entries: list.to_vec(),
    };
    let bytes = postcard::to_stdvec(&snapshot).map_err(|error| error.to_string())?;
    let temp_path = dir.join(".cache-data.postcard.tmp");
    fs::write(&temp_path, bytes).map_err(|error| error.to_string())?;
    fs::rename(&temp_path, dir.join(SNAPSHOT_FILE)).map_err(|error| error.to_string())
}

/// <https://w3c.github.io/ServiceWorker/#request-matches-cached-item-algorithm>
fn request_matches_cached_item(
    query: &RequestBuilder,
    request: &RequestBuilder,
    response: &Response,
    options: &CacheQueryOptions,
) -> bool {
    // Step 1: If options["ignoreMethod"] is false and request’s method is not `GET`, return false.
    if !options.ignore_method && request.method != Method::GET {
        return false;
    }

    // Step 2: Let queryURL be requestQuery’s url.
    // Step 3: Let cachedURL be request’s url.
    // Step 4: If options["ignoreSearch"] is true, then:
    // Step 4.1: Set cachedURL’s query to the empty string.
    // Step 4.2: Set queryURL’s query to the empty string.
    let end = if options.ignore_search {
        Position::AfterPath
    } else {
        Position::AfterQuery
    };
    // Step 5: If queryURL does not equal cachedURL with the exclude fragment flag set, then return
    // false.
    if query.url[..end] != request.url[..end] {
        return false;
    }

    // Step 6: If response is null, options["ignoreVary"] is true, or response’s header list does
    // not contain `Vary`, then return true.
    if options.ignore_vary {
        return true;
    }
    // Step 7: Let fieldValues be the list containing the elements corresponding to the field-values
    // of the Vary header for the value of the header with name `Vary`.
    let Some(fields) = get_decode_and_split_header_name("vary", &response.headers) else {
        return true;
    };
    // Step 8: For each fieldValue in fieldValues:
    // Step 8.1: If fieldValue matches "*", or the combined value given fieldValue and request’s
    // header list does not match the combined value given fieldValue and requestQuery’s header
    // list, then return false.
    // Step 9: Return true.
    fields.iter().all(|field| {
        field != "*" &&
            get_value_from_header_list(field, &request.headers) ==
                get_value_from_header_list(field, &query.headers)
    })
}

impl RequestResponseList {
    /// <https://w3c.github.io/ServiceWorker/#query-cache-algorithm>
    fn query_cache<'a>(
        &'a self,
        request: Option<&'a RequestBuilder>,
        options: &'a CacheQueryOptions,
    ) -> impl Iterator<Item = &'a (RequestBuilder, CachedResponse)> {
        // Step 3: If the optional argument targetStorage is omitted, set storage to the
        // relevant request response list.
        // Step 5: For each requestResponse of storage:
        self.list
            .iter()
            .filter(move |(cached_request, cached_response)| {
                // Step 5.3: If Request Matches Cached Item with requestQuery, cachedRequest,
                // cachedResponse, and options returns true, then:
                request.is_none_or(|query| {
                    request_matches_cached_item(
                        query,
                        cached_request,
                        &cached_response.response,
                        options,
                    )
                })
            })
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-matchall>
    fn match_all(
        &self,
        mode: CacheMatchMode,
        request: Option<&RequestBuilder>,
        options: &CacheQueryOptions,
        origin: ImmutableOrigin,
        client: &RequestClient,
    ) -> Result<Vec<CachedResponse>, CacheMatchError> {
        let origin = Origin::Origin(origin);
        // Step 5.1: Let responses be an empty list.
        let mut responses = Vec::new();
        // Step 5.3.1: Let requestResponses be the result of running Query Cache with r and options.
        for (_, cached) in self.query_cache(request, options) {
            if matches!(mode, CacheMatchMode::All) || responses.is_empty() {
                // Steps 5.2.1.1 and 5.3.2.1: Add a copy of requestResponse’s response to responses.
                responses.push(cached.clone());
            }
            // Step 5.4: For each response of responses:
            // Step 5.4.1: If response’s type is "opaque" and cross-origin resource policy check with
            // promise’s relevant settings object’s origin, promise’s relevant settings object, "",
            // and response’s internal response returns blocked, then reject promise with a TypeError
            // and abort these steps.
            if cached.response.response_type == ResponseType::Opaque &&
                cross_origin_resource_policy_check(
                    &origin,
                    client,
                    cached.response.actual_response(),
                    ForNavigation::No,
                ) == CrossOriginResourcePolicy::Blocked
            {
                return Err(CacheMatchError::CrossOriginResourcePolicy);
            }
        }
        Ok(responses)
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    fn keys(
        &self,
        request: Option<&RequestBuilder>,
        options: &CacheQueryOptions,
    ) -> Vec<RequestBuilder> {
        // Step 5.3.1: Let requestResponses be the result of running Query Cache with r and
        // options.
        self.query_cache(request, options)
            // Steps 5.2.1.1 and 5.3.2.1: Add requestResponse’s request to requests.
            .map(|(cached_request, _)| cached_request.clone())
            .collect()
    }

    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations-algorithm>
    fn remove_matching(&mut self, request: &RequestBuilder, options: &CacheQueryOptions) -> bool {
        let previous_len = self.list.len();
        // Step 4.2.5.1: Set requestResponses to the result of running Query Cache with
        // operation’s request and operation’s options.
        // Step 4.2.5.2.1: Remove the item whose value matches requestResponse from cache.
        self.list.retain(|(cached_request, cached_response)| {
            !request_matches_cached_item(
                request,
                cached_request,
                &cached_response.response,
                options,
            )
        });
        self.list.len() != previous_len
    }

    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations-algorithm>
    fn put(&mut self, request: RequestBuilder, response: CachedResponse) -> Result<(), String> {
        // Step 4.2.6.3: If r’s url’s scheme is not one of "http" and "https", throw a TypeError.
        // Step 4.2.6.4: If r’s method is not `GET`, throw a TypeError.
        if !matches!(request.url.scheme(), "http" | "https") || request.method.as_str() != "GET" {
            return Err("Cache.put requires an HTTP(S) GET request".into());
        }
        // Step 4.2.6.6: Set requestResponses to the result of running Query Cache with operation’s
        // request.
        // Step 4.2.6.7.1: Remove the item whose value matches requestResponse from cache.
        self.remove_matching(&request, &CacheQueryOptions::default());
        // Step 4.2.6.8: Append operation’s request/operation’s response to cache.
        self.list.push((request, response));
        Ok(())
    }

    /// Applies the operation to this list and sends the result back to script.
    fn run(&mut self, operation: CacheOperation) {
        let (callback, response) = match operation {
            CacheOperation::Match {
                mode,
                request,
                options,
                origin,
                client,
                callback,
            } => {
                // <https://w3c.github.io/ServiceWorker/#cache-matchall>
                // Step 5: Run these substeps in parallel:
                let result = self.match_all(mode, request.as_deref(), &options, origin, &client);
                (
                    callback,
                    CacheOperationResponse::MatchResult { mode, result },
                )
            },
            CacheOperation::Keys {
                request,
                options,
                callback,
            } => {
                // <https://w3c.github.io/ServiceWorker/#cache-keys>
                // Step 5: Run these substeps in parallel:
                let requests = self.keys(request.as_deref(), &options);
                (callback, CacheOperationResponse::KeysResult(Ok(requests)))
            },
            CacheOperation::Put {
                request,
                response,
                opaque_body,
                callback,
            } => {
                let response = CachedResponse {
                    response,
                    opaque_body,
                };
                // <https://w3c.github.io/ServiceWorker/#cache-put>
                // Step 19.2.2: Invoke Batch Cache Operations with operations. If this throws an
                // exception, set errorData to the exception.
                let result = self.put(*request, response);
                (callback, CacheOperationResponse::PutResult(result))
            },
            CacheOperation::Delete {
                request,
                options,
                callback,
            } => {
                // <https://w3c.github.io/ServiceWorker/#cache-delete>
                // Step 12.2: Let requestResponses be the result of running Batch Cache Operations
                // with operations. If this throws an exception, set errorData to the exception.
                let deleted = self.remove_matching(&request, &options);
                (callback, CacheOperationResponse::DeleteResult(Ok(deleted)))
            },
        };
        if callback.send(response).is_err() {
            error!("Failed to send Cache operation response to script.");
        }
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct CacheId(u64);

enum CacheEvent {
    Operation(CacheId, Option<CacheOperation>),
    Released(CacheId),
}

impl Drop for CacheEvent {
    /// Reports an error to script if the storage thread stops before the operation runs.
    fn drop(&mut self) {
        let Self::Operation(_, operation) = self else {
            return;
        };
        let Some(operation) = operation.take() else {
            return;
        };
        let message = "The cache storage thread has stopped".to_owned();
        let (callback, response) = match operation {
            CacheOperation::Match { mode, callback, .. } => (
                callback,
                CacheOperationResponse::MatchResult {
                    mode,
                    result: Err(CacheMatchError::Storage(message)),
                },
            ),
            CacheOperation::Keys { callback, .. } => {
                (callback, CacheOperationResponse::KeysResult(Err(message)))
            },
            CacheOperation::Put { callback, .. } => {
                (callback, CacheOperationResponse::PutResult(Err(message)))
            },
            CacheOperation::Delete { callback, .. } => {
                (callback, CacheOperationResponse::DeleteResult(Err(message)))
            },
        };
        let _ = callback.send(response);
    }
}

struct CacheReference {
    id: CacheId,
    events: Sender<CacheEvent>,
}

impl CacheReference {
    /// Forwards operations to the storage thread with this cache's ID.
    fn handle(self: &Arc<Self>) -> Result<CacheHandle, CacheStorageError<()>> {
        let cache = Arc::clone(self);
        CacheHandle::new(move |message| {
            if let Ok(operation) = message {
                let _ = cache
                    .events
                    .send(CacheEvent::Operation(cache.id, Some(operation)));
            }
        })
        .map_err(|_| CacheStorageError::Internal(()))
    }
}

impl Drop for CacheReference {
    /// Queues cleanup when the name map and all open handles have dropped their references.
    fn drop(&mut self) {
        let _ = self.events.send(CacheEvent::Released(self.id));
    }
}

/// <https://infra.spec.whatwg.org/#string-is>
fn cache_database_name(cache_name: &[u16]) -> String {
    // A string a is or is identical to a string b if it consists of the same sequence of code units.
    const PREFIX: &str = "utf16:";
    if let Ok(name) = String::from_utf16(cache_name) &&
        !name.starts_with(PREFIX)
    {
        return name;
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(PREFIX.len() + 4 * cache_name.len());
    name.push_str(PREFIX);
    for &unit in cache_name {
        for shift in [12, 8, 4, 0] {
            name.push(char::from(HEX[usize::from((unit >> shift) & 0xf)]));
        }
    }
    name
}

/// Inverse of [`cache_database_name`]; `None` for malformed `utf16:` rows.
fn cache_name_from_database_name(name: &str) -> Option<CacheName> {
    const PREFIX: &str = "utf16:";
    if let Some(hex) = name.strip_prefix(PREFIX) {
        if hex.len() % 4 != 0 {
            return None;
        }
        let mut units = Vec::with_capacity(hex.len() / 4);
        for chunk in hex.as_bytes().chunks(4) {
            let chunk = std::str::from_utf8(chunk).ok()?;
            units.push(u16::from_str_radix(chunk, 16).ok()?);
        }
        return Some(units.into());
    }
    Some(name.encode_utf16().collect::<Vec<_>>().into())
}

pub struct MemCacheStorageEngine {
    /// “A name to cache map is an ordered map”
    /// <https://w3c.github.io/ServiceWorker/#dfn-name-to-cache-map>
    caches_by_origin: HashMap<ImmutableOrigin, IndexMap<CacheName, Arc<CacheReference>>>,
    caches: HashMap<CacheId, RequestResponseList>,
    /// The registry-owned directory holding each cache's snapshot.
    cache_dirs: HashMap<CacheId, PathBuf>,
    next_cache_id: u64,
    events: Sender<CacheEvent>,
    /// Origins whose persisted caches were already loaded this session.
    loaded_origins: HashSet<ImmutableOrigin>,
    /// Snapshots of hydrated persisted caches not read yet: listing a
    /// cache's name must not pay for loading its entries, so the
    /// snapshot loads lazily on the cache's first operation.
    pending_snapshots: HashMap<CacheId, PathBuf>,
}

impl MemCacheStorageEngine {
    /// Create (or reopen) the registry database for a cache, restore its
    /// snapshot and insert it into the name-to-cache map. The handle is
    /// created before anything is persisted or inserted, so a failure
    /// cannot leave behind a registered cache that `has`/`keys` can see
    /// but `open` rejected.
    fn create_cache_entry(
        &mut self,
        origin: &ImmutableOrigin,
        cache_name: CacheName,
        proxy_map: &StorageProxyMap,
    ) -> Result<(Arc<CacheReference>, CacheHandle), CacheStorageError<()>> {
        let id = CacheId(self.next_cache_id);
        self.next_cache_id += 1;
        let cache = Arc::new(CacheReference {
            id,
            events: self.events.clone(),
        });
        let handle = cache.handle()?;
        let Ok(response) = proxy_map
            .handle
            .create_database(proxy_map.bottle_id, cache_database_name(&cache_name))
            .recv()
        else {
            return Err(CacheStorageError::Internal(()));
        };
        let Ok((dir, _created)) = response else {
            return Err(CacheStorageError::Internal(()));
        };
        let list = RequestResponseList {
            list: load_snapshot(&dir),
        };
        self.cache_dirs.insert(id, dir);
        self.caches.insert(id, list);
        self.caches_by_origin
            .entry(origin.clone())
            .or_default()
            .insert(cache_name, Arc::clone(&cache));
        Ok((cache, handle))
    }

    /// Register a persisted cache found by listing: name and directory
    /// only, no registry writes and no snapshot load. The snapshot is
    /// read on the cache's first operation (see `pending_snapshots`).
    fn register_persisted_entry(
        &mut self,
        origin: &ImmutableOrigin,
        cache_name: CacheName,
        dir: PathBuf,
    ) {
        let id = CacheId(self.next_cache_id);
        self.next_cache_id += 1;
        let cache = Arc::new(CacheReference {
            id,
            events: self.events.clone(),
        });
        self.cache_dirs.insert(id, dir.clone());
        self.pending_snapshots.insert(id, dir);
        self.caches
            .insert(id, RequestResponseList { list: Vec::new() });
        self.caches_by_origin
            .entry(origin.clone())
            .or_default()
            .insert(cache_name, cache);
    }

    /// Reads a hydrated persisted cache's snapshot before its first use,
    /// whether that is one of its own operations or a match across caches.
    fn load_pending_snapshot(&mut self, id: CacheId) {
        if let Some(dir) = self.pending_snapshots.remove(&id) &&
            let Some(cache) = self.caches.get_mut(&id)
        {
            cache.list = load_snapshot(&dir);
        }
    }
}

impl CacheStorageEngine for MemCacheStorageEngine {
    type Error = ();

    /// Uses the cache ID so old handles still work after a name is deleted and reused.
    fn handle_event(&mut self, mut event: CacheEvent) {
        match event {
            CacheEvent::Operation(id, ref mut operation) => {
                let mutating = matches!(
                    operation.as_ref(),
                    Some(CacheOperation::Put { .. } | CacheOperation::Delete { .. })
                );
                self.load_pending_snapshot(id);
                if let Some(cache) = self.caches.get_mut(&id) {
                    cache.run(operation.take().unwrap());
                    if mutating &&
                        let Some(dir) = self.cache_dirs.get(&id) &&
                        let Err(error) = save_snapshot(dir, &cache.list)
                    {
                        warn!("Failed to persist cache snapshot in {dir:?}: {error}");
                    }
                }
            },
            CacheEvent::Released(id) => {
                self.caches.remove(&id);
                self.cache_dirs.remove(&id);
                self.pending_snapshots.remove(&id);
            },
        }
    }

    fn ensure_persisted_loaded(&mut self, origin: &ImmutableOrigin, proxy_map: &StorageProxyMap) {
        if self.loaded_origins.contains(origin) {
            return;
        }
        // On any failure keep the in-memory behaviour and retry next call.
        let Ok(Ok(entries)) = proxy_map.handle.list_databases(proxy_map.bottle_id).recv() else {
            warn!("Failed to list persisted caches for {origin:?}");
            return;
        };
        let mut persisted_names: Vec<CacheName> = Vec::new();
        let mut inserted_any = false;
        for (database_name, dir) in entries {
            let Some(cache_name) = cache_name_from_database_name(&database_name) else {
                warn!("Skipping malformed persisted cache name {database_name:?}");
                continue;
            };
            persisted_names.push(cache_name.clone());
            if self
                .caches_by_origin
                .get(origin)
                .is_some_and(|caches| caches.contains_key(&cache_name))
            {
                continue;
            }
            self.register_persisted_entry(origin, cache_name, dir);
            inserted_any = true;
        }
        if inserted_any {
            // `keys()` is creation order: persisted caches (listed in
            // registry creation order) precede any created this
            // session, even one opened before a retried hydration.
            if let Some(map) = self.caches_by_origin.get_mut(origin) {
                let old = std::mem::take(map);
                let mut reordered = IndexMap::with_capacity(old.len());
                for name in &persisted_names {
                    if let Some(cache) = old.get(name) {
                        reordered.insert(name.clone(), Arc::clone(cache));
                    }
                }
                for (name, cache) in old {
                    reordered.entry(name).or_insert(cache);
                }
                *map = reordered;
            }
        }
        self.loaded_origins.insert(origin.clone());
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    /// The parallel steps.
    fn has_cache(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &[u16],
    ) -> Result<bool, CacheStorageError<Self::Error>> {
        // Step 2.1:For each key → value of the relevant name to cache map:
        // Step 2.1.1: If cacheName matches key, resolve promise with true and abort these steps.
        // Step 2.2: Resolve promise with false.
        // Note: promise resolved in the callback in CacheStorage.
        Ok(self
            .caches_by_origin
            .get(origin)
            .is_some_and(|caches| caches.contains_key(cache_name)))
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    /// The parallel steps.
    fn open_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: CacheName,
        proxy_map: &StorageProxyMap,
    ) -> Result<CacheHandle, CacheStorageError<Self::Error>> {
        // Step 2.1: For each key → value of the relevant name to cache map:
        // Step 2.1.1: If cacheName matches key, then:
        if let Some(cache) = self
            .caches_by_origin
            .get(&origin)
            .and_then(|map| map.get(&cache_name))
        {
            // Step 2.1.1.1: Resolve promise with a new Cache object that represents value.
            // Note: promise resolved in script.
            // Step 2.1.1.2: Abort these steps.
            return cache.handle();
        }

        // Step 2.2: Let cache be a new request response list.
        // Step 2.3: Set the relevant name to cache map[cacheName] to cache.
        // If this cache write operation failed due to exceeding the granted quota limit,
        // reject promise with a QuotaExceededError and abort these steps.
        // Note: there are no quota checks storage side at this point.
        // Restores entries persisted in a previous session, if any.
        let (_cache, handle) = self.create_cache_entry(&origin, cache_name, proxy_map)?;

        // Step 2.4: Resolve promise with a new Cache object that represents cache.
        // Note: promise resolved in script.
        Ok(handle)
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    fn cache_names(&self, origin: &ImmutableOrigin) -> Vec<CacheName> {
        // Step 2.1: Let cacheKeys be the result of getting the keys of the relevant name to cache map.
        // Note: The items in the result ordered set are in the order that their corresponding entry
        // was added to the name to cache map.
        self.caches_by_origin
            .get(origin)
            .map(|caches| caches.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-match>
    fn match_across_caches(
        &mut self,
        origin: &ImmutableOrigin,
        request: &RequestBuilder,
        options: &CacheQueryOptions,
        cache_name: Option<&CacheName>,
        client: &RequestClient,
    ) -> Result<Option<CachedResponse>, CacheMatchError> {
        // The method steps walk the relevant name to cache map in order: once,
        // asking only the cache that options["cacheName"] names (and answering
        // undefined when there is no such cache), or once per cache when no
        // name was given. The map is in creation order.
        let caches: Vec<CacheId> = self
            .caches_by_origin
            .get(origin)
            .map(|caches| {
                caches
                    .iter()
                    .filter(|(name, _)| cache_name.is_none_or(|wanted| *name == wanted))
                    .map(|(_, cache)| cache.id)
                    .collect()
            })
            .unwrap_or_default();
        // For each cacheName → cache of the relevant name to cache map:
        for id in caches {
            self.load_pending_snapshot(id);
            let Some(cache) = self.caches.get(&id) else {
                continue;
            };
            // The match(request, options) method of the Cache interface, run for
            // this cache: its first response, once the cross-origin resource
            // policy check has passed.
            let mut responses = cache.match_all(
                CacheMatchMode::First,
                Some(request),
                options,
                origin.clone(),
                client,
            )?;
            // If response is not undefined, return response.
            if let Some(response) = responses.pop() {
                return Ok(Some(response));
            }
        }
        // Every cache answered undefined, or there was none to ask.
        Ok(None)
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    /// The "running the algorithm specified in has" part, and the parallel steps.
    fn delete_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &[u16],
        proxy: &StorageProxyMap,
    ) -> Result<bool, CacheStorageError<Self::Error>> {
        // Step 1: Let promise be the result of running the algorithm specified in has(cacheName) method with cacheName.
        // Step 2: Return the result of reacting to promise with a fulfillment handler that,
        // when called with argument cacheExists,
        // performs the following substeps:
        // Note: skipping th promise here.

        // Step 2.1: If cacheExists is false, then:
        // Step 2.1.1: Return false.
        let Some(caches) = self.caches_by_origin.get_mut(&origin) else {
            return Ok(false);
        };

        // Step 2.3: Run the following substeps in parallel:
        // Step 2.3.1: Remove the relevant name to cache map[cacheName].
        let removed = caches.shift_remove(cache_name);
        let has = removed.is_some();
        let removed_id = removed.map(|cache| cache.id);
        if caches.is_empty() {
            self.caches_by_origin.remove(&origin);
        }
        if let Some(id) = removed_id {
            self.pending_snapshots.remove(&id);
        }

        if has {
            let Ok(response) = proxy
                .handle
                .delete_database(proxy.bottle_id, cache_database_name(cache_name))
                .recv()
            else {
                return Err(CacheStorageError::Internal(()));
            };
            if response.is_err() {
                return Err(CacheStorageError::Internal(()));
            }
        }

        // Step 2.3.2: Resolve cacheJobPromise with true.
        // Note: promise resolved in script.
        Ok(has)
    }
}

pub trait CacheStorageThreadFactory {
    fn new() -> Self;
}

impl CacheStorageThreadFactory for CacheStorageThreadHandle {
    /// <https://html.spec.whatwg.org/multipage/#starting-a-new-parallel-queue>
    fn new() -> CacheStorageThreadHandle {
        // Current memory-only implementation needs no tempdir or config dir.
        let (generic_sender, generic_receiver) = generic_channel::channel().unwrap();
        let sender_clone = generic_sender.clone();
        // Step 1: Let parallelQueue be a new parallel queue.
        let (events_sender, events_receiver) = unbounded();
        // Step 2: Run the following steps in parallel:
        thread::Builder::new()
            .name("CacheStorageThread".to_owned())
            .spawn(move || {
                let engine = MemCacheStorageEngine {
                    caches_by_origin: Default::default(),
                    caches: HashMap::new(),
                    cache_dirs: HashMap::new(),
                    next_cache_id: 0,
                    events: events_sender,
                    loaded_origins: Default::default(),
                    pending_snapshots: HashMap::new(),
                };
                let mut cache_storage_thread = CacheStorageThread::new(
                    sender_clone,
                    generic_receiver,
                    events_receiver,
                    engine,
                );
                cache_storage_thread.start();
            })
            .expect("Thread spawning failed");

        CacheStorageThreadHandle::new(generic_sender)
    }
}

struct CacheStorageThread<E: CacheStorageEngine> {
    receiver: RoutedReceiver<CacheStorageThreadMessage>,
    events: Receiver<CacheEvent>,
    // Note: a sender to self might be required later for the storage engine.
    _sender: GenericSender<CacheStorageThreadMessage>,
    engine: E,
}

impl<E> CacheStorageThread<E>
where
    E: CacheStorageEngine,
{
    /// <https://html.spec.whatwg.org/multipage/#parallel-queue>
    pub fn new(
        _sender: GenericSender<CacheStorageThreadMessage>,
        receiver: GenericReceiver<CacheStorageThreadMessage>,
        events: Receiver<CacheEvent>,
        engine: E,
    ) -> CacheStorageThread<E> {
        CacheStorageThread {
            _sender,
            receiver: receiver.route_preserving_errors(),
            events,
            engine,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#starting-a-new-parallel-queue>
    pub fn start(&mut self) {
        // Step 2.1: While true:
        loop {
            let message = select! {
                recv(self.receiver) -> message => match message {
                    Ok(Ok(message)) => message,
                    _ => return,
                },
                recv(self.events) -> event => {
                    let Ok(event) = event else { return };
                    // Step 2.1.2: If steps is not nothing, then run steps.
                    self.engine.handle_event(event);
                    continue;
                },
            };
            match message {
                CacheStorageThreadMessage::HasCache {
                    cache_name,
                    callback,
                    proxy,
                    origin,
                } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-has>
                    // Step 2: Run the following substeps in parallel:
                    self.engine.ensure_persisted_loaded(&origin, &proxy);
                    let result = self.engine.has_cache(&origin, &cache_name);
                    if callback
                        .send(CacheStorageThreadResponse::HasCacheResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for HasCache message.");
                    }
                },
                CacheStorageThreadMessage::OpenCache {
                    cache_name,
                    callback,
                    proxy,
                    origin,
                } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-open>
                    // Step 2: Run the following substeps in parallel:
                    self.engine.ensure_persisted_loaded(&origin, &proxy);
                    let result = self.engine.open_cache(origin, cache_name, &proxy);
                    if callback
                        .send(CacheStorageThreadResponse::OpenCacheResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for OpenCache message.");
                    }
                },
                CacheStorageThreadMessage::CacheNames {
                    origin,
                    callback,
                    proxy,
                } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
                    // Step 2: Run the following substeps in parallel:
                    if let Some(proxy) = &proxy {
                        self.engine.ensure_persisted_loaded(&origin, proxy);
                    }
                    let names = self.engine.cache_names(&origin);
                    if callback
                        .send(CacheStorageThreadResponse::CacheNames(names))
                        .is_err()
                    {
                        error!("Failed to send response to script for CacheNames message.");
                    }
                },
                CacheStorageThreadMessage::DeleteCache {
                    cache_name,
                    callback,
                    proxy,
                    origin,
                } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-delete>
                    // Step 2.3: Run the following substeps in parallel:
                    self.engine.ensure_persisted_loaded(&origin, &proxy);
                    let result = self
                        .engine
                        .delete_cache(origin.clone(), &cache_name, &proxy);
                    if callback
                        .send(CacheStorageThreadResponse::DeleteCacheResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for DeleteCache message.");
                    }
                },
                CacheStorageThreadMessage::MatchAcrossCaches {
                    request,
                    options,
                    cache_name,
                    origin,
                    client,
                    callback,
                    proxy,
                } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-match>
                    // "Run the following substeps in parallel":
                    self.engine.ensure_persisted_loaded(&origin, &proxy);
                    let result = self.engine.match_across_caches(
                        &origin,
                        &request,
                        &options,
                        cache_name.as_ref(),
                        &client,
                    );
                    if callback
                        .send(CacheStorageThreadResponse::MatchAcrossCachesResult(result))
                        .is_err()
                    {
                        error!("Failed to send response to script for MatchAcrossCaches message.");
                    }
                },
                CacheStorageThreadMessage::Exit(sender) => {
                    let _ = sender.send(());
                    break;
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use http::{HeaderValue, header};
    use net_traits::blob_url_store::UrlWithBlobClaim;
    use net_traits::request::Referrer;
    use net_traits::response::ResponseBody;
    use net_traits::{ResourceFetchTiming, ResourceTimingType};
    use servo_url::ServoUrl;

    use super::{
        CachedResponse, RequestBuilder, Response, cache_database_name,
        cache_name_from_database_name, load_snapshot, save_snapshot,
    };

    #[test]
    fn snapshot_round_trip() {
        let url = ServoUrl::parse("https://example.com/asset.txt").unwrap();
        let request = RequestBuilder::new(
            None,
            UrlWithBlobClaim::for_url(url.clone()).unwrap(),
            Referrer::NoReferrer,
        );
        let mut response = Response::new(
            url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::None),
        );
        response
            .headers
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        *response.body.lock() = ResponseBody::Done(b"hello cache".to_vec());
        let entries = vec![(
            request,
            CachedResponse {
                response: Box::new(response),
                opaque_body: None,
            },
        )];

        let dir = tempfile::tempdir().unwrap();
        save_snapshot(dir.path(), &entries).unwrap();
        let loaded = load_snapshot(dir.path());

        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0.url.url(), url);
        assert_eq!(loaded[0].0.method, http::Method::GET);
        match &*loaded[0].1.response.body.lock() {
            ResponseBody::Done(bytes) => assert_eq!(bytes, b"hello cache"),
            other => panic!("expected a completed body, got {other:?}"),
        }
        assert_eq!(
            loaded[0]
                .1
                .response
                .headers
                .get(header::CONTENT_TYPE)
                .unwrap(),
            "text/plain"
        );
    }

    #[test]
    fn database_name_round_trip() {
        let cases: Vec<Vec<u16>> = vec![
            Vec::new(),
            "example".encode_utf16().collect(),
            "utf16:literal".encode_utf16().collect(),
            vec![0xd800],
            vec![0x0061, 0xdc00, 0x0062],
        ];
        for units in cases {
            let database_name = cache_database_name(&units);
            let decoded = cache_name_from_database_name(&database_name).unwrap();
            assert_eq!(&*decoded, &units[..], "database name: {database_name}");
        }
        assert!(cache_name_from_database_name("utf16:xyz").is_none());
        assert!(cache_name_from_database_name("utf16:abc").is_none());
    }

    #[test]
    fn snapshot_missing_or_corrupt_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_snapshot(dir.path()).is_empty());
        std::fs::write(dir.path().join(super::SNAPSHOT_FILE), b"not a snapshot").unwrap();
        assert!(load_snapshot(dir.path()).is_empty());
    }
}
