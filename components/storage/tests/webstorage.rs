/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::{Path, PathBuf};

use profile::mem as profile_mem;
use servo_base::generic_channel as base_channel;
use servo_base::generic_channel::GenericSend;
use servo_base::id::TEST_WEBVIEW_ID;
use servo_default_resources as _;
use servo_url::{ImmutableOrigin, ServoUrl};
use storage::DataDirectory;
use storage_traits::StorageThreads;
use storage_traits::webstorage_thread::{WebStorageThreadMsg, WebStorageType};

pub(crate) struct WebStorageTest {
    data_directory: Option<DataDirectory>,
    private_data_directory: Option<DataDirectory>,
    threads: StorageThreads,
    private: bool,
}

impl WebStorageTest {
    pub(crate) fn create_threads() -> (
        DataDirectory,
        DataDirectory,
        (StorageThreads, StorageThreads),
    ) {
        let mem_profiler_chan = profile_mem::Profiler::create();
        let data_directory = DataDirectory::temporary_with_fallback(None);
        let private_data_directory = DataDirectory::temporary_with_fallback(None);
        let threads = storage::new_storage_threads(
            mem_profiler_chan,
            &data_directory,
            &private_data_directory,
        );
        (data_directory, private_data_directory, threads)
    }

    pub(crate) fn new() -> Self {
        let (data_directory, private_data_directory, threads) = Self::create_threads();
        Self {
            data_directory: Some(data_directory),
            private_data_directory: Some(private_data_directory),
            threads: threads.1,
            private: false,
        }
    }

    fn new_private() -> Self {
        let (data_directory, private_data_directory, threads) = Self::create_threads();
        Self {
            data_directory: Some(data_directory),
            private_data_directory: Some(private_data_directory),
            threads: threads.0,
            private: true,
        }
    }

    pub(crate) fn restart(mut self) -> Self {
        let data_directory = self.data_directory.take().unwrap();
        let private_data_directory = self.private_data_directory.take().unwrap();
        let mem_profiler_chan = profile_mem::Profiler::create();
        let threads = storage::new_storage_threads(
            mem_profiler_chan,
            &data_directory,
            &private_data_directory,
        );

        Self {
            data_directory: Some(data_directory),
            private_data_directory: Some(private_data_directory),
            threads: if self.private { threads.0 } else { threads.1 },
            private: self.private,
        }
    }

    pub(crate) fn threads(&self) -> StorageThreads {
        self.threads.clone()
    }

    fn data_directory(&self) -> &DataDirectory {
        self.data_directory
            .as_ref()
            .expect("webstorage test should have a data directory")
    }

    /// Returns the directory where the storage thread keeps data for `origin`, mirroring
    /// `WebStorageManager::get_origin_location`.
    pub(crate) fn origin_location(&self, origin: &ImmutableOrigin) -> PathBuf {
        const NAMESPACE_SERVO_WEBSTORAGE: uuid::Uuid = uuid::Uuid::from_bytes([
            0x37, 0x9e, 0x56, 0xb0, 0x1a, 0x76, 0x44, 0xc5, 0xa4, 0xdb, 0xe2, 0x18, 0xc5, 0xc8,
            0xa3, 0x5d,
        ]);
        let origin_uuid = uuid::Uuid::new_v5(
            &NAMESPACE_SERVO_WEBSTORAGE,
            origin.ascii_serialization().as_bytes(),
        );
        self.data_directory()
            .subdirectory("webstorage")
            .join(origin_uuid.to_string())
    }

    pub(crate) fn length(&self, storage_type: WebStorageType, origin: &ImmutableOrigin) -> usize {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.threads
            .send(WebStorageThreadMsg::Length(
                sender,
                storage_type,
                TEST_WEBVIEW_ID,
                origin.clone(),
            ))
            .unwrap();
        receiver.recv().unwrap()
    }

