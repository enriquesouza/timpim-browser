/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use redb::{ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};
use rusqlite::Connection;
use servo_base::generic_channel;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{
    BrowsingContextId, PIPELINE_NAMESPACE, PipelineNamespace, PipelineNamespaceId, WebViewId,
};
use servo_url::{ImmutableOrigin, ServoUrl};
use storage::{ClientStorageThreadFactory, DataDirectory};
use storage_traits::client_storage::connection::{
    ClientStorageConnection, Request, Response, StorageManagerRequest, StorageManagerResponse,
    ToClient,
};
use storage_traits::client_storage::{
    ClientStorageThreadHandle, ClientStorageThreadMessage, StorageIdentifier, StorageKey,
    StorageProxyMap, StorageType,
};
use vedro::{RedbEngine, RegistryEngine, Shed, SqliteEngine};

fn install_test_namespace() {
    if PIPELINE_NAMESPACE.get().is_none() {
        PipelineNamespace::install(PipelineNamespaceId(1));
    }
}

// The redb tables of the registry, as defined in `vedro::redb_registry`, to inspect the registry
// file directly. redb opens a database file exclusively, so the client storage thread has to be
// stopped before opening it.
const SHEDS: TableDefinition<u64, (String, Option<String>)> = TableDefinition::new("sheds");
const SHELVES: TableDefinition<u64, (u64, String)> = TableDefinition::new("shelves");
const BUCKETS: TableDefinition<u64, (u64, bool, Option<String>, Option<String>, Option<String>)> =
    TableDefinition::new("buckets");
const BOTTLES: TableDefinition<u64, (u64, String)> = TableDefinition::new("bottles");
const DATABASES: TableDefinition<u64, (u64, String)> = TableDefinition::new("databases");
const DIRECTORIES: TableDefinition<u64, String> = TableDefinition::new("directories");

fn stop_thread(handle: &ClientStorageThreadHandle) {
    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(ClientStorageThreadMessage::Exit(sender))
        .unwrap();
    receiver.recv().unwrap();
}

fn open_registry(storage_directory: &DataDirectory) -> redb::ReadOnlyDatabase {
    redb::ReadOnlyDatabase::open(
        storage_directory
            .subdirectory("client-storage-v1")
            .join("reg.redb"),
    )
    .expect("Registry database should exist")
}

fn obtain_bottle_map(
    handle: &ClientStorageThreadHandle,
    storage_type: StorageType,
    webview: Option<WebViewId>,
    storage_identifier: StorageIdentifier,
    origin: servo_url::ImmutableOrigin,
) -> StorageProxyMap {
    handle
        .obtain_a_storage_bottle_map(storage_type, webview, storage_identifier, origin)
        .recv()
        .unwrap()
        .unwrap()
}

fn list_names(handle: &ClientStorageThreadHandle, bottle_id: i64) -> Vec<String> {
    handle
        .list_databases(bottle_id)
        .recv()
        .unwrap()
        .unwrap()
        .into_iter()
        .map(|(name, _dir)| name)
        .collect()
}

#[test]
fn test_exit() {
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(ClientStorageThreadMessage::Exit(sender))
        .unwrap();
    receiver.recv().unwrap();

    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(1000));
}

#[test]
fn test_workflow() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let url = ServoUrl::parse("https://example.com").unwrap();

    // Obtain a first storage proxy map.
    let storage_proxy_map = handle
        .obtain_a_storage_bottle_map(
            StorageType::Local,
            Some(WebViewId::new(servo_base::id::TEST_PAINTER_ID)),
            StorageIdentifier::IndexedDB,
            url.origin(),
        )
        .recv()
        .unwrap()
        .unwrap();

    // Create a db.
    let receiver = handle.create_database(storage_proxy_map.bottle_id, "test1".to_string());
    let (path, created) = receiver.recv().unwrap().expect("Path should be created");
    assert!(created);

    assert!(std::fs::read_dir(path.clone()).is_ok());

    // Create another db with the same name.
    let receiver = handle.create_database(storage_proxy_map.bottle_id, "test1".to_string());
    let (path, created) = receiver.recv().unwrap().expect("Path should be created");
    assert!(!created);

    // Create another db with a different same.
    let receiver = handle.create_database(storage_proxy_map.bottle_id, "test2".to_string());
    let (yet_another_path, created) = receiver.recv().unwrap().expect("Path should be created");
    assert_ne!(path, yet_another_path);
    assert!(created);

    // Delete the dbs.
    let receiver = handle.delete_database(storage_proxy_map.bottle_id, "test1".to_string());
    receiver.recv().unwrap().expect("Db should be deleted");
    let receiver = handle.delete_database(storage_proxy_map.bottle_id, "test2".to_string());
    receiver.recv().unwrap().expect("Db should be deleted");

    assert!(std::fs::read_dir(path).is_err());

    // Get another proxy map fro the same parameters.
    let second_proxy_map = handle
        .obtain_a_storage_bottle_map(
            StorageType::Local,
            Some(WebViewId::new(servo_base::id::TEST_PAINTER_ID)),
            StorageIdentifier::IndexedDB,
            url.origin(),
        )
        .recv()
        .unwrap()
        .unwrap();

    // Bottle id should be the same, because the manager returned the existing id.
    assert_eq!(second_proxy_map.bottle_id, storage_proxy_map.bottle_id);

    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(1000));
}

