/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::mpsc;

use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::request::{
    InsecureRequestsPolicy, Origin, Referrer, RequestBuilder, RequestClient,
};
use net_traits::response::{Response, ResponseBody};
use net_traits::{ResourceFetchTiming, ResourceTimingType};
use servo_base::generic_channel;
use servo_base::generic_channel::GenericCallback;
use servo_url::ServoUrl;
use storage::{CacheStorageThreadFactory, ClientStorageThreadFactory, DataDirectory};
use storage_traits::cache_storage::{
    CacheMatchError, CacheName, CacheOperation, CacheOperationResponse, CacheQueryOptions,
    CacheStorageThreadHandle, CacheStorageThreadMessage, CacheStorageThreadResponse,
};
use storage_traits::client_storage::{
    ClientStorageThreadHandle, ClientStorageThreadMessage, StorageIdentifier, StorageProxyMap,
    StorageType,
};

#[test]
fn test_exit() {
    let handle: CacheStorageThreadHandle = CacheStorageThreadFactory::new();
    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(CacheStorageThreadMessage::Exit(sender.into()))
        .unwrap();
    receiver.recv().unwrap();

    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(1000));
}

fn cache_name(name: &str) -> CacheName {
    name.encode_utf16().collect::<Vec<_>>().into()
}

fn response_callback() -> (
    GenericCallback<CacheStorageThreadResponse>,
    mpsc::Receiver<CacheStorageThreadResponse>,
) {
    let (sender, receiver) = mpsc::channel();
    let callback = GenericCallback::new(move |message| {
        if let Ok(response) = message {
            let _ = sender.send(response);
        }
    })
    .unwrap();
    (callback, receiver)
}

fn obtain_caches_proxy(
    handle: &ClientStorageThreadHandle,
    origin: servo_url::ImmutableOrigin,
) -> StorageProxyMap {
    handle
        .obtain_a_storage_bottle_map(StorageType::Local, None, StorageIdentifier::Caches, origin)
        .recv()
        .unwrap()
        .unwrap()
}

fn exit_client(handle: &ClientStorageThreadHandle) {
    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(ClientStorageThreadMessage::Exit(sender))
        .unwrap();
    receiver.recv().unwrap();
}

fn exit_cache(handle: &CacheStorageThreadHandle) {
    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(CacheStorageThreadMessage::Exit(sender.into()))
        .unwrap();
    receiver.recv().unwrap();
}

/// Caches created before a restart are visible to has/keys/delete in a new
/// pair of storage threads, without an intervening open.
#[test]
fn test_persisted_caches_visible_after_restart_without_open() {
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let origin = ServoUrl::parse("https://example.com").unwrap().origin();

    let client: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);
    let cache: CacheStorageThreadHandle = CacheStorageThreadFactory::new();
    let proxy = obtain_caches_proxy(&client, origin.clone());

    let (callback, responses) = response_callback();
    cache
        .send(CacheStorageThreadMessage::OpenCache {
            cache_name: cache_name("persisted"),
            callback,
            proxy,
            origin: origin.clone(),
        })
        .unwrap();
    assert!(matches!(
        responses.recv().unwrap(),
        CacheStorageThreadResponse::OpenCacheResult(Ok(_))
    ));
    exit_cache(&cache);
    exit_client(&client);

    // Restart both threads on the same directory; do not open the cache.
    let client: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);
    let cache: CacheStorageThreadHandle = CacheStorageThreadFactory::new();
    let proxy = obtain_caches_proxy(&client, origin.clone());

    let (callback, responses) = response_callback();
    cache
        .send(CacheStorageThreadMessage::HasCache {
            cache_name: cache_name("persisted"),
            callback,
            proxy: proxy.clone(),
            origin: origin.clone(),
        })
        .unwrap();
    assert!(matches!(
        responses.recv().unwrap(),
        CacheStorageThreadResponse::HasCacheResult(Ok(true))
    ));

    let (callback, responses) = response_callback();
    cache
        .send(CacheStorageThreadMessage::CacheNames {
            origin: origin.clone(),
            callback,
            proxy: Some(proxy.clone()),
        })
        .unwrap();
    let CacheStorageThreadResponse::CacheNames(names) = responses.recv().unwrap() else {
        panic!("Expected CacheNames response");
    };
    assert_eq!(names, [cache_name("persisted")]);

    let (callback, responses) = response_callback();
    cache
        .send(CacheStorageThreadMessage::DeleteCache {
            cache_name: cache_name("persisted"),
            callback,
            proxy,
            origin: origin.clone(),
        })
        .unwrap();
    assert!(matches!(
        responses.recv().unwrap(),
        CacheStorageThreadResponse::DeleteCacheResult(Ok(true))
    ));
    exit_cache(&cache);
    exit_client(&client);
}

fn request_for(url: &ServoUrl) -> RequestBuilder {
    RequestBuilder::new(
        None,
        UrlWithBlobClaim::for_url(url.clone()).unwrap(),
        Referrer::NoReferrer,
    )
}

fn response_with_body(url: &ServoUrl, body: &str) -> Response {
    let response = Response::new(
        url.clone(),
        ResourceFetchTiming::new(ResourceTimingType::None),
    );
    *response.body.lock() = ResponseBody::Done(body.as_bytes().to_vec());
    response
}

fn body_of(response: &Response) -> Option<Vec<u8>> {
    match &*response.body.lock() {
        ResponseBody::Done(bytes) => Some(bytes.clone()),
        _ => None,
    }
}

