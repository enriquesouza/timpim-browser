/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::PropertyKey;
use js::jsval::{JSVal, UndefinedValue};
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use js::rust::wrappers2::{GetArrayLength, JS_IndexToId};
use script_bindings::js::JS_GetPropertyById;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};
use servo_base::generic_channel::{GenericCallback, GenericSend};
use servo_url::ImmutableOrigin;
use storage_traits::cache_storage::{CacheStorageThreadMessage, CacheStorageThreadResponse};
use storage_traits::client_storage::{StorageIdentifier, StorageProxyMap, StorageType};

use crate::dom::bindings::codegen::Bindings::CacheBinding::CacheMethods;
use crate::dom::bindings::codegen::Bindings::CacheStorageBinding::CacheStorageMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::RequestInit;
use crate::dom::bindings::codegen::GenericBindings::CacheBinding::{
    CacheQueryOptions, MultiCacheQueryOptions,
};
use crate::dom::bindings::codegen::UnionTypes::RequestOrUSVString;
use crate::dom::bindings::conversions::{ToJSValConvertible, root_from_handlevalue};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::{BorrowedDOMString, CodeUnits, DOMString};
use crate::dom::bindings::utils::to_frozen_array;
use crate::dom::fetch::request::Request;
use crate::dom::fetch::response::Response;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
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

/// What a `caches.match` or `caches.matchAll` call is looking for.
#[derive(JSTraceable, MallocSizeOf)]
enum CacheStorageQuery {
    /// `match()`: the first matching response, or undefined.
    First(Dom<Request>),
    /// `matchAll()`: every matching response, across every cache.
    All(Option<Dom<Request>>),
}

/// State threaded through the caches of a `caches.match` or `caches.matchAll`.
/// The caches are visited one at a time, in creation order, and each is asked
/// through `Cache.match`/`Cache.matchAll`, which already runs the match
/// algorithm for it.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct CacheStorageMatchState {
    storage: Dom<CacheStorage>,
    result: TracedPromise,
    query: CacheStorageQuery,
    ignore_search: bool,
    ignore_method: bool,
    ignore_vary: bool,
    /// The caches not visited yet, and the only one asked when `cacheName` was
    /// given, as the exact code units their names are stored under.
    #[no_trace]
    #[ignore_malloc_size_of = "cache names are owned by the storage side"]
    names: VecDeque<Arc<[u16]>>,
    #[no_trace]
    #[ignore_malloc_size_of = "cache names are owned by the storage side"]
    cache_name: Option<Arc<[u16]>>,
    /// The responses found so far; only `matchAll` collects more than one.
    responses: Vec<Dom<Response>>,
}

/// Reads the array `keys()` resolves with and starts walking the caches.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct CacheStorageMatchNamesHandler {
    state: RefCell<Option<CacheStorageMatchState>>,
}

impl Callback for CacheStorageMatchNamesHandler {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        let mut state = self
            .state
            .borrow_mut()
            .take()
            .expect("The fulfillment handler runs once");
        let names = array_elements(cx, value, |cx, element| {
            if !element.get().is_string() {
                return Err(Error::Type(c"Cache names are not strings".to_owned()));
            }
            rooted!(&in(cx) let string = element.to_string());
            Ok(BorrowedDOMString::from_js_string(string.handle()).to_code_units(cx))
        });
        match names {
            Ok(names) => {
                state.names = names.into_iter().collect();
                // Step 4: If options["cacheName"] exists, then:
                if let Some(cache_name) = &state.cache_name {
                    // Step 4.2: Set caches to a list containing only the cache named
                    // options["cacheName"]. Step 4.1 (no such cache) leaves the list
                    // empty too, which resolves like an exhausted walk: with undefined,
                    // or with an empty array for matchAll.
                    state.names.retain(|name| name == cache_name);
                }
                CacheStorage::match_next_cache(cx, state);
            },
            Err(error) => state.result.root(cx).reject_error(cx, error),
        }
    }
}

/// Opens the next cache and asks it for the request.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct CacheStorageMatchOpenedHandler {
    state: RefCell<Option<CacheStorageMatchState>>,
}

impl Callback for CacheStorageMatchOpenedHandler {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        let state = self
            .state
            .borrow_mut()
            .take()
            .expect("The fulfillment handler runs once");
        match root_from_handlevalue::<Cache>(cx, value) {
            Ok(cache) => CacheStorage::match_in_cache(cx, state, &cache),
            Err(()) => {
                state.result.root(cx).reject_error(
                    cx,
                    Error::Type(c"open() did not resolve with a Cache".to_owned()),
                );
            },
        }
    }
}