#[test]
fn test_list_databases_in_creation_order_and_after_restart() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let origin = ServoUrl::parse("https://example.com").unwrap().origin();

    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);
    let proxy = obtain_bottle_map(
        &handle,
        StorageType::Local,
        None,
        StorageIdentifier::Caches,
        origin.clone(),
    );
    let other_proxy = obtain_bottle_map(
        &handle,
        StorageType::Local,
        None,
        StorageIdentifier::IndexedDB,
        origin.clone(),
    );
    assert_eq!(list_names(&handle, proxy.bottle_id), Vec::<String>::new());
    handle
        .create_database(proxy.bottle_id, "test1".to_string())
        .recv()
        .unwrap()
        .unwrap();
    handle
        .create_database(proxy.bottle_id, "test2".to_string())
        .recv()
        .unwrap()
        .unwrap();
    assert_eq!(
        list_names(&handle, proxy.bottle_id),
        ["test1".to_string(), "test2".to_string()]
    );
    // Bottles are listed independently.
    assert_eq!(
        list_names(&handle, other_proxy.bottle_id),
        Vec::<String>::new()
    );
    handle
        .delete_database(proxy.bottle_id, "test1".to_string())
        .recv()
        .unwrap()
        .unwrap();
    assert_eq!(list_names(&handle, proxy.bottle_id), ["test2".to_string()]);

    let bottle_id = proxy.bottle_id;

    // Restart the thread on the same directory: persisted names survive.
    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(ClientStorageThreadMessage::Exit(sender))
        .unwrap();
    receiver.recv().unwrap();

    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);
    let proxy = obtain_bottle_map(
        &handle,
        StorageType::Local,
        None,
        StorageIdentifier::Caches,
        origin,
    );
    assert_eq!(proxy.bottle_id, bottle_id);
    assert_eq!(list_names(&handle, proxy.bottle_id), ["test2".to_string()]);
}

#[test]
fn test_repeated_local_obtain_reuses_same_logical_rows() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let origin = ServoUrl::parse("https://example.com").unwrap().origin();
    let webview = Some(WebViewId::new(servo_base::id::TEST_PAINTER_ID));

    let first = obtain_bottle_map(
        &handle,
        StorageType::Local,
        webview,
        StorageIdentifier::IndexedDB,
        origin.clone(),
    );
    let second = obtain_bottle_map(
        &handle,
        StorageType::Local,
        webview,
        StorageIdentifier::IndexedDB,
        origin.clone(),
    );

    assert_eq!(first.bottle_id, second.bottle_id);

    // The registry file is opened exclusively: stop the thread before inspecting it.
    stop_thread(&handle);
    let registry = open_registry(&storage_directory);
    let read_txn = registry.begin_read().unwrap();

    let sheds = read_txn.open_table(SHEDS).unwrap();
    let local_shed_count = sheds
        .iter()
        .unwrap()
        .filter(|entry| {
            let (_, value) = entry.as_ref().unwrap();
            let (storage_type, browsing_context) = value.value();
            storage_type == "local" && browsing_context.is_none()
        })
        .count();
    let origin_string = origin.ascii_serialization().into_owned();
    let shelves = read_txn.open_table(SHELVES).unwrap();
    let shelf_count = shelves
        .iter()
        .unwrap()
        .filter(|entry| {
            let (_, value) = entry.as_ref().unwrap();
            value.value().1 == origin_string
        })
        .count();
    let bucket_count = read_txn.open_table(BUCKETS).unwrap().len().unwrap();
    let bottle_count = read_txn.open_table(BOTTLES).unwrap().len().unwrap();

    assert_eq!(local_shed_count, 1);
    assert_eq!(shelf_count, 1);
    assert_eq!(bucket_count, 1);
    assert_eq!(bottle_count, 4);
}

#[test]
fn test_repeated_session_obtain_reuses_same_logical_rows() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let origin = ServoUrl::parse("https://example.com").unwrap().origin();
    let webview = Some(WebViewId::new(servo_base::id::TEST_PAINTER_ID));
    let browsing_context = Into::<BrowsingContextId>::into(webview.clone().unwrap()).to_string();

    let first = obtain_bottle_map(
        &handle,
        StorageType::Session,
        webview,
        StorageIdentifier::SessionStorage,
        origin.clone(),
    );
    let second = obtain_bottle_map(
        &handle,
        StorageType::Session,
        webview,
        StorageIdentifier::SessionStorage,
        origin.clone(),
    );

    assert_eq!(first.bottle_id, second.bottle_id);

    // The registry file is opened exclusively: stop the thread before inspecting it.
    stop_thread(&handle);
    let registry = open_registry(&storage_directory);
    let read_txn = registry.begin_read().unwrap();

    let sheds = read_txn.open_table(SHEDS).unwrap();
    let session_shed_count = sheds
        .iter()
        .unwrap()
        .filter(|entry| {
            let (_, value) = entry.as_ref().unwrap();
            let (storage_type, context) = value.value();
            storage_type == "session" && context.as_deref() == Some(browsing_context.as_str())
        })
        .count();
    let origin_string = origin.ascii_serialization().into_owned();
    let shelves = read_txn.open_table(SHELVES).unwrap();
    let shelf_count = shelves
        .iter()
        .unwrap()
        .filter(|entry| {
            let (_, value) = entry.as_ref().unwrap();
            value.value().1 == origin_string
        })
        .count();
    let bucket_count = read_txn.open_table(BUCKETS).unwrap().len().unwrap();
    let bottle_count = read_txn.open_table(BOTTLES).unwrap().len().unwrap();

    assert_eq!(session_shed_count, 1);
    assert_eq!(shelf_count, 1);
    assert_eq!(bucket_count, 1);
    assert_eq!(bottle_count, 1);
}

