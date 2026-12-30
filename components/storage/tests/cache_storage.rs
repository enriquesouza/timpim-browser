/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::mpsc;

use servo_base::generic_channel;
use servo_base::generic_channel::GenericCallback;
use servo_url::ServoUrl;
use storage::{CacheStorageThreadFactory, ClientStorageThreadFactory, DataDirectory};
use storage_traits::cache_storage::{
    CacheName, CacheStorageThreadHandle, CacheStorageThreadMessage, CacheStorageThreadResponse,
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

    let client: ClientStorageThreadHandle =
        ClientStorageThreadFactory::new(&storage_directory);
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
    let client: ClientStorageThreadHandle =
        ClientStorageThreadFactory::new(&storage_directory);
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