    pub(crate) fn key(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
        index: u32,
    ) -> Option<String> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.threads
            .send(WebStorageThreadMsg::Key(
                sender,
                storage_type,
                TEST_WEBVIEW_ID,
                origin.clone(),
                index,
            ))
            .unwrap();
        receiver.recv().unwrap()
    }

    pub(crate) fn keys(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
    ) -> Vec<String> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.threads
            .send(WebStorageThreadMsg::Keys(
                sender,
                storage_type,
                TEST_WEBVIEW_ID,
                origin.clone(),
            ))
            .unwrap();
        receiver.recv().unwrap()
    }

    pub(crate) fn get_item(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
        key: &str,
    ) -> Option<String> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.threads
            .send(WebStorageThreadMsg::GetItem(
                sender,
                storage_type,
                TEST_WEBVIEW_ID,
                origin.clone(),
                key.into(),
            ))
            .unwrap();
        receiver.recv().unwrap()
    }

    pub(crate) fn set_item(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
        key: &str,
        value: &str,
    ) -> Result<(bool, Option<String>), ()> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.threads
            .send(WebStorageThreadMsg::SetItem(
                sender,
                storage_type,
                TEST_WEBVIEW_ID,
                origin.clone(),
                key.into(),
                value.into(),
            ))
            .unwrap();
        receiver.recv().unwrap()
    }

    pub(crate) fn remove_item(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
        key: &str,
    ) -> Option<String> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.threads
            .send(WebStorageThreadMsg::RemoveItem(
                sender,
                storage_type,
                TEST_WEBVIEW_ID,
                origin.clone(),
                key.into(),
            ))
            .unwrap();
        receiver.recv().unwrap()
    }

    pub(crate) fn clear(&self, storage_type: WebStorageType, origin: &ImmutableOrigin) -> bool {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.threads
            .send(WebStorageThreadMsg::Clear(
                sender,
                storage_type,
                TEST_WEBVIEW_ID,
                origin.clone(),
            ))
            .unwrap();
        receiver.recv().unwrap()
    }

    /// Gracefully shut down the webstorage thread to avoid dangling threads in tests.
    fn shutdown(&self) {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.threads
            .send(WebStorageThreadMsg::Exit(sender))
            .expect("failed to send Exit");
        // Wait for acknowledgement so the thread terminates before the test ends.
        let _ = receiver.recv();
    }
}

impl Drop for WebStorageTest {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[test]
fn set_and_get_item() {
    let test = WebStorageTest::new();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Set a value.
    let result = test.set_item(WebStorageType::Local, &url.origin(), "foo", "bar");
    assert_eq!(result, Ok((true, None)));

    // Retrieve the value.
    let result = test.get_item(WebStorageType::Local, &url.origin(), "foo");
    assert_eq!(result, Some("bar".into()));
}

#[test]
fn set_and_get_item_in_private() {
    let test = WebStorageTest::new_private();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Set a value.
    let result = test.set_item(WebStorageType::Local, &url.origin(), "foo", "bar");
    assert_eq!(result, Ok((true, None)));

    // Retrieve the value.
    let result = test.get_item(WebStorageType::Local, &url.origin(), "foo");
    assert_eq!(result, Some("bar".into()));
}

#[test]
fn length_key_and_keys() {
    let test = WebStorageTest::new();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Insert two items.
    for (k, v) in [("foo", "v1"), ("bar", "v2")] {
        let _ = test.set_item(WebStorageType::Local, &url.origin(), k, v);
    }

    // Verify length.
    let result = test.length(WebStorageType::Local, &url.origin());
    assert_eq!(result, 2);

    // Verify key(0) returns one of the inserted keys.
    let result = test.key(WebStorageType::Local, &url.origin(), 0);
    let key0 = result.unwrap();
    assert!(key0 == "foo" || key0 == "bar");

    // Verify keys vector contains both keys.
    let result = test.keys(WebStorageType::Local, &url.origin());
    assert_eq!(result.len(), 2);
    assert!(result.contains(&"foo".to_string()));
    assert!(result.contains(&"bar".to_string()));
}

#[test]
fn remove_item_and_clear() {
    let test = WebStorageTest::new();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Insert items.
    for (k, v) in [("foo", "v1"), ("bar", "v2")] {
        let _ = test.set_item(WebStorageType::Local, &url.origin(), k, v);
    }

    // Remove one item and verify old value is returned.
    let result = test.remove_item(WebStorageType::Local, &url.origin(), "foo");
    assert_eq!(result, Some("v1".into()));

    // Removing again should return None.
    let result = test.remove_item(WebStorageType::Local, &url.origin(), "foo");
    assert_eq!(result, None);

    // Clear storage and verify it reported change.
    let result = test.clear(WebStorageType::Local, &url.origin());
    assert!(result);

    // Length should now be zero.
    let result = test.length(WebStorageType::Local, &url.origin());
    assert_eq!(result, 0);
}

fn test_origin_descriptors(
    test: WebStorageTest,
    storage_type: WebStorageType,
    survives_restart: bool,
) {
    let threads = test.threads();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Set a value.
    let _ = test.set_item(storage_type, &url.origin(), "foo", "bar");

    // Verify descriptors.
    let descriptors = threads.webstorage_origins(storage_type);
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].name, "https://example.com");

    // Restart storage threads.
    let test = test.restart();
    let threads = test.threads();

    // There should still be descriptors.
    let descriptors = threads.webstorage_origins(storage_type);
    if survives_restart {
        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].name, "https://example.com");
    } else {
        assert!(descriptors.is_empty());
    }
}