#[test]
fn test_local_persistence_and_estimate() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let origin = ServoUrl::parse("https://example.com").unwrap().origin();
    let webview = WebViewId::new(servo_base::id::TEST_PAINTER_ID);
    let storage_proxy_map = obtain_bottle_map(
        &handle,
        StorageType::Local,
        Some(webview),
        StorageIdentifier::IndexedDB,
        origin.clone(),
    );

    let connection = connect(&handle, origin);
    let persisted = |expected: bool| {
        let response = storage_manager_request(&connection, StorageManagerRequest::Persisted);
        assert!(matches!(
            response.recv().unwrap(),
            Ok(StorageManagerResponse::Persisted(Ok(value))) if value == expected
        ));
    };
    let persist = |permission_granted: bool, expected: bool| {
        let response = storage_manager_request(
            &connection,
            StorageManagerRequest::Persist { permission_granted },
        );
        assert!(matches!(
            response.recv().unwrap(),
            Ok(StorageManagerResponse::Persist(Ok(value))) if value == expected
        ));
    };

    persisted(false);
    persist(false, false);
    persisted(false);
    persist(true, true);
    persisted(true);

    let (path, _created) = handle
        .create_database(storage_proxy_map.bottle_id, "estimate".to_string())
        .recv()
        .unwrap()
        .unwrap();
    let payload = vec![0x5a; 8192];
    std::fs::write(path.join("payload.bin"), &payload).unwrap();

    let response = storage_manager_request(&connection, StorageManagerRequest::Estimate);
    let Ok(StorageManagerResponse::Estimate(Ok((usage, quota)))) = response.recv().unwrap() else {
        panic!("Estimate should succeed");
    };
    assert!(usage >= payload.len() as u64);
    assert!(quota > usage);
}

fn start_thread(storage_directory: &DataDirectory) -> ClientStorageThreadHandle {
    <ClientStorageThreadHandle as ClientStorageThreadFactory>::new(storage_directory)
}

/// Opens a connection the way the constellation does once it approved the
/// storage key.
fn connect(handle: &ClientStorageThreadHandle, origin: ImmutableOrigin) -> ClientStorageConnection {
    let (connection, client) = ClientStorageConnection::new().unwrap();
    handle
        .send(ClientStorageThreadMessage::NewConnection {
            storage_key: StorageKey::new(origin).unwrap(),
            client,
        })
        .unwrap();
    connection
}

/// Sends a StorageManager request and returns a receiver for its response.
fn storage_manager_request(
    connection: &ClientStorageConnection,
    request: StorageManagerRequest,
) -> mpsc::Receiver<Result<StorageManagerResponse, String>> {
    let (sender, receiver) = mpsc::channel();
    connection.send_request(Request::StorageManager(request), move |response| {
        let _ = sender.send(response.map(|Response::StorageManager(response)| response));
    });
    receiver
}

fn example_origin(url: &str) -> ImmutableOrigin {
    ServoUrl::parse(url).unwrap().origin()
}

#[test]
fn test_connection_storage_manager() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle = start_thread(&storage_directory);
    let connection = connect(&handle, example_origin("https://example.com"));

    let response = storage_manager_request(&connection, StorageManagerRequest::Persisted);
    assert!(matches!(
        response.recv().unwrap(),
        Ok(StorageManagerResponse::Persisted(Ok(false)))
    ));

    let response = storage_manager_request(
        &connection,
        StorageManagerRequest::Persist {
            permission_granted: true,
        },
    );
    assert!(matches!(
        response.recv().unwrap(),
        Ok(StorageManagerResponse::Persist(Ok(true)))
    ));

    let response = storage_manager_request(&connection, StorageManagerRequest::Estimate);
    assert!(matches!(
        response.recv().unwrap(),
        Ok(StorageManagerResponse::Estimate(Ok((_, quota)))) if quota > 0
    ));
}

#[test]
fn test_connection_keeps_order_and_matches_responses() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle = start_thread(&storage_directory);

    // Send requests before the client storage thread knows about the
    // connection, so they are queued by the client and sent once it is
    // connected.
    let (connection, client) = ClientStorageConnection::new().unwrap();
    let before = storage_manager_request(&connection, StorageManagerRequest::Persisted);
    let persist = storage_manager_request(
        &connection,
        StorageManagerRequest::Persist {
            permission_granted: true,
        },
    );
    let after = storage_manager_request(&connection, StorageManagerRequest::Persisted);
    handle
        .send(ClientStorageThreadMessage::NewConnection {
            storage_key: StorageKey::new(example_origin("https://example.com")).unwrap(),
            client,
        })
        .unwrap();

    assert!(matches!(
        after.recv().unwrap(),
        Ok(StorageManagerResponse::Persisted(Ok(true)))
    ));
    assert!(matches!(
        persist.recv().unwrap(),
        Ok(StorageManagerResponse::Persist(Ok(true)))
    ));
    assert!(matches!(
        before.recv().unwrap(),
        Ok(StorageManagerResponse::Persisted(Ok(false)))
    ));
}

#[test]
fn test_connections_are_bound_to_their_storage_key() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle = start_thread(&storage_directory);
    let first = connect(&handle, example_origin("https://example.com"));
    let second = connect(&handle, example_origin("https://example.org"));

    let response = storage_manager_request(
        &first,
        StorageManagerRequest::Persist {
            permission_granted: true,
        },
    );
    assert!(matches!(
        response.recv().unwrap(),
        Ok(StorageManagerResponse::Persist(Ok(true)))
    ));

    let response = storage_manager_request(&second, StorageManagerRequest::Persisted);
    assert!(matches!(
        response.recv().unwrap(),
        Ok(StorageManagerResponse::Persisted(Ok(false)))
    ));
}