/// Collects what one cache answered and moves on to the next one.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct CacheStorageMatchedHandler {
    state: RefCell<Option<CacheStorageMatchState>>,
}

impl Callback for CacheStorageMatchedHandler {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        let mut state = self
            .state
            .borrow_mut()
            .take()
            .expect("The fulfillment handler runs once");
        let first = matches!(state.query, CacheStorageQuery::First(_));
        if first {
            // Step 4.1: If the result of running the query cache algorithm is not null,
            // resolve promise with the result of running the match algorithm.
            if value.get().is_undefined() {
                CacheStorage::match_next_cache(cx, state);
            } else {
                state.result.root(cx).resolve_native(cx, &value);
            }
            return;
        }
        let responses = array_elements(cx, value, |cx, element| {
            root_from_handlevalue::<Response>(cx, element)
                .map(|response| Dom::from_ref(&*response))
                .map_err(|()| {
                    Error::Type(c"Cache.matchAll did not resolve with Responses".to_owned())
                })
        });
        match responses {
            Ok(mut responses) => {
                state.responses.append(&mut responses);
                CacheStorage::match_next_cache(cx, state);
            },
            Err(error) => state.result.root(cx).reject_error(cx, error),
        }
    }
}

/// Hands the rejection of any step of the walk to the caller.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct CacheStorageMatchRejectionHandler {
    result: TracedPromise,
}

impl Callback for CacheStorageMatchRejectionHandler {
    fn callback(&self, cx: &mut CurrentRealm, reason: HandleValue) {
        self.result.root(cx).reject_native(cx, &reason);
    }
}

/// The code units of a cache name given as a `DOMString`, which is what the
/// storage side knows caches by.
fn code_units_of(cx: &mut CurrentRealm, name: &DOMString) -> Arc<[u16]> {
    rooted!(&in(cx) let mut value = UndefinedValue());
    name.to_jsval(cx, value.handle_mut());
    rooted!(&in(cx) let string = value.to_string());
    BorrowedDOMString::from_js_string(string.handle()).to_code_units(cx)
}