fn request_client(origin: servo_url::ImmutableOrigin) -> RequestClient {
    RequestClient {
        preloaded_resources: Default::default(),
        policy_container: Default::default(),
        origin: Origin::Origin(origin),
        is_nested_browsing_context: false,
        insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
        upgrade_insecure_navigations_set: Default::default(),
        has_trustworthy_ancestor_origin: false,
        network_partition_key: None,
    }
}

/// Opens a cache and stores one response in it; its body is the cache's name.
fn open_cache_with_response(
    cache: &CacheStorageThreadHandle,
    proxy: &StorageProxyMap,
    origin: servo_url::ImmutableOrigin,
    url: &ServoUrl,
    name: &str,
) {
    let (callback, responses) = response_callback();
    cache
        .send(CacheStorageThreadMessage::OpenCache {
            cache_name: cache_name(name),
            callback,
            proxy: proxy.clone(),
            origin,
        })
        .unwrap();
    let CacheStorageThreadResponse::OpenCacheResult(Ok(handle)) = responses.recv().unwrap() else {
        panic!("Expected the cache {name} to open");
    };
    let (sender, receiver) = mpsc::channel();
    let callback = GenericCallback::new(move |message| {
        if let Ok(response) = message {
            let _ = sender.send(response);
        }
    })
    .unwrap();
    handle
        .send(CacheOperation::Put {
            request: Box::new(request_for(url)),
            response: Box::new(response_with_body(url, name)),
            opaque_body: None,
            callback,
        })
        .unwrap();
    assert!(matches!(
        receiver.recv().unwrap(),
        CacheOperationResponse::PutResult(Ok(()))
    ));
}

/// Asks `caches.match()` and returns the body of the response it settled with.
fn match_across_caches(
    cache: &CacheStorageThreadHandle,
    proxy: &StorageProxyMap,
    origin: servo_url::ImmutableOrigin,
    url: &ServoUrl,
    only: Option<&str>,
) -> Result<Option<Vec<u8>>, CacheMatchError> {
    let (callback, responses) = response_callback();
    cache
        .send(CacheStorageThreadMessage::MatchAcrossCaches {
            request: Box::new(request_for(url)),
            options: CacheQueryOptions::default(),
            cache_name: only.map(cache_name),
            origin: origin.clone(),
            client: Box::new(request_client(origin)),
            callback,
            proxy: proxy.clone(),
        })
        .unwrap();
    let CacheStorageThreadResponse::MatchAcrossCachesResult(result) = responses.recv().unwrap()
    else {
        panic!("Expected a match response");
    };
    result.map(|cached| cached.and_then(|cached| body_of(&cached.response)))
}

fn cache_names(
    cache: &CacheStorageThreadHandle,
    proxy: &StorageProxyMap,
    origin: servo_url::ImmutableOrigin,
) -> Vec<CacheName> {
    let (callback, responses) = response_callback();
    cache
        .send(CacheStorageThreadMessage::CacheNames {
            origin,
            callback,
            proxy: Some(proxy.clone()),
        })
        .unwrap();
    let CacheStorageThreadResponse::CacheNames(names) = responses.recv().unwrap() else {
        panic!("Expected CacheNames response");
    };
    names
}

/// `caches.match()` is one operation on the storage thread: it answers with
/// the first cache created that holds the request, asks only the cache that
/// `cacheName` names when there is one, and creates no cache doing so.
#[test]
fn test_match_across_caches_opens_no_cache() {
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let origin = ServoUrl::parse("https://example.com").unwrap().origin();
    let url = ServoUrl::parse("https://example.com/asset.txt").unwrap();

    let client: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);
    let cache: CacheStorageThreadHandle = CacheStorageThreadFactory::new();
    let proxy = obtain_caches_proxy(&client, origin.clone());

    for name in ["first", "second"] {
        open_cache_with_response(&cache, &proxy, origin.clone(), &url, name);
    }

    // No name given: the first cache created that holds the request answers.
    assert_eq!(
        match_across_caches(&cache, &proxy, origin.clone(), &url, None).unwrap(),
        Some(b"first".to_vec())
    );
    // A name given: only that cache is asked, although an earlier one holds
    // the request too.
    assert_eq!(
        match_across_caches(&cache, &proxy, origin.clone(), &url, Some("second")).unwrap(),
        Some(b"second".to_vec())
    );
    // A name given that no cache has: undefined.
    assert_eq!(
        match_across_caches(&cache, &proxy, origin.clone(), &url, Some("missing")).unwrap(),
        None
    );
    // Nothing above created a cache.
    assert_eq!(
        cache_names(&cache, &proxy, origin.clone()),
        [cache_name("first"), cache_name("second")]
    );
    exit_cache(&cache);
    exit_client(&client);

    // After a restart, a cache persisted earlier is matched without an open.
    let client: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);
    let cache: CacheStorageThreadHandle = CacheStorageThreadFactory::new();
    let proxy = obtain_caches_proxy(&client, origin.clone());
    assert_eq!(
        match_across_caches(&cache, &proxy, origin.clone(), &url, Some("first")).unwrap(),
        Some(b"first".to_vec())
    );
    assert_eq!(
        cache_names(&cache, &proxy, origin.clone()),
        [cache_name("first"), cache_name("second")]
    );
    exit_cache(&cache);
    exit_client(&client);
}