#[test]
fn test_connection_released_when_client_goes_away() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle = start_thread(&storage_directory);

    // Build the client end by hand, so we can see when the thread drops its
    // end.
    struct SignalOnDrop(mpsc::Sender<()>);
    impl Drop for SignalOnDrop {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let (dropped_sender, dropped) = mpsc::channel();
    let signal = SignalOnDrop(dropped_sender);
    let (connected_sender, connected) = mpsc::channel();
    let client = GenericCallback::new(move |message: Result<ToClient, _>| {
        let _ = &signal;
        if let Ok(ToClient::Connected { to_backend }) = message {
            let _ = connected_sender.send(to_backend);
        }
    })
    .unwrap();
    handle
        .send(ClientStorageThreadMessage::NewConnection {
            storage_key: StorageKey::new(example_origin("https://example.com")).unwrap(),
            client,
        })
        .unwrap();

    let to_backend = connected
        .recv_timeout(Duration::from_secs(10))
        .expect("The client storage thread should accept the connection");
    drop(to_backend);
    dropped
        .recv_timeout(Duration::from_secs(10))
        .expect("The client storage thread should release the connection");
}

#[test]
fn test_connection_fails_pending_requests_when_closed() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle = start_thread(&storage_directory);
    let connection = connect(&handle, example_origin("https://example.com"));

    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(ClientStorageThreadMessage::Exit(sender))
        .unwrap();
    receiver.recv().unwrap();

    // Whether the request is sent before or after the thread dropped the
    // connection, it must fail rather than wait forever.
    let response = storage_manager_request(&connection, StorageManagerRequest::Persisted);
    assert!(
        response
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .is_err()
    );
}

#[test]
fn test_requests_fail_when_connection_is_refused() {
    // The constellation refuses a connection by dropping the client's
    // callback.
    let (connection, client) = ClientStorageConnection::new().unwrap();
    let response = storage_manager_request(&connection, StorageManagerRequest::Persisted);
    drop(client);
    assert!(
        response
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .is_err()
    );
}

#[test]
fn test_no_storage_key_for_opaque_origins() {
    assert!(StorageKey::new(example_origin("data:text/plain,hello")).is_none());
}

#[test]
fn test_closed_connection_still_answers_earlier_requests() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle = start_thread(&storage_directory);

    // Closed before the connection is established.
    let (connection, client) = ClientStorageConnection::new().unwrap();
    let before = storage_manager_request(&connection, StorageManagerRequest::Persisted);
    connection.close();
    let after = storage_manager_request(&connection, StorageManagerRequest::Persisted);
    handle
        .send(ClientStorageThreadMessage::NewConnection {
            storage_key: StorageKey::new(example_origin("https://example.com")).unwrap(),
            client,
        })
        .unwrap();
    assert!(matches!(
        before.recv().unwrap(),
        Ok(StorageManagerResponse::Persisted(Ok(false)))
    ));
    assert!(after.recv().unwrap().is_err());

    // Closed after the connection is established.
    let connection = connect(&handle, example_origin("https://example.com"));
    let first = storage_manager_request(&connection, StorageManagerRequest::Persisted);
    assert!(first.recv().unwrap().is_ok());
    let before = storage_manager_request(&connection, StorageManagerRequest::Estimate);
    connection.close();
    let after = storage_manager_request(&connection, StorageManagerRequest::Estimate);
    assert!(matches!(
        before.recv().unwrap(),
        Ok(StorageManagerResponse::Estimate(Ok(_)))
    ));
    assert!(after.recv().unwrap().is_err());
}

