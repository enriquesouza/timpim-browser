/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use crossbeam_channel::Sender;
use http::header::CACHE_CONTROL;
use http::{HeaderValue, Method, StatusCode};
use http_body_util::combinators::BoxBody;
use hyper::body::Incoming;
use hyper::{Request as HyperRequest, Response as HyperResponse};
use net::async_runtime::{self, spawn_blocking_task, spawn_task};
use net::fetch::methods::FetchContext;
use net::http_cache::CacheKey;
use net::test_util::{make_body, make_server};
use net_traits::request::{CacheMode, Referrer, RequestBuilder};
use net_traits::response::ResponseBody;
use parking_lot::Mutex;
use redb::{ReadableDatabase, ReadableTable};
use servo_base::id::TEST_PIPELINE_ID;
use servo_config::prefs::Preferences;
use servo_url::ServoUrl;

use crate::{fetch_with_context, new_fetch_context_with_cache};

/// Fetches `body` through `fetch_context` and returns the cache key and the body bytes.
fn fetch_cached_response(fetch_context: &mut FetchContext, body: Vec<u8>) -> (CacheKey, Vec<u8>) {
    let handler_body = body.clone();
    let handler =
        move |_request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=36000"));
            *response.body_mut() = make_body(handler_body.clone());
            *response.status_mut() = StatusCode::OK;
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .cache_mode(CacheMode::ForceCache)
        .origin(url.origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let key = CacheKey::from_url(url.url());
    let _response = fetch_with_context(request, fetch_context);
    server.close();
    (key, body)
}

const DISK_CACHE_TABLE: redb::TableDefinition<'static, &str, &[u8]> =
    redb::TableDefinition::new("disk_cache");

/// Reads the serialized blob stored for `key` in the redb cache. The caller must have dropped
/// every `DiskCache` using this directory first (redb only allows one open `Database` per file).
fn redb_cache_entry_data(cache_directory: &std::path::Path, key: &CacheKey) -> Vec<u8> {
    let database = redb::Database::open(cache_directory.join("cache.redb")).unwrap();
    let read_txn = database.begin_read().unwrap();
    let table = read_txn.open_table(DISK_CACHE_TABLE).unwrap();
    table.get(key.as_ref()).unwrap().unwrap().value().to_vec()
}

/// Creates a legacy `cache.sqlite3` with the exact schema used before the redb migration.
fn create_legacy_sqlite_cache(path: &std::path::Path, rows: &[(&str, Vec<u8>, i64, i64)]) {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute(
            "CREATE TABLE disk_cache (
                 key TEXT NOT NULL PRIMARY KEY,
                 data BLOB NOT NULL,
                 size INTEGER NOT NULL,
                 insertion_timestamp INTEGER NOT NULL
             )",
            (),
        )
        .unwrap();
    for (key, data, size, insertion_timestamp) in rows {
        connection
            .execute(
                "INSERT INTO disk_cache (key, data, size, insertion_timestamp)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![*key, data.as_slice(), *size, *insertion_timestamp],
            )
            .unwrap();
    }
}

fn cache_key(url: &str) -> CacheKey {
    CacheKey::from_url(ServoUrl::parse(url).unwrap())
}