#[test]
fn origin_descriptors_session() {
    let test = WebStorageTest::new();
    test_origin_descriptors(
        test,
        WebStorageType::Session,
        /* survives_restart */ false,
    );
}

#[test]
fn origin_descriptors_local() {
    let test = WebStorageTest::new();
    test_origin_descriptors(
        test,
        WebStorageType::Local,
        /* survives_restart */ true,
    );
}

fn test_clear_data_for_sites(test: WebStorageTest, storage_type: WebStorageType) {
    let threads = test.threads();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Set a value.
    let _ = test.set_item(storage_type, &url.origin(), "foo", "bar");

    // Verify length.
    let result = test.length(storage_type, &url.origin());
    assert_eq!(result, 1);

    // Verify descriptors.
    let descriptors = threads.webstorage_origins(storage_type);
    assert_eq!(descriptors.len(), 1);

    // Clear site.
    threads.clear_webstorage_for_sites(storage_type, &["example.com"]);

    // Length should now be zero.
    let result = test.length(storage_type, &url.origin());
    assert_eq!(result, 0);

    // There should now be no descriptors (read-only length checks must not recreate them).
    let descriptors = threads.webstorage_origins(storage_type);
    assert_eq!(descriptors.len(), 0);

    // Restart storage threads.
    let test = test.restart();
    let threads = test.threads();

    // Length should still be zero.
    let result = test.length(storage_type, &url.origin());
    assert_eq!(result, 0);

    // There should still be no descriptors.
    let descriptors = threads.webstorage_origins(storage_type);
    assert_eq!(descriptors.len(), 0);

    // Set a different value.
    let _ = test.set_item(storage_type, &url.origin(), "foo2", "bar2");

    // Verify the original value doesn't exist.
    let result = test.get_item(storage_type, &url.origin(), "foo");
    assert_eq!(result, None);
}

#[test]
fn clear_data_for_sites_session() {
    let test = WebStorageTest::new();
    test_clear_data_for_sites(test, WebStorageType::Session);
}

#[test]
fn clear_data_for_sites_local() {
    let test = WebStorageTest::new();
    test_clear_data_for_sites(test, WebStorageType::Local);
}

#[test]
fn clear_data_for_sites_local_private() {
    let test = WebStorageTest::new_private();
    test_clear_data_for_sites(test, WebStorageType::Local);
}

#[test]
fn no_storage_type_conflict() {
    // Ensures that editing session storage does not affect local storage and vice versa.
    let mut test = WebStorageTest::new();
    let url = ServoUrl::parse("https://example.com").unwrap();
    test.set_item(
        WebStorageType::Local,
        &url.origin(),
        "key".into(),
        "local_value".into(),
    )
    .unwrap();
    // Set session storage item.
    test.set_item(
        WebStorageType::Session,
        &url.origin(),
        "key".into(),
        "session_value".into(),
    )
    .unwrap();
    // Shutdown threads to ensure data is cleared from session storage and local storage is loaded from disk
    test = test.restart();
    let result = test.get_item(WebStorageType::Local, &url.origin(), "key".into());
    assert_eq!(result, Some("local_value".into()));
    // Get session storage item.
    let result = test.get_item(WebStorageType::Session, &url.origin(), "key".into());
    assert_eq!(result, None);
}

#[test]
fn local_storage_persists_across_restart() {
    let mut test = WebStorageTest::new();
    let url = ServoUrl::parse("https://persist.example").unwrap();
    let origin = url.origin();

    assert_eq!(
        test.set_item(WebStorageType::Local, &origin, "foo", "bar"),
        Ok((true, None))
    );
    assert_eq!(
        test.set_item(WebStorageType::Local, &origin, "baz", "qux"),
        Ok((true, None))
    );
    assert_eq!(
        test.remove_item(WebStorageType::Local, &origin, "baz"),
        Some("qux".into())
    );

    // Restarting shuts down the old storage thread (dropping its environment, which saves the
    // data to `webstorage.redb`) and starts a new thread that must load it back from disk.
    test = test.restart();

    assert_eq!(
        test.get_item(WebStorageType::Local, &origin, "foo"),
        Some("bar".into())
    );
    assert_eq!(test.get_item(WebStorageType::Local, &origin, "baz"), None);
    assert_eq!(test.length(WebStorageType::Local, &origin), 1);

    let origin_location = test.origin_location(&origin);
    assert!(origin_location.join("webstorage.redb").exists());
    assert!(!origin_location.join("webstorage.sqlite").exists());

    // Updates are also persisted, and a second restart sees only the updated value.
    assert_eq!(
        test.set_item(WebStorageType::Local, &origin, "foo", "updated"),
        Ok((true, Some("bar".into())))
    );
    test = test.restart();
    assert_eq!(
        test.get_item(WebStorageType::Local, &origin, "foo"),
        Some("updated".into())
    );
    assert_eq!(test.length(WebStorageType::Local, &origin), 1);
}