/// The schema of the legacy SQLite registry, as created by `vedro::SqliteEngine`.
const LEGACY_SQLITE_SCHEMA: &str = r#"
    CREATE TABLE IF NOT EXISTS sheds (
        id INTEGER PRIMARY KEY,
        storage_type TEXT NOT NULL,
        browsing_context TEXT
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_sheds_local
        ON sheds(storage_type) WHERE browsing_context IS NULL;
    CREATE UNIQUE INDEX IF NOT EXISTS idx_sheds_session
        ON sheds(browsing_context) WHERE browsing_context IS NOT NULL;
    CREATE TABLE IF NOT EXISTS shelves (
        id INTEGER PRIMARY KEY,
        shed_id INTEGER NOT NULL,
        origin TEXT NOT NULL,
        UNIQUE (shed_id, origin),
        FOREIGN KEY (shed_id) REFERENCES sheds(id) ON DELETE CASCADE
    );
    CREATE TABLE IF NOT EXISTS buckets (
        id INTEGER PRIMARY KEY,
        shelf_id INTEGER NOT NULL UNIQUE,
        persisted BOOLEAN DEFAULT 0,
        name TEXT,
        mode TEXT,
        expires DATETIME,
        FOREIGN KEY (shelf_id) REFERENCES shelves(id) ON DELETE CASCADE
    );
    CREATE TABLE IF NOT EXISTS bottles (
        id INTEGER PRIMARY KEY,
        bucket_id INTEGER NOT NULL,
        identifier TEXT NOT NULL,
        UNIQUE (bucket_id, identifier),
        FOREIGN KEY (bucket_id) REFERENCES buckets(id) ON DELETE CASCADE
    );
    CREATE TABLE IF NOT EXISTS databases (
        id INTEGER PRIMARY KEY,
        bottle_id INTEGER NOT NULL,
        name TEXT NOT NULL,
        UNIQUE (bottle_id, name),
        FOREIGN KEY (bottle_id) REFERENCES bottles(id) ON DELETE CASCADE
    );
    CREATE TABLE IF NOT EXISTS directories (
        id INTEGER PRIMARY KEY,
        database_id INTEGER NOT NULL UNIQUE,
        path TEXT NOT NULL,
        FOREIGN KEY (database_id) REFERENCES databases(id) ON DELETE CASCADE
    );
    CREATE UNIQUE INDEX IF NOT EXISTS sheds_local_identity_idx
        ON sheds(storage_type) WHERE storage_type = 'local' AND browsing_context IS NULL;
    CREATE UNIQUE INDEX IF NOT EXISTS sheds_session_identity_idx
        ON sheds(storage_type, browsing_context)
        WHERE storage_type = 'session' AND browsing_context IS NOT NULL;
    CREATE UNIQUE INDEX IF NOT EXISTS shelves_origin_shed_identity_idx
        ON shelves(origin, shed_id);
"#;

/// Creates a legacy SQLite registry with non-contiguous row ids, so that the migration is checked
/// to preserve the exact ids and the creation order.
fn create_legacy_registry(
    sqlite_path: &Path,
    origin: &str,
    first_dir: &Path,
    second_dir: &Path,
    cache_dir: &Path,
) {
    let connection = Connection::open(sqlite_path).unwrap();
    connection.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    connection.execute_batch(LEGACY_SQLITE_SCHEMA).unwrap();
    connection
        .execute(
            "INSERT INTO sheds (id, storage_type, browsing_context) \
             VALUES (1, 'local', NULL), (5, 'session', '42');",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO shelves (id, shed_id, origin) VALUES (3, 1, ?1), (7, 5, ?1);",
            [origin],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO buckets (id, shelf_id, persisted, mode) \
             VALUES (2, 3, 1, 'persistent'), (9, 7, 0, NULL);",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO bottles (id, bucket_id, identifier) VALUES \
             (4, 2, 'caches'), (6, 2, 'indexeddb'), (11, 2, 'localstorage'), \
             (12, 2, 'serviceworkerregistration'), (13, 9, 'sessionstorage');",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO databases (id, bottle_id, name) VALUES \
             (3, 6, 'first'), (8, 6, 'second'), (10, 4, 'cache-db');",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO directories (id, database_id, path) VALUES (2, 3, ?1), (5, 8, ?2), (9, 10, ?3);",
            rusqlite::params![
                first_dir.to_str().unwrap(),
                second_dir.to_str().unwrap(),
                cache_dir.to_str().unwrap()
            ],
        )
        .unwrap();
}

#[test]
fn test_redb_engine_migrates_legacy_sqlite_registry() {
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let base_dir = storage_directory.path().to_owned();
    let legacy_sqlite_path = base_dir.join("reg.sqlite");

    let origin = example_origin("https://example.com")
        .ascii_serialization()
        .into_owned();
    let other_origin = example_origin("https://other.example")
        .ascii_serialization()
        .into_owned();

    // The directories of the databases of the legacy registry.
    let bottles_dir = base_dir.join("bottles");
    let first_dir = bottles_dir.join("1").join("first");
    let second_dir = bottles_dir.join("2").join("second");
    let cache_dir = bottles_dir.join("3").join("cache");
    for (dir, size) in [(&first_dir, 100), (&second_dir, 200), (&cache_dir, 300)] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("payload.bin"), vec![0x5a_u8; size]).unwrap();
    }

    create_legacy_registry(
        &legacy_sqlite_path,
        &origin,
        &first_dir,
        &second_dir,
        &cache_dir,
    );
    let legacy_contents = std::fs::read(&legacy_sqlite_path).unwrap();

    let mut engine = RedbEngine::new(base_dir.clone()).expect("legacy registry should migrate");
    assert!(base_dir.join("reg.redb").is_file());
    assert!(base_dir.join("reg.sqlite").is_file());
    assert_eq!(std::fs::read(&legacy_sqlite_path).unwrap(), legacy_contents);

    // Databases keep the creation order (`databases.id`) and the migrated bottles.
    assert_eq!(
        engine.list_databases(6).unwrap(),
        vec![
            ("first".to_owned(), first_dir.clone()),
            ("second".to_owned(), second_dir.clone()),
        ]
    );
    assert_eq!(
        engine.list_databases(4).unwrap(),
        vec![("cache-db".to_owned(), cache_dir.clone())]
    );
    assert!(engine.list_databases(13).unwrap().is_empty());

    // `persisted` and `persist` read and update the migrated bucket mode.
    assert!(engine.persisted(&origin).unwrap());
    assert!(!engine.persisted(&other_origin).unwrap());
    assert!(!engine.persist(&other_origin, false).unwrap());
    assert!(!engine.persisted(&other_origin).unwrap());
    assert!(engine.persist(&other_origin, true).unwrap());
    assert!(engine.persisted(&other_origin).unwrap());

    // `estimate` sums the directories of the migrated databases of the local shelf.
    assert_eq!(
        engine.estimate(&origin).unwrap(),
        (600, 10 * 1024 * 1024 * 1024)
    );

    // `obtain_a_storage_bottle_map` returns the migrated bottle ids, idempotently.
    let bottle_id = engine
        .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, &origin)
        .unwrap();
    assert_eq!(bottle_id, 6);
    let bottle_id_again = engine
        .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, &origin)
        .unwrap();
    assert_eq!(bottle_id_again, 6);
    let session_bottle_id = engine
        .obtain_a_storage_bottle_map(
            Shed::Session("42".to_owned()),
            StorageIdentifier::SessionStorage,
            &origin,
        )
        .unwrap();
    assert_eq!(session_bottle_id, 13);

    // New ids continue after the migrated ones.
    let (existing_path, created) = engine.create_database(6, "first".to_string()).unwrap();
    assert!(!created);
    assert_eq!(existing_path, first_dir);
    let (third_dir, created) = engine.create_database(6, "third".to_string()).unwrap();
    assert!(created);
    assert!(third_dir.is_dir());
    assert_eq!(
        engine.list_databases(6).unwrap(),
        vec![
            ("first".to_owned(), first_dir.clone()),
            ("second".to_owned(), second_dir.clone()),
            ("third".to_owned(), third_dir.clone()),
        ]
    );

    // Deleting a database removes its directory row and its directory (the SQLite cascade).
    engine.delete_database(6, "first".to_string()).unwrap();
    assert!(!first_dir.exists());
    assert_eq!(
        engine.list_databases(6).unwrap(),
        vec![
            ("second".to_owned(), second_dir.clone()),
            ("third".to_owned(), third_dir.clone()),
        ]
    );
    assert_eq!(engine.estimate(&origin).unwrap().0, 500);
    // Deleting a database that does not exist succeeds.
    engine.delete_database(6, "first".to_string()).unwrap();
    engine.delete_database(999, "missing".to_string()).unwrap();

    // Reopening the migrated registry keeps everything.
    drop(engine);
    let mut engine = RedbEngine::new(base_dir.clone()).unwrap();
    assert_eq!(
        engine.list_databases(6).unwrap(),
        vec![
            ("second".to_owned(), second_dir.clone()),
            ("third".to_owned(), third_dir.clone()),
        ]
    );
    assert!(engine.persisted(&origin).unwrap());
    assert!(engine.persisted(&other_origin).unwrap());
    assert_eq!(engine.estimate(&origin).unwrap().0, 500);
    assert_eq!(
        engine
            .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, &origin)
            .unwrap(),
        6
    );
    drop(engine);

    // The migrated ids are preserved in the redb tables, and deleting the database removed its
    // directory row as well.
    let registry = redb::ReadOnlyDatabase::open(base_dir.join("reg.redb")).unwrap();
    let read_txn = registry.begin_read().unwrap();
    let sheds = read_txn.open_table(SHEDS).unwrap();
    assert_eq!(
        sheds.get(5).unwrap().unwrap().value(),
        ("session".to_owned(), Some("42".to_owned()))
    );
    let buckets = read_txn.open_table(BUCKETS).unwrap();
    let bucket: (u64, bool, Option<String>, Option<String>, Option<String>) =
        buckets.get(2).unwrap().unwrap().value();
    assert_eq!(
        bucket,
        (3, true, None, Some("persistent".to_owned()), None)
    );
    let bottles = read_txn.open_table(BOTTLES).unwrap();
    assert_eq!(
        bottles.get(13).unwrap().unwrap().value(),
        (9, "sessionstorage".to_owned())
    );
    let databases = read_txn.open_table(DATABASES).unwrap();
    assert!(databases.get(3).unwrap().is_none());
    assert_eq!(
        databases.get(8).unwrap().unwrap().value(),
        (6, "second".to_owned())
    );
    let directories = read_txn.open_table(DIRECTORIES).unwrap();
    assert!(directories.get(3).unwrap().is_none());
    assert_eq!(
        directories.get(8).unwrap().unwrap().value(),
        second_dir.to_str().unwrap().to_owned()
    );

    // The legacy SQLite file was never modified.
    assert_eq!(std::fs::read(&legacy_sqlite_path).unwrap(), legacy_contents);
}