#[test]
fn simple_disk_restore() {
    let _runtime = async_runtime::init_async_runtime();
    let disk_cache_folder = tempfile::tempdir().unwrap();
    let disk_cache_path = disk_cache_folder.path().to_owned();

    servo_config::prefs::set(Preferences {
        network_http_cache_size: 1,
        network_http_disk_cache_enabled: true,
        ..Default::default()
    });

    let mut fetch_context = new_fetch_context_with_cache(None, None, None, Some(disk_cache_path));
    {
        let cache = &fetch_context.state.http_cache;
        let disk_cache = cache.disk_cache();
        assert!(disk_cache.is_some());
        let disk_cache = disk_cache.unwrap();
        assert!(disk_cache.keys_in_database().is_empty());
    }

    let mut key_to_bytes: HashMap<CacheKey, Vec<u8>> = HashMap::new();

    // Put 4 elements in the cache. As the memory size is 1, 3 should be evicted.
    for _i in 0..4 {
        let mut bytes = [0u8; 10];
        rand::fill(&mut bytes);
        let handler =
            move |_request: HyperRequest<Incoming>,
                  response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
                response
                    .headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=36000"));
                *response.body_mut() = make_body(bytes.to_vec());
                *response.status_mut() = StatusCode::OK;
            };
        let (server, url) = make_server(handler);

        let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .method(Method::GET)
            .cache_mode(CacheMode::ForceCache)
            .origin(url.origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .policy_container(Default::default())
            .build();

        key_to_bytes.insert(CacheKey::from_url(url.url()), bytes.to_vec());

        let _response = fetch_with_context(request, &mut fetch_context);
        server.close();
    }

    let disk_cache = fetch_context.state.http_cache.disk_cache();
    assert!(disk_cache.is_some());
    let disk_cache = disk_cache.unwrap();
    let disk_cache_clone = disk_cache.clone();

    // Preventing race as sending to disk cache is lazy
    let now = Instant::now();
    while Instant::now() < now + Duration::from_secs(3) {
        if disk_cache_clone.keys_in_database().len() == 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    let values_in_database = disk_cache.keys_in_database();
    assert_eq!(values_in_database.len(), 3);
    let value1 = values_in_database[0].clone();
    let value2 = values_in_database[1].clone();

    let (sender1, receiver1) = crossbeam_channel::unbounded();
    let (sender2, receiver2) = crossbeam_channel::unbounded();

    let key_to_bytes = Arc::new(Mutex::new(key_to_bytes));

    let state = fetch_context.state.clone();
    let key_to_bytes_clone = key_to_bytes.clone();
    spawn_task(async move {
        let bytes = key_to_bytes_clone.lock().get(&value1).unwrap().to_owned();
        let mut value = state.http_cache.get_or_guard(value1).await;
        assert!(
            value.try_as_mut().is_some(),
            "Could not restore value that was sent to disk"
        );
        assert_eq!(
            *value.try_as_mut().unwrap().first().unwrap().body().lock(),
            ResponseBody::Done(bytes)
        );
        assert!(sender1.send(()).is_ok());
    });

    let state = fetch_context.state.clone();
    let key_to_bytes_clone = key_to_bytes.clone();
    spawn_task(async move {
        let bytes = key_to_bytes_clone.lock().get(&value2).unwrap().to_owned();
        let mut value = state.http_cache.get_or_guard(value2).await;
        assert!(
            value.try_as_mut().is_some(),
            "Could not restore value that was sent to disk"
        );
        assert_eq!(
            *value.try_as_mut().unwrap().first().unwrap().body().lock(),
            ResponseBody::Done(bytes)
        );
        assert!(sender2.send(()).is_ok());
    });

    receiver1
        .recv_deadline(Instant::now() + Duration::from_secs(2))
        .expect("Timeout");
    receiver2
        .recv_deadline(Instant::now() + Duration::from_secs(2))
        .expect("Timeout");
}

fn find_current_serialized_cache_size(body_size: usize, sender: Sender<usize>) {
    servo_config::prefs::set(Preferences {
        network_http_cache_size: 1,
        ..Default::default()
    });

    let mut fetch_context = new_fetch_context_with_cache(None, None, None, None);
    let mut bytes = vec![0u8; body_size];
    rand::fill(&mut bytes);
    let handler =
        move |_request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=36000"));
            *response.body_mut() = make_body(bytes.to_vec());
            *response.status_mut() = StatusCode::OK;
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .cache_mode(CacheMode::ForceCache)
        .origin(url.origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let _response = fetch_with_context(request, &mut fetch_context);
    server.close();
    let state = fetch_context.state.clone();
    spawn_task(async move {
        let mut guard = state
            .http_cache
            .get_or_guard(CacheKey::from_url(url.url()))
            .await;
        let response = guard.try_as_mut().unwrap();
        let length = postcard::to_stdvec(response).unwrap().len();
        assert!(sender.send(length).is_ok());
    });
}

#[test]
fn disk_cache_evict_oldest_entry_first() {
    const BODY_SIZE: usize = 1000;
    let _runtime = async_runtime::init_async_runtime();
    let disk_cache_folder = tempfile::tempdir().unwrap();
    let disk_cache_path = disk_cache_folder.path().to_owned();

    let (sender, receiver) = crossbeam_channel::unbounded();

    find_current_serialized_cache_size(BODY_SIZE, sender);

    let serialized_size = receiver
        .recv_deadline(Instant::now() + Duration::from_secs(2))
        .expect("Deadline reached");

    // There is only enough space for one entry.
    servo_config::prefs::set(Preferences {
        network_http_disk_cache_enabled: true,
        network_http_disk_cache_size: ((serialized_size as f64) * 1.5).round() as u64,
        ..Default::default()
    });

    let mut fetch_context = new_fetch_context_with_cache(None, None, None, Some(disk_cache_path));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    assert!(disk_cache.keys_in_database().is_empty());

    for _i in 0..4 {
        let mut bytes = vec![0u8; BODY_SIZE];
        rand::fill(&mut bytes);
        let handler =
            move |_request: HyperRequest<Incoming>,
                  response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
                response
                    .headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=36000"));
                *response.body_mut() = make_body(bytes.clone());
                *response.status_mut() = StatusCode::OK;
            };
        let (server, url) = make_server(handler);

        let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .method(Method::GET)
            .cache_mode(CacheMode::ForceCache)
            .origin(url.origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .policy_container(Default::default())
            .build();

        let _response = fetch_with_context(request, &mut fetch_context);
        server.close();

        // Don't wait for the memory cache to evict the entry. Which one it
        // evicts depends on whether the response is already complete when it
        // is inserted.
        spawn_blocking_task(fetch_context.state.http_cache.drain_to_disk());

        // The previous entry had to go.
        assert_eq!(
            disk_cache.keys_in_database(),
            vec![CacheKey::from_url(url.url())]
        );
    }
}

#[test]
fn disk_cache_persists_across_reopen() {
    let _runtime = async_runtime::init_async_runtime();
    let disk_cache_folder = tempfile::tempdir().unwrap();
    let disk_cache_path = disk_cache_folder.path().to_owned();

    servo_config::prefs::set(Preferences {
        network_http_cache_size: 100,
        network_http_disk_cache_enabled: true,
        network_http_disk_cache_size: 10 * 1024 * 1024,
        ..Default::default()
    });

    let body_one = b"first persisted cache body".to_vec();
    let body_two = b"second persisted cache body".to_vec();

    let (key_one, key_two) = {
        let mut fetch_context =
            new_fetch_context_with_cache(None, None, None, Some(disk_cache_path.clone()));
        let (key_one, _) = fetch_cached_response(&mut fetch_context, body_one.clone());
        let (key_two, _) = fetch_cached_response(&mut fetch_context, body_two.clone());
        spawn_blocking_task(fetch_context.state.http_cache.drain_to_disk());
        let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
        assert_eq!(disk_cache.keys_in_database().len(), 2);
        (key_one, key_two)
    };

    let fetch_context =
        new_fetch_context_with_cache(None, None, None, Some(disk_cache_path.clone()));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    {
        let stored_keys = disk_cache.keys_in_database();
        let mut keys = stored_keys.clone();
        keys.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        let mut expected = vec![key_one.clone(), key_two.clone()];
        expected.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        assert_eq!(keys, expected);
    }

    // Restoring an entry removes it from the disk cache.
    let state = fetch_context.state.clone();
    let restore_key = key_one.clone();
    let expected_body = body_one.clone();
    spawn_blocking_task(async move {
        let mut value = state.http_cache.get_or_guard(restore_key).await;
        assert!(
            value.try_as_mut().is_some(),
            "Could not restore value from reopened disk cache"
        );
        assert_eq!(
            *value.try_as_mut().unwrap().first().unwrap().body().lock(),
            ResponseBody::Done(expected_body)
        );
    });

    let remaining_keys = disk_cache.keys_in_database();
    assert_eq!(remaining_keys.len(), 1);
    assert_eq!(remaining_keys[0].as_ref(), key_two.as_ref());
    drop(disk_cache);
    drop(fetch_context);

    // The deletion is also persisted across another reopen.
    let fetch_context = new_fetch_context_with_cache(None, None, None, Some(disk_cache_path));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    let remaining_keys = disk_cache.keys_in_database();
    assert_eq!(remaining_keys.len(), 1);
    assert_eq!(remaining_keys[0].as_ref(), key_two.as_ref());
}

#[test]
fn disk_cache_migrates_legacy_sqlite_database() {
    let _runtime = async_runtime::init_async_runtime();
    let source_folder = tempfile::tempdir().unwrap();
    let source_path = source_folder.path().to_owned();
    servo_config::prefs::set(Preferences {
        network_http_cache_size: 100,
        network_http_disk_cache_enabled: true,
        network_http_disk_cache_size: 10 * 1024 * 1024,
        ..Default::default()
    });
    let body = b"legacy migrated cache body".to_vec();

    // Produce a real postcard-serialized cache entry so the legacy SQLite row contains data that
    // `DiskCache::get` can deserialize.
    let source_key = {
        let mut fetch_context =
            new_fetch_context_with_cache(None, None, None, Some(source_path.clone()));
        let (key, _) = fetch_cached_response(&mut fetch_context, body.clone());
        spawn_blocking_task(fetch_context.state.http_cache.drain_to_disk());
        assert_eq!(
            fetch_context
                .state
                .http_cache
                .disk_cache()
                .unwrap()
                .keys_in_database()
                .len(),
            1
        );
        key
    };
    let serialized = redb_cache_entry_data(&source_path, &source_key);

    let legacy_folder = tempfile::tempdir().unwrap();
    let legacy_dir = legacy_folder.path().to_owned();
    let legacy_sqlite_path = legacy_dir.join("cache.sqlite3");
    create_legacy_sqlite_cache(
        &legacy_sqlite_path,
        &[
            ("https://legacy.example/older", vec![1u8; 64], 64, 100),
            (
                source_key.as_ref(),
                serialized.clone(),
                serialized.len() as i64,
                200,
            ),
            ("https://legacy.example/newer", vec![2u8; 32], 32, 300),
        ],
    );
    let legacy_bytes_before = std::fs::read(&legacy_sqlite_path).unwrap();

    let fetch_context = new_fetch_context_with_cache(None, None, None, Some(legacy_dir.clone()));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    assert!(legacy_dir.join("cache.redb").exists());
    assert!(legacy_sqlite_path.exists());

    {
        let migrated_keys = disk_cache.keys_in_database();
        let mut keys = migrated_keys.clone();
        keys.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        let mut expected = vec![
            cache_key("https://legacy.example/older"),
            cache_key("https://legacy.example/newer"),
            source_key.clone(),
        ];
        expected.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        assert_eq!(keys, expected);
    }

    // The migrated serialized blob is restored and removed from the disk cache.
    let state = fetch_context.state.clone();
    let restore_key = source_key.clone();
    let expected_body = body.clone();
    spawn_blocking_task(async move {
        let mut value = state.http_cache.get_or_guard(restore_key).await;
        assert!(
            value.try_as_mut().is_some(),
            "Could not restore value from migrated disk cache"
        );
        assert_eq!(
            *value.try_as_mut().unwrap().first().unwrap().body().lock(),
            ResponseBody::Done(expected_body)
        );
    });

    let remaining_keys = disk_cache.keys_in_database();
    assert_eq!(remaining_keys.len(), 2);
    assert!(
        !remaining_keys
            .iter()
            .any(|key| key.as_ref() == source_key.as_ref())
    );

    // The legacy SQLite file must still exist and be byte-for-byte untouched.
    assert_eq!(
        std::fs::read(&legacy_sqlite_path).unwrap(),
        legacy_bytes_before
    );
    {
        let legacy_connection = rusqlite::Connection::open_with_flags(
            &legacy_sqlite_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let row_count: i64 = legacy_connection
            .query_row("SELECT COUNT(*) FROM disk_cache", (), |row| row.get(0))
            .unwrap();
        assert_eq!(row_count, 3);
    }

    drop(disk_cache);
    drop(fetch_context);

    // A second open must not migrate again (cache.redb already exists) and must keep the deletion.
    let fetch_context = new_fetch_context_with_cache(None, None, None, Some(legacy_dir.clone()));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    let remaining_keys = disk_cache.keys_in_database();
    assert_eq!(remaining_keys.len(), 2);
    assert!(
        !remaining_keys
            .iter()
            .any(|key| key.as_ref() == source_key.as_ref())
    );
    assert_eq!(
        std::fs::read(&legacy_sqlite_path).unwrap(),
        legacy_bytes_before
    );
}

#[test]
fn disk_cache_migrates_legacy_sqlite_wal_database() {
    let _runtime = async_runtime::init_async_runtime();
    let legacy_folder = tempfile::tempdir().unwrap();
    let legacy_dir = legacy_folder.path().to_owned();
    let legacy_sqlite_path = legacy_dir.join("cache.sqlite3");

    // The old cache engine always enabled WAL mode. Create a WAL-mode database, checkpoint it and
    // drop the sidecar files so the read-only open in the migration code fails and the read-write
    // fallback is exercised (as happens in production after a clean shutdown).
    {
        let connection = rusqlite::Connection::open(&legacy_sqlite_path).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE disk_cache (
                     key TEXT NOT NULL PRIMARY KEY,
                     data BLOB NOT NULL,
                     size INTEGER NOT NULL,
                     insertion_timestamp INTEGER NOT NULL
                 );
                 INSERT INTO disk_cache (key, data, size, insertion_timestamp)
                 VALUES ('https://legacy.example/wal-one', x'010203', 3, 100);
                 INSERT INTO disk_cache (key, data, size, insertion_timestamp)
                 VALUES ('https://legacy.example/wal-two', x'040506', 3, 200);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
    }
    let _ = std::fs::remove_file(legacy_dir.join("cache.sqlite3-wal"));
    let _ = std::fs::remove_file(legacy_dir.join("cache.sqlite3-shm"));

    servo_config::prefs::set(Preferences {
        network_http_cache_size: 100,
        network_http_disk_cache_enabled: true,
        network_http_disk_cache_size: 10 * 1024 * 1024,
        ..Default::default()
    });

    let fetch_context = new_fetch_context_with_cache(None, None, None, Some(legacy_dir.clone()));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    let migrated_keys = disk_cache.keys_in_database();
    let mut keys = migrated_keys.clone();
    keys.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    let mut expected = vec![
        cache_key("https://legacy.example/wal-one"),
        cache_key("https://legacy.example/wal-two"),
    ];
    expected.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    assert_eq!(keys, expected);
    assert!(legacy_sqlite_path.exists());
    assert!(legacy_dir.join("cache.redb").exists());

    drop(disk_cache);
    drop(fetch_context);

    // The migrated entries survive a reopen and the legacy SQLite rows are still readable.
    let fetch_context = new_fetch_context_with_cache(None, None, None, Some(legacy_dir.clone()));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    assert_eq!(disk_cache.keys_in_database().len(), 2);
    let legacy_connection = rusqlite::Connection::open(&legacy_sqlite_path).unwrap();
    let row_count: i64 = legacy_connection
        .query_row("SELECT COUNT(*) FROM disk_cache", (), |row| row.get(0))
        .unwrap();
    assert_eq!(row_count, 2);
}

#[test]
fn disk_cache_migrated_entries_keep_fifo_eviction_order() {
    let _runtime = async_runtime::init_async_runtime();
    let source_folder = tempfile::tempdir().unwrap();
    let source_path = source_folder.path().to_owned();
    servo_config::prefs::set(Preferences {
        network_http_cache_size: 100,
        network_http_disk_cache_enabled: true,
        network_http_disk_cache_size: 10 * 1024 * 1024,
        ..Default::default()
    });
    let body = b"entry stored after migration".to_vec();

    // Measure the exact serialized size of the entry that will be stored after migration.
    let source_key = {
        let mut fetch_context =
            new_fetch_context_with_cache(None, None, None, Some(source_path.clone()));
        let (key, _) = fetch_cached_response(&mut fetch_context, body.clone());
        spawn_blocking_task(fetch_context.state.http_cache.drain_to_disk());
        assert_eq!(
            fetch_context
                .state
                .http_cache
                .disk_cache()
                .unwrap()
                .keys_in_database()
                .len(),
            1
        );
        key
    };
    let new_entry_size = redb_cache_entry_data(&source_path, &source_key).len();
    // Only large enough for the new entry plus one migrated entry (each legacy row has size 1000),
    // with some slack for small serialization differences (e.g. the server port in the URL).
    let disk_cache_limit = (new_entry_size + 1500) as u64;

    let legacy_folder = tempfile::tempdir().unwrap();
    let legacy_dir = legacy_folder.path().to_owned();
    let legacy_sqlite_path = legacy_dir.join("cache.sqlite3");
    create_legacy_sqlite_cache(
        &legacy_sqlite_path,
        &[
            ("https://legacy.example/oldest", vec![0u8; 16], 1000, 100),
            ("https://legacy.example/middle", vec![1u8; 16], 1000, 200),
            ("https://legacy.example/newest", vec![2u8; 16], 1000, 300),
        ],
    );
    let legacy_bytes_before = std::fs::read(&legacy_sqlite_path).unwrap();

    servo_config::prefs::set(Preferences {
        network_http_cache_size: 100,
        network_http_disk_cache_enabled: true,
        network_http_disk_cache_size: disk_cache_limit,
        ..Default::default()
    });

    let expected_remaining = {
        let mut fetch_context =
            new_fetch_context_with_cache(None, None, None, Some(legacy_dir.clone()));
        assert_eq!(
            fetch_context
                .state
                .http_cache
                .disk_cache()
                .unwrap()
                .keys_in_database()
                .len(),
            3
        );

        let (stored_key, _) = fetch_cached_response(&mut fetch_context, body.clone());
        spawn_blocking_task(fetch_context.state.http_cache.drain_to_disk());

        let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
        let stored_keys = disk_cache.keys_in_database();
        let mut keys = stored_keys.clone();
        keys.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        let mut expected = vec![
            stored_key.clone(),
            cache_key("https://legacy.example/newest"),
        ];
        expected.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        assert_eq!(keys, expected);
        expected
    };

    let fetch_context = new_fetch_context_with_cache(None, None, None, Some(legacy_dir.clone()));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    let reopened_keys = disk_cache.keys_in_database();
    let mut reopened = reopened_keys.clone();
    reopened.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    let mut expected = expected_remaining;
    expected.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    assert_eq!(reopened, expected);
    assert_eq!(
        std::fs::read(&legacy_sqlite_path).unwrap(),
        legacy_bytes_before
    );
}

#[test]
fn disk_cache_corrupt_legacy_is_retried_and_migrates_once() {
    let _runtime = async_runtime::init_async_runtime();
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().to_owned();
    let legacy_sqlite_path = dir.join("cache.sqlite3");
    let corrupt_bytes = b"this is not a SQLite database".to_vec();
    std::fs::write(&legacy_sqlite_path, &corrupt_bytes).unwrap();
    // Even a 0-byte cache.redb left by a crash must not survive a failed read of the legacy.
    std::fs::write(dir.join("cache.redb"), b"").unwrap();

    servo_config::prefs::set(Preferences {
        network_http_cache_size: 100,
        network_http_disk_cache_enabled: true,
        network_http_disk_cache_size: 10 * 1024 * 1024,
        ..Default::default()
    });

    // The corrupt legacy cache cannot be read, so no cache.redb is published and the legacy
    // file is not hidden. Each start retries instead of reusing an empty redb database.
    for _ in 0..2 {
        let fetch_context = new_fetch_context_with_cache(None, None, None, Some(dir.clone()));
        assert!(
            fetch_context.state.http_cache.disk_cache().is_none(),
            "A corrupt legacy cache should leave the disk cache disabled for this run"
        );
        assert!(!dir.join("cache.redb").exists());
        assert!(!dir.join("cache.redb.migrating").exists());
        assert_eq!(std::fs::read(&legacy_sqlite_path).unwrap(), corrupt_bytes);
    }

    // Once the legacy cache is readable again, the next start migrates it.
    std::fs::remove_file(&legacy_sqlite_path).unwrap();
    create_legacy_sqlite_cache(
        &legacy_sqlite_path,
        &[("https://legacy.example/retry", vec![7u8; 8], 8, 100)],
    );
    {
        let fetch_context = new_fetch_context_with_cache(None, None, None, Some(dir.clone()));
        let disk_cache = fetch_context
            .state
            .http_cache
            .disk_cache()
            .expect("A valid legacy cache should migrate on retry");
        let keys = disk_cache.keys_in_database();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].as_ref(), "https://legacy.example/retry");
        assert!(dir.join("cache.redb").exists());
        assert!(!dir.join("cache.redb.migrating").exists());
    }

    // A second valid legacy database must not be migrated again: cache.redb already exists and
    // the legacy SQLite cache is only read when no redb cache is present.
    std::fs::remove_file(&legacy_sqlite_path).unwrap();
    create_legacy_sqlite_cache(
        &legacy_sqlite_path,
        &[("https://legacy.example/second", vec![9u8; 8], 8, 200)],
    );
    let fetch_context = new_fetch_context_with_cache(None, None, None, Some(dir.clone()));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    let keys = disk_cache.keys_in_database();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].as_ref(), "https://legacy.example/retry");
}

