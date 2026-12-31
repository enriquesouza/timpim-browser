/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;

use dom_struct::dom_struct;
use http::Method;
use js::context::JSContext;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};
use servo_base::generic_channel::{GenericCallback, GenericSend};
use servo_url::ImmutableOrigin;
use storage_traits::cache_storage::{
    CacheMatchError, CacheMatchMode, CacheQueryOptions as StorageQueryOptions,
    CacheStorageThreadMessage, CacheStorageThreadResponse,
};
use storage_traits::client_storage::{StorageIdentifier, StorageProxyMap, StorageType};

use crate::dom::bindings::codegen::Bindings::CacheStorageBinding::CacheStorageMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::RequestInit;
use crate::dom::bindings::codegen::GenericBindings::CacheBinding::MultiCacheQueryOptions;
use crate::dom::bindings::codegen::UnionTypes::RequestOrUSVString;
use crate::dom::bindings::conversions::ToJSValConvertible;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::{BorrowedDOMString, CodeUnits, DOMString};
use crate::dom::fetch::request::Request;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::serviceworker::cache::Cache;
use crate::realms::enter_auto_realm;

const STORAGE_KEY_ERROR: &str = "Cannot obtain a storage key for CacheStorage.";

/// <https://w3c.github.io/ServiceWorker/#cachestorage>
#[dom_struct]
pub(crate) struct CacheStorage {
    reflector_: Reflector,

    #[no_trace]
    callback: RefCell<Option<GenericCallback<CacheStorageThreadResponse>>>,

    // Dequeue of pending promises for backend operations.
    pending_promises: RefCell<VecDeque<TracedPromise>>,
}

/// The code units of a cache name given as a `DOMString`, which is what the
/// storage side knows caches by. Goes through the JavaScript string, so a
/// name with lone surrogates keeps the code units it was written with.
fn code_units_of(cx: &mut CurrentRealm, name: &DOMString) -> Arc<[u16]> {
    rooted!(&in(cx) let mut value = UndefinedValue());
    name.to_jsval(cx, value.handle_mut());
    rooted!(&in(cx) let string = value.to_string());
    BorrowedDOMString::from_js_string(string.handle()).to_code_units(cx)
}