/// Writes a registry with the legacy `SqliteEngine`, then checks that `RedbEngine::new` migrates
/// exactly what the old engine produced.
#[test]
fn test_redb_engine_migrates_registry_written_by_sqlite_engine() {
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let base_dir = storage_directory.path().to_owned();
    let legacy_sqlite_path = base_dir.join("reg.sqlite");
    let origin = example_origin("https://example.com")
        .ascii_serialization()
        .into_owned();
    let other_origin = example_origin("https://other.example")
        .ascii_serialization()
        .into_owned();

    let first_path = {
        let mut sqlite = SqliteEngine::new(base_dir.clone()).unwrap();
        let bottle_id = sqlite
            .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, &origin)
            .unwrap();
        assert_eq!(bottle_id, 2);
        let (first_path, created) = sqlite
            .create_database(bottle_id, "first".to_string())
            .unwrap();
        assert!(created);
        sqlite
            .create_database(bottle_id, "second".to_string())
            .unwrap();
        sqlite
            .create_database(bottle_id, "third".to_string())
            .unwrap();
        sqlite
            .delete_database(bottle_id, "second".to_string())
            .unwrap();
        assert!(sqlite.persist(&origin, true).unwrap());
        assert!(sqlite.persist(&other_origin, true).unwrap());
        std::fs::write(first_path.join("payload.bin"), vec![0x5a_u8; 128]).unwrap();
        first_path
    };
    let legacy_contents = std::fs::read(&legacy_sqlite_path).unwrap();

    let mut engine = RedbEngine::new(base_dir.clone()).expect("legacy registry should migrate");
    let databases = engine.list_databases(2).unwrap();
    assert_eq!(
        databases
            .iter()
            .map(|(name, _path)| name.as_str())
            .collect::<Vec<_>>(),
        ["first", "third"]
    );
    assert_eq!(databases[0].1, first_path);
    assert!(databases[1].1.is_dir());
    assert!(engine.persisted(&origin).unwrap());
    assert!(engine.persisted(&other_origin).unwrap());
    assert_eq!(
        engine.estimate(&origin).unwrap(),
        (128, 10 * 1024 * 1024 * 1024)
    );

    // The bottle ids of both shelves are preserved.
    assert_eq!(
        engine
            .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, &origin)
            .unwrap(),
        2
    );
    assert_eq!(
        engine
            .obtain_a_storage_bottle_map(
                Shed::Local,
                StorageIdentifier::IndexedDB,
                &other_origin,
            )
            .unwrap(),
        6
    );

    // New databases continue after the ids written by the old engine (1, 2, 3 exist; 2 was
    // deleted).
    let (fourth_path, created) = engine.create_database(2, "fourth".to_string()).unwrap();
    assert!(created);
    assert!(fourth_path.is_dir());
    assert_eq!(
        list_names_from_registry(&mut engine, 2),
        ["first".to_owned(), "third".to_owned(), "fourth".to_owned()]
    );

    // Deleting a migrated database removes its directory and directory row.
    engine.delete_database(2, "first".to_string()).unwrap();
    assert!(!first_path.exists());
    assert_eq!(
        list_names_from_registry(&mut engine, 2),
        ["third".to_owned(), "fourth".to_owned()]
    );

    // Reopening the migrated registry keeps everything, and the legacy file is untouched.
    drop(engine);
    let mut engine = RedbEngine::new(base_dir).unwrap();
    assert_eq!(
        list_names_from_registry(&mut engine, 2),
        ["third".to_owned(), "fourth".to_owned()]
    );
    assert!(engine.persisted(&origin).unwrap());
    assert_eq!(std::fs::read(&legacy_sqlite_path).unwrap(), legacy_contents);
}