#[test]
fn disk_cache_zero_length_redb_and_stale_staging_are_replaced_by_migration() {
    let _runtime = async_runtime::init_async_runtime();
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().to_owned();
    let legacy_sqlite_path = dir.join("cache.sqlite3");
    create_legacy_sqlite_cache(
        &legacy_sqlite_path,
        &[("https://legacy.example/zero-redb", vec![3u8; 8], 8, 100)],
    );
    // A 0-byte cache.redb (e.g. left by a crash before the tables were committed) must not be
    // treated as an existing database, and a stale staging file from an interrupted migration
    // must be discarded.
    std::fs::write(dir.join("cache.redb"), b"").unwrap();
    std::fs::write(dir.join("cache.redb.migrating"), b"stale staging").unwrap();

    servo_config::prefs::set(Preferences {
        network_http_cache_size: 100,
        network_http_disk_cache_enabled: true,
        network_http_disk_cache_size: 10 * 1024 * 1024,
        ..Default::default()
    });

    {
        let fetch_context = new_fetch_context_with_cache(None, None, None, Some(dir.clone()));
        let disk_cache = fetch_context
            .state
            .http_cache
            .disk_cache()
            .expect("A 0-byte cache.redb should be replaced by the migrated database");
        let keys = disk_cache.keys_in_database();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].as_ref(), "https://legacy.example/zero-redb");
        assert!(std::fs::metadata(dir.join("cache.redb")).unwrap().len() > 0);
        assert!(!dir.join("cache.redb.migrating").exists());
    }

    let fetch_context = new_fetch_context_with_cache(None, None, None, Some(dir.clone()));
    let disk_cache = fetch_context.state.http_cache.disk_cache().unwrap();
    let keys = disk_cache.keys_in_database();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].as_ref(), "https://legacy.example/zero-redb");
}