impl CacheStorage {
    fn new_inherited() -> CacheStorage {
        CacheStorage {
            reflector_: Reflector::new(),
            callback: Default::default(),
            pending_promises: Default::default(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<CacheStorage> {
        reflect_dom_object(cx, Box::new(CacheStorage::new_inherited()), global)
    }

    /// Setup the callback to the backend service, if this hasn't been done already.
    fn get_or_setup_callback(&self) -> GenericCallback<CacheStorageThreadResponse> {
        if let Some(cb) = self.callback.borrow().as_ref() {
            return cb.clone();
        }

        let global = self.global();
        let response_listener = Trusted::new(self);

        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let callback = GenericCallback::new(move |message| {
            let response_listener = response_listener.clone();
            let response = match message {
                Ok(inner) => Some(inner),
                Err(err) => {
                    error!("Error in CacheStorage callback {:?}.", err);
                    None
                },
            };
            task_source.queue(task!(set_request_result_to_database: move |cx| {
                let cache_storage = response_listener.root();
                cache_storage.handle_response(cx, response)
            }));
        })
        .expect("Could not create CacheStorage callback");

        *self.callback.borrow_mut() = Some(callback.clone());

        callback
    }

    /// <https://w3c.github.io/ServiceWorker/#cachestorage-interface>
    fn handle_response(&self, cx: &mut JSContext, response: Option<CacheStorageThreadResponse>) {
        let response = match response {
            Some(response) => response,
            None => {
                let Some(promise) = self
                    .pending_promises
                    .borrow_mut()
                    .pop_front()
                    .map(|promise| promise.root(cx))
                else {
                    error!("No pending promise for CacheStorage response.");
                    return;
                };
                promise.reject_error(
                    cx,
                    Error::Operation(Some("No response from CacheStorage backend.".to_string())),
                );
                return;
            },
        };
        match response {
            // <https://w3c.github.io/ServiceWorker/#cache-storage-has>
            // the steps resolving the promise with the result.
            // Note: spec forgets to queue a task see <https://github.com/w3c/ServiceWorker/issues/1831>
            CacheStorageThreadResponse::HasCacheResult(result) => {
                let Some(promise) = self
                    .pending_promises
                    .borrow_mut()
                    .pop_front()
                    .map(|promise| promise.root(cx))
                else {
                    debug_assert!(false, "No pending promise for HasCacheResult response.");
                    return;
                };
                let Ok(has_cache) = result else {
                    promise.reject_error(
                        cx,
                        Error::Operation(Some(
                            result
                                .err()
                                .unwrap_or_else(|| "HasCacheResult error".to_string()),
                        )),
                    );
                    return;
                };
                // Step 2.1:For each key → value of the relevant name to cache map:
                // Step 2.1.1: If cacheName matches key, resolve promise with true and abort these steps.
                // Step 2.2: Resolve promise with false.
                // Note: promise resolved with the result obtained in parallel.
                promise.resolve_native(cx, &has_cache);
            },
            // <https://w3c.github.io/ServiceWorker/#cache-storage-open>
            // the steps resolving the promise with the result.
            CacheStorageThreadResponse::OpenCacheResult(result) => {
                let Some(promise) = self
                    .pending_promises
                    .borrow_mut()
                    .pop_front()
                    .map(|promise| promise.root(cx))
                else {
                    debug_assert!(false, "No pending promise for OpenCacheResult response.");
                    return;
                };
                let handle = match result {
                    Ok(handle) => handle,
                    Err(error) => {
                        promise.reject_error(cx, Error::Operation(Some(error)));
                        return;
                    },
                };
                let global = promise.global();
                let mut realm = enter_auto_realm(cx, &*global);
                let cx = &mut realm.current_realm();
                let cache = Cache::new(cx, &global, handle);
                // Step 2.1.1.1: Resolve promise with a new Cache object that represents value.
                // Step 2.4: Resolve promise with a new Cache object that represents cache.
                promise.resolve_native(cx, &cache);
            },
            // <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
            CacheStorageThreadResponse::DeleteCacheResult(result) => {
                let Some(promise) = self
                    .pending_promises
                    .borrow_mut()
                    .pop_front()
                    .map(|promise| promise.root(cx))
                else {
                    debug_assert!(false, "No pending promise for DeleteCacheResult response.");
                    return;
                };
                let Ok(deleted) = result else {
                    promise.reject_error(
                        cx,
                        Error::Operation(Some(
                            result
                                .err()
                                .unwrap_or_else(|| "DeleteCacheResult error".to_string()),
                        )),
                    );
                    return;
                };
                // Step 2.1.1: Return false.
                // Step 2.3.2: Resolve cacheJobPromise with true.
                promise.resolve_native(cx, &deleted);
            },
            // <https://w3c.github.io/ServiceWorker/#cache-storage-match>
            CacheStorageThreadResponse::MatchAcrossCachesResult(result) => {
                let Some(promise) = self
                    .pending_promises
                    .borrow_mut()
                    .pop_front()
                    .map(|promise| promise.root(cx))
                else {
                    debug_assert!(
                        false,
                        "No pending promise for MatchAcrossCachesResult response."
                    );
                    return;
                };
                let cached = match result {
                    Ok(cached) => cached,
                    Err(CacheMatchError::CrossOriginResourcePolicy) => {
                        promise.reject_error(
                            cx,
                            Error::Type(
                                c"Cross-Origin-Resource-Policy blocked the cached response"
                                    .to_owned(),
                            ),
                        );
                        return;
                    },
                    Err(CacheMatchError::Storage(error)) => {
                        promise.reject_error(cx, Error::Operation(Some(error)));
                        return;
                    },
                };
                // The match(request, options) method of the Cache interface,
                // which answers undefined when the cache holds nothing for the
                // request.
                Cache::resolve_match_responses(
                    cx,
                    &promise.global(),
                    &promise,
                    CacheMatchMode::First,
                    cached.into_iter().collect(),
                );
            },
            // <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
            CacheStorageThreadResponse::CacheNames(cache_keys) => {
                let Some(promise) = self
                    .pending_promises
                    .borrow_mut()
                    .pop_front()
                    .map(|promise| promise.root(cx))
                else {
                    debug_assert!(false, "No pending promise for CacheNames response.");
                    return;
                };
                let cache_keys: Vec<_> = cache_keys.into_iter().map(CodeUnits).collect();
                // Step 2.2: Resolve promise with cacheKeys.
                promise.resolve_native(cx, &cache_keys);
            },
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-match>
    /// Step 2: Let r be the request `request` stands for.
    fn request_from_input(
        &self,
        cx: &mut CurrentRealm,
        input: RequestOrUSVString,
    ) -> Result<Dom<Request>, Error> {
        match input {
            // Step 2.1.1: Set r to request's request.
            RequestOrUSVString::Request(request) => Ok(Dom::from_ref(&*request)),
            // Step 2.2.1: Set r to the associated request of the result of invoking the initial
            // value of Request as constructor with request as its argument.
            input => {
                let settings = GlobalScope::from_current_realm(cx);
                Request::constructor(cx, &settings, None, input, &RequestInit::empty(), None)
                    .map(|request| Dom::from_ref(&*request))
            },
        }
    }
}

fn obtain_caches_proxy_map(
    global: &GlobalScope,
    origin: &ImmutableOrigin,
) -> Option<StorageProxyMap> {
    let handle = global.storage_threads().client_storage_handle();
    let message = handle
        .obtain_a_storage_bottle_map(
            StorageType::Local,
            global.webview_id(),
            StorageIdentifier::Caches,
            origin.clone(),
        )
        .recv();
    match message {
        Ok(Ok(proxy_map)) => Some(proxy_map),
        _ => None,
    }
}

/// <https://w3c.github.io/ServiceWorker/#relevant-name-to-cache-map>
fn relevant_name_to_cache_map(
    global: &GlobalScope,
) -> Result<(ImmutableOrigin, StorageProxyMap), Error> {
    // The relevant name to cache map for a CacheStorage object
    // is the name to cache map associated with the result of
    // running obtain a local storage bottle map with
    // the object’s relevant settings object and "caches".
    let origin = global
        .obtain_storage_key()
        .ok_or_else(|| Error::Security(Some(STORAGE_KEY_ERROR.to_owned())))?;
    let proxy_map = obtain_caches_proxy_map(global, &origin).ok_or_else(|| {
        Error::Operation(Some(
            "Could not obtain a local storage bottle map.".to_string(),
        ))
    })?;
    Ok((origin, proxy_map))
}

impl CacheStorageMethods<crate::DomTypeHolder> for CacheStorage {
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    fn Has(&self, cx: &mut JSContext, cache_name: BorrowedDOMString<'_>) -> RootedPromise {
        let global = self.global();

        // Step 1: Let promise be a new promise.
        let promise = Promise::new(cx, &global);

        // Step 2: Run the following substeps in parallel:
        let (origin, proxy_map) = match relevant_name_to_cache_map(&global) {
            Ok(result) => result,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::HasCache {
                cache_name: cache_name.to_code_units(cx),
                callback: self.get_or_setup_callback(),
                proxy: proxy_map,
                origin,
            })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return promise;
        }

        self.pending_promises
            .borrow_mut()
            .push_back(promise.to_traced());

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-open>
    fn Open(&self, cx: &mut JSContext, cache_name: BorrowedDOMString<'_>) -> RootedPromise {
        // Step 1: Let promise be a new promise.
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 2: Run the following substeps in parallel:
        let (origin, proxy_map) = match relevant_name_to_cache_map(&global) {
            Ok(result) => result,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::OpenCache {
                cache_name: cache_name.to_code_units(cx),
                callback: self.get_or_setup_callback(),
                proxy: proxy_map,
                origin,
            })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return promise;
        }

        self.pending_promises
            .borrow_mut()
            .push_back(promise.to_traced());

        // Step 3: Return promise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    fn Delete(&self, cx: &mut JSContext, cache_name: BorrowedDOMString<'_>) -> RootedPromise {
        // Step 1: Let promise be the result of running the algorithm specified in has(cacheName) method with cacheName.
        // Step 2: Return the result of reacting to promise with a fulfillment handler that,
        // when called with argument cacheExists, performs the following substeps:
        // Step 2.1: If cacheExists is false, then
        // Step 2.1.1: Return false.
        // Note: we skip the promise, and will run the equivalent steps directly in the backend.

        // Step 2.2: Let cacheJobPromise be a new promise.
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 3: Run the following substeps in parallel:
        let (origin, proxy_map) = match relevant_name_to_cache_map(&global) {
            Ok(result) => result,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::DeleteCache {
                cache_name: cache_name.to_code_units(cx),
                callback: self.get_or_setup_callback(),
                proxy: proxy_map,
                origin,
            })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return promise;
        }

        self.pending_promises
            .borrow_mut()
            .push_back(promise.to_traced());

        // Step 4: Return cacheJobPromise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    fn Keys(&self, cx: &mut JSContext) -> RootedPromise {
        let global = self.global();

        // Step 1: Let promise be a new promise.
        let promise = Promise::new(cx, &global);

        // Step 2: Run the following substeps in parallel:
        // Unlike has/open/delete, keys() could always answer from the
        // in-memory name map, so a bottle failure degrades to that
        // (proxy: None) instead of rejecting; only a missing storage
        // key rejects, as before.
        let origin = match global.obtain_storage_key() {
            Some(origin) => origin,
            None => {
                promise.reject_error(cx, Error::Security(Some(STORAGE_KEY_ERROR.to_owned())));
                return promise;
            },
        };
        let proxy_map = obtain_caches_proxy_map(&global, &origin);
        let callback = self.get_or_setup_callback();
        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::CacheNames {
                origin,
                callback,
                proxy: proxy_map,
            })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return promise;
        }

        self.pending_promises
            .borrow_mut()
            .push_back(promise.to_traced());

        // Step 3: Return promise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-match>
    fn Match(
        &self,
        cx: &mut CurrentRealm,
        request: RequestOrUSVString,
        options: &MultiCacheQueryOptions,
    ) -> RootedPromise {
        // Step 1: Let promise be a new promise.
        let promise = Promise::new_in_realm(cx);

        // Step 2: If the optional argument request is not omitted, then:
        let request = match self.request_from_input(cx, request) {
            Ok(request) => request,
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };

        // The match(request, options) method of the Cache interface, which the
        // storage thread runs for each cache, answers undefined at once when
        // r’s method is not `GET` and options["ignoreMethod"] is false. Nothing
        // is stored for such a request, so no cache needs to be asked.
        if request.request().method != Method::GET && !options.parent.ignoreMethod {
            promise.resolve_native(cx, &());
            return promise;
        }

        // Step 3: Return promise, and run the remainder of these steps in parallel:
        // the walk through the caches, which the storage thread makes itself.
        let global = self.global();
        let (origin, proxy_map) = match relevant_name_to_cache_map(&global) {
            Ok(result) => result,
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };
        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::MatchAcrossCaches {
                request: Box::new(request.for_cache(cx)),
                options: StorageQueryOptions {
                    ignore_method: options.parent.ignoreMethod,
                    ignore_search: options.parent.ignoreSearch,
                    ignore_vary: options.parent.ignoreVary,
                },
                cache_name: options
                    .cacheName
                    .as_ref()
                    .map(|name| code_units_of(cx, name)),
                origin,
                client: Box::new(global.request_client(None)),
                callback: self.get_or_setup_callback(),
                proxy: proxy_map,
            })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_owned())),
            );
            return promise;
        }

        self.pending_promises
            .borrow_mut()
            .push_back(promise.to_traced());

        promise
    }
}