/// Run `convert` on every element of the array `value`, in order. Reads back
/// what `keys()` and `Cache.matchAll()` resolve with.
#[expect(unsafe_code)]
fn array_elements<T>(
    cx: &mut CurrentRealm,
    value: HandleValue,
    mut convert: impl FnMut(&mut CurrentRealm, HandleValue) -> Result<T, Error>,
) -> Result<Vec<T>, Error> {
    if !value.get().is_object() {
        return Err(Error::Type(c"Not an array".to_owned()));
    }
    rooted!(&in(cx) let object = value.to_object());
    let mut length = 0;
    if !unsafe { GetArrayLength(cx, object.handle(), &mut length) } {
        return Err(Error::JSFailed);
    }
    let mut items = Vec::with_capacity(length as usize);
    for index in 0..length {
        rooted!(&in(cx) let mut id: PropertyKey);
        if !unsafe { JS_IndexToId(cx, index, id.handle_mut()) } {
            return Err(Error::JSFailed);
        }
        rooted!(&in(cx) let mut element = UndefinedValue());
        if !JS_GetPropertyById(cx, object.handle(), id.handle(), element.handle_mut()) {
            return Err(Error::JSFailed);
        }
        items.push(convert(cx, element.handle())?);
    }
    Ok(items)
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

    /// The parallel steps of <https://w3c.github.io/ServiceWorker/#cache-storage-open>,
    /// for a name that is already in code units.
    fn open_cache(&self, cache_name: Arc<[u16]>, promise: &RootedPromise) -> Result<(), Error> {
        let global = self.global();
        let (origin, proxy_map) = relevant_name_to_cache_map(&global)?;
        global
            .storage_threads()
            .send(CacheStorageThreadMessage::OpenCache {
                cache_name,
                callback: self.get_or_setup_callback(),
                proxy: proxy_map,
                origin,
            })
            .map_err(|_| Error::Operation(Some("Could not run the parallel steps.".to_string())))?;
        self.pending_promises
            .borrow_mut()
            .push_back(promise.to_traced());
        Ok(())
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

    /// Step 2 of <https://w3c.github.io/ServiceWorker/#cache-storage-match> and
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-matchall>: return the
    /// promise and walk the caches. The walk starts with `keys()`, which answers
    /// in creation order.
    fn start_match(
        &self,
        cx: &mut CurrentRealm,
        promise: RootedPromise,
        query: CacheStorageQuery,
        options: &MultiCacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();
        let state = CacheStorageMatchState {
            storage: Dom::from_ref(self),
            result: promise.to_traced(),
            query,
            ignore_search: options.parent.ignoreSearch,
            ignore_method: options.parent.ignoreMethod,
            ignore_vary: options.parent.ignoreVary,
            names: VecDeque::new(),
            cache_name: options
                .cacheName
                .as_ref()
                .map(|name| code_units_of(cx, name)),
            responses: Vec::new(),
        };
        let names = self.Keys(cx);
        let handler = PromiseNativeHandler::new(
            cx,
            &global,
            Some(Box::new(CacheStorageMatchNamesHandler {
                state: RefCell::new(Some(state)),
            })),
            Some(Box::new(CacheStorageMatchRejectionHandler {
                result: promise.to_traced(),
            })),
        );
        names.append_native_handler(cx, &handler);
        promise
    }

    /// Step 4 of <https://w3c.github.io/ServiceWorker/#cache-storage-match>: visit
    /// the next cache in creation order, or settle the promise once they are
    /// exhausted.
    fn match_next_cache(cx: &mut CurrentRealm, mut state: CacheStorageMatchState) {
        let Some(name) = state.names.pop_front() else {
            // Step 5: Resolve promise with result.
            let result = state.result.root(cx);
            match state.query {
                // Step 3: Let result be undefined.
                CacheStorageQuery::First(_) => result.resolve_native(cx, &()),
                CacheStorageQuery::All(_) => {
                    let global = result.global();
                    let mut realm = enter_auto_realm(cx, &*global);
                    let cx = &mut realm.current_realm();
                    rooted!(&in(cx) let mut array: JSVal);
                    to_frozen_array(cx, &state.responses, array.handle_mut());
                    result.resolve_native(cx, &array.handle());
                },
            }
            return;
        };
        let storage = DomRoot::from_ref(&*state.storage);
        let result = state.result.clone();
        // open() gets a promise of its own, resolved with the Cache object;
        // the caller's promise only ever sees what a cache answers.
        let opened = Promise::new_in_realm(cx);
        if let Err(error) = storage.open_cache(name, &opened) {
            result.root(cx).reject_error(cx, error);
            return;
        }
        let handler = PromiseNativeHandler::new(
            cx,
            &storage.global(),
            Some(Box::new(CacheStorageMatchOpenedHandler {
                state: RefCell::new(Some(state)),
            })),
            Some(Box::new(CacheStorageMatchRejectionHandler { result })),
        );
        opened.append_native_handler(cx, &handler);
    }

    /// Ask one cache through `Cache.match`/`Cache.matchAll`, which run the match
    /// algorithm (<https://w3c.github.io/ServiceWorker/#cache-match>) for it.
    fn match_in_cache(cx: &mut CurrentRealm, state: CacheStorageMatchState, cache: &Cache) {
        let options = CacheQueryOptions {
            ignoreSearch: state.ignore_search,
            ignoreMethod: state.ignore_method,
            ignoreVary: state.ignore_vary,
        };
        let matched = match &state.query {
            CacheStorageQuery::First(request) => cache.Match(
                cx,
                RequestOrUSVString::Request(DomRoot::from_ref(&**request)),
                &options,
            ),
            CacheStorageQuery::All(request) => cache.MatchAll(
                cx,
                request
                    .as_ref()
                    .map(|request| RequestOrUSVString::Request(DomRoot::from_ref(&**request))),
                &options,
            ),
        };
        let result = state.result.clone();
        let handler = PromiseNativeHandler::new(
            cx,
            &cache.global(),
            Some(Box::new(CacheStorageMatchedHandler {
                state: RefCell::new(Some(state)),
            })),
            Some(Box::new(CacheStorageMatchRejectionHandler { result })),
        );
        matched.append_native_handler(cx, &handler);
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
        if let Err(err) = self.open_cache(cache_name.to_code_units(cx), &promise) {
            promise.reject_error(cx, err);
        }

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

        // Step 3: Return promise, and run the remainder of these steps in parallel.
        self.start_match(cx, promise, CacheStorageQuery::First(request), options)
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-matchall>
    fn MatchAll(
        &self,
        cx: &mut CurrentRealm,
        request: Option<RequestOrUSVString>,
        options: &MultiCacheQueryOptions,
    ) -> RootedPromise {
        // Step 1: Let promise be a new promise.
        let promise = Promise::new_in_realm(cx);

        // Step 2: If the optional argument request is not omitted, then:
        let request = match request
            .map(|input| self.request_from_input(cx, input))
            .transpose()
        {
            Ok(request) => request,
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };

        // Step 3: Return promise, and run the remainder of these steps in parallel.
        self.start_match(cx, promise, CacheStorageQuery::All(request), options)
    }
}