fn list_names_from_registry(engine: &mut RedbEngine, bottle_id: i64) -> Vec<String> {
    engine
        .list_databases(bottle_id)
        .unwrap()
        .into_iter()
        .map(|(name, _path)| name)
        .collect()
}

/// A legacy registry left in WAL mode by the old engine: the migration must read it and fall back
/// to a read-write connection (used only for SELECTs) when the read-only one cannot read it.
#[test]
fn test_redb_engine_migrates_wal_legacy_sqlite_registry() {
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let base_dir = storage_directory.path().to_owned();
    let legacy_sqlite_path = base_dir.join("reg.sqlite");
    let origin = example_origin("https://example.com")
        .ascii_serialization()
        .into_owned();

    let first_dir = base_dir.join("bottles").join("1").join("wal-db");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::write(first_dir.join("payload.bin"), vec![0x5a_u8; 64]).unwrap();

    {
        let connection = Connection::open(&legacy_sqlite_path).unwrap();
        let mode: String = connection
            .query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        connection.execute("PRAGMA foreign_keys = ON;", []).unwrap();
        connection.execute_batch(LEGACY_SQLITE_SCHEMA).unwrap();
        connection
            .execute(
                "INSERT INTO sheds (id, storage_type, browsing_context) VALUES (1, 'local', NULL);",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO shelves (id, shed_id, origin) VALUES (1, 1, ?1);",
                [origin.as_str()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO buckets (id, shelf_id, persisted, mode) \
                 VALUES (1, 1, 0, 'best-effort');",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO bottles (id, bucket_id, identifier) VALUES \
                 (1, 1, 'caches'), (2, 1, 'indexeddb'), (3, 1, 'localstorage'), \
                 (4, 1, 'serviceworkerregistration');",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO databases (id, bottle_id, name) VALUES (1, 2, 'wal-db');",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO directories (id, database_id, path) VALUES (1, 1, ?1);",
                [first_dir.to_str().unwrap()],
            )
            .unwrap();
        // Checkpoint the WAL into the main file and drop the sidecar files.
        let _busy: i64 = connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| row.get(0))
            .unwrap();
    }
    let _ = std::fs::remove_file(base_dir.join("reg.sqlite-wal"));
    let _ = std::fs::remove_file(base_dir.join("reg.sqlite-shm"));

    let mut engine = RedbEngine::new(base_dir.clone()).expect("WAL legacy registry should migrate");
    assert!(base_dir.join("reg.redb").is_file());
    assert_eq!(
        engine.list_databases(2).unwrap(),
        vec![("wal-db".to_owned(), first_dir.clone())]
    );
    assert_eq!(engine.estimate(&origin).unwrap().0, 64);
    assert!(!engine.persisted(&origin).unwrap());
    assert_eq!(
        engine
            .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, &origin)
            .unwrap(),
        2
    );

    // The legacy rows are still readable from the SQLite database.
    let legacy = Connection::open(&legacy_sqlite_path).unwrap();
    let database_count: i64 = legacy
        .query_row("SELECT COUNT(*) FROM databases;", [], |row| row.get(0))
        .unwrap();
    assert_eq!(database_count, 1);
}