fn create_legacy_webstorage_sqlite(path: &Path, entries: &[(&str, &str)]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE data (id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT, value TEXT);",
        )
        .unwrap();
    for (key, value) in entries {
        connection
            .execute(
                "INSERT INTO data (key, value) VALUES (?1, ?2);",
                rusqlite::params![*key, *value],
            )
            .unwrap();
    }
}

#[test]
fn migrates_legacy_sqlite_webstorage_to_redb() {
    let mut test = WebStorageTest::new();
    let url = ServoUrl::parse("https://legacy.example").unwrap();
    let origin = url.origin();

    let origin_location = test.origin_location(&origin);
    let legacy_path = origin_location.join("webstorage.sqlite");
    create_legacy_webstorage_sqlite(
        &legacy_path,
        &[("alpha", "1"), ("beta", "2"), ("gamma", "3")],
    );
    let legacy_bytes_before = std::fs::read(&legacy_path).unwrap();

    // The first access migrates the rows from `webstorage.sqlite` into `webstorage.redb`.
    assert_eq!(test.length(WebStorageType::Local, &origin), 3);
    assert_eq!(
        test.get_item(WebStorageType::Local, &origin, "beta"),
        Some("2".into())
    );
    assert_eq!(
        test.key(WebStorageType::Local, &origin, 0),
        Some("alpha".into())
    );
    assert_eq!(
        test.keys(WebStorageType::Local, &origin),
        vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()]
    );

    // The legacy SQLite file is left intact next to the new redb file.
    assert!(origin_location.join("webstorage.redb").exists());
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes_before);

    // New changes are written to redb, never to the legacy SQLite file.
    assert_eq!(
        test.set_item(WebStorageType::Local, &origin, "beta", "two"),
        Ok((true, Some("2".into())))
    );
    assert_eq!(
        test.remove_item(WebStorageType::Local, &origin, "gamma"),
        Some("3".into())
    );

    // After a restart the redb file is reopened directly (migration runs only once) and the
    // changes made after migration are preserved.
    test = test.restart();
    assert_eq!(test.length(WebStorageType::Local, &origin), 2);
    assert_eq!(
        test.get_item(WebStorageType::Local, &origin, "alpha"),
        Some("1".into())
    );
    assert_eq!(
        test.get_item(WebStorageType::Local, &origin, "beta"),
        Some("two".into())
    );
    assert_eq!(test.get_item(WebStorageType::Local, &origin, "gamma"), None);
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes_before);
}

#[test]
fn remove_webview_prunes_session_storage_and_origins() {
    let test = WebStorageTest::new();
    let threads = test.threads();
    let url = ServoUrl::parse("https://session-leak.example").unwrap();
    let origin = url.origin();

    assert_eq!(
        test.set_item(WebStorageType::Session, &origin, "token", "secret"),
        Ok((true, None))
    );
    assert_eq!(threads.webstorage_origins(WebStorageType::Session).len(), 1);

    threads.remove_webstorage_webview(TEST_WEBVIEW_ID);

    assert_eq!(test.length(WebStorageType::Session, &origin), 0);
    assert_eq!(
        test.get_item(WebStorageType::Session, &origin, "token"),
        None
    );
    assert!(
        threads
            .webstorage_origins(WebStorageType::Session)
            .is_empty()
    );
}

#[test]
fn trim_memory_reloads_local_storage_from_disk() {
    let test = WebStorageTest::new();
    let threads = test.threads();
    let url = ServoUrl::parse("https://trim-reload.example").unwrap();
    let origin = url.origin();

    assert_eq!(
        test.set_item(WebStorageType::Local, &origin, "k", "v"),
        Ok((true, None))
    );
    threads.trim_memory();
    assert_eq!(
        test.get_item(WebStorageType::Local, &origin, "k"),
        Some("v".into())
    );
}