/// Helper process of `test_redb_engine_recovers_hot_journal_legacy_sqlite_registry`: spills a
/// large write to the main database and exits inside the transaction without closing the
/// connection, leaving a hot rollback journal behind (like a process killed while committing).
fn hot_journal_child(base_dir: PathBuf) -> ! {
    let legacy_sqlite_path = base_dir.join("reg.sqlite");
    let connection = Connection::open(&legacy_sqlite_path).unwrap();
    connection.execute("PRAGMA cache_size = 1;", []).unwrap();
    connection.execute("PRAGMA cache_spill = ON;", []).unwrap();
    connection.execute("BEGIN IMMEDIATE;", []).unwrap();
    connection
        .execute(
            "UPDATE directories SET path = path || ?1 WHERE id = 1;",
            ["x".repeat(5_000_000)],
        )
        .unwrap();
    // Exits the process without running destructors, so the journal is left behind.
    std::process::exit(1);
}

/// A legacy registry left with a hot rollback journal (a process died mid-transaction): a
/// read-only connection cannot roll the journal back, so the migration must fall back to a
/// read-write connection, which is used only for SELECTs, to recover and read the committed rows.
#[test]
fn test_redb_engine_recovers_hot_journal_legacy_sqlite_registry() {
    if let Some(base_dir) = std::env::var_os("VEDRO_HOT_JOURNAL_CHILD_DIR") {
        hot_journal_child(PathBuf::from(base_dir));
    }

    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let base_dir = storage_directory.path().to_owned();
    let legacy_sqlite_path = base_dir.join("reg.sqlite");
    let origin = example_origin("https://example.com")
        .ascii_serialization()
        .into_owned();

    let first_dir = base_dir.join("bottles").join("1").join("hot-db");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::write(first_dir.join("payload.bin"), vec![0x5a_u8; 64]).unwrap();

    {
        let connection = Connection::open(&legacy_sqlite_path).unwrap();
        connection.execute("PRAGMA foreign_keys = ON;", []).unwrap();
        connection.execute_batch(LEGACY_SQLITE_SCHEMA).unwrap();
        connection
            .execute(
                "INSERT INTO sheds (id, storage_type, browsing_context) VALUES (1, 'local', NULL);",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO shelves (id, shed_id, origin) VALUES (1, 1, ?1);",
                [origin.as_str()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO buckets (id, shelf_id, persisted, mode) \
                 VALUES (1, 1, 0, 'best-effort');",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO bottles (id, bucket_id, identifier) VALUES \
                 (1, 1, 'caches'), (2, 1, 'indexeddb'), (3, 1, 'localstorage'), \
                 (4, 1, 'serviceworkerregistration');",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO databases (id, bottle_id, name) VALUES (1, 2, 'hot-db');",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO directories (id, database_id, path) VALUES (1, 1, ?1);",
                [first_dir.to_str().unwrap()],
            )
            .unwrap();
    }

    // The child leaves a hot journal: SQLite refuses to read the legacy database through a
    // read-only connection and the migration has to recover it through a read-write one.
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "client_storage::test_redb_engine_recovers_hot_journal_legacy_sqlite_registry",
            "--nocapture",
        ])
        .env("VEDRO_HOT_JOURNAL_CHILD_DIR", &base_dir)
        .status()
        .unwrap();
    assert!(!status.success());
    let journal_path = base_dir.join("reg.sqlite-journal");
    assert!(
        journal_path.is_file(),
        "the child process should have left a hot journal"
    );

    let mut engine =
        RedbEngine::new(base_dir.clone()).expect("hot journal legacy registry should migrate");
    assert!(base_dir.join("reg.redb").is_file());
    // The crashed transaction was rolled back: the committed rows are the ones migrated.
    assert_eq!(
        engine.list_databases(2).unwrap(),
        vec![("hot-db".to_owned(), first_dir.clone())]
    );
    assert_eq!(engine.estimate(&origin).unwrap().0, 64);
    assert_eq!(
        engine
            .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, &origin)
            .unwrap(),
        2
    );
    assert!(!journal_path.exists());

    // The legacy rows are still readable from the SQLite database.
    let legacy = Connection::open(&legacy_sqlite_path).unwrap();
    let database_count: i64 = legacy
        .query_row("SELECT COUNT(*) FROM databases;", [], |row| row.get(0))
        .unwrap();
    assert_eq!(database_count, 1);
}

#[test]
fn test_redb_engine_memory_keeps_registry_in_memory() {
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let base_dir = storage_directory.path().to_owned();
    let origin = example_origin("https://example.com")
        .ascii_serialization()
        .into_owned();

    let mut engine = RedbEngine::memory(base_dir.clone()).unwrap();
    let bottle_id = engine
        .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, &origin)
        .unwrap();
    assert_eq!(bottle_id, 2);

    let (path, created) = engine.create_database(bottle_id, "test".to_string()).unwrap();
    assert!(created);
    assert!(path.is_dir());
    assert_eq!(
        engine.list_databases(bottle_id).unwrap(),
        vec![("test".to_owned(), path.clone())]
    );

    // Only the database directories are on disk; the registry stays in memory.
    assert!(!base_dir.join("reg.redb").exists());
    assert!(!base_dir.join("reg.sqlite").exists());

    assert!(!engine.persisted(&origin).unwrap());
    assert!(!engine.persist(&origin, false).unwrap());
    assert!(engine.persist(&origin, true).unwrap());
    assert!(engine.persisted(&origin).unwrap());
    assert_eq!(
        engine.estimate(&origin).unwrap(),
        (0, 10 * 1024 * 1024 * 1024)
    );

    // Another in-memory registry does not see this one's data.
    let mut other_engine = RedbEngine::memory(base_dir.clone()).unwrap();
    assert!(other_engine.list_databases(bottle_id).unwrap().is_empty());

    engine.delete_database(bottle_id, "test".to_string()).unwrap();
    assert!(!path.exists());
    assert!(engine.list_databases(bottle_id).unwrap().is_empty());
}
