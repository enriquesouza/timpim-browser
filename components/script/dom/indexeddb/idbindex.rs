/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::cmp::Ordering;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::gc::MutableHandleValue;
use js::jsapi::Heap;
use js::jsval::{JSVal, UndefinedValue};
use js::rust::HandleValue;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::IDBIndexBinding::IDBIndexMethods;
use script_bindings::codegen::GenericBindings::IDBTransactionBinding::IDBTransactionMode;
use script_bindings::domstring::TracedDOMString;
use script_bindings::error::{Error, ErrorResult, Fallible};
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::str::DOMString;
use storage_traits::indexeddb::{
    AsyncOperation, AsyncReadOnlyOperation, IndexedDBKeyRange, IndexedDBRecord,
};

use crate::dom::bindings::codegen::Bindings::IDBCursorBinding::IDBCursorDirection;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::structuredclone;
use crate::dom::globalscope::GlobalScope;
use crate::dom::idbobjectstore::KeyPath;
use crate::dom::indexeddb::idbcursor::{IDBCursor, IterationParam, ObjectStoreOrIndex};
use crate::dom::indexeddb::idbcursorwithvalue::IDBCursorWithValue;
use crate::dom::indexeddb::idbobjectstore::IDBObjectStore;
use crate::dom::indexeddb::idbrequest::{IDBRequest, IdbResult};
use crate::dom::indexeddb::key::{
    EvaluationResult, convert_value_to_key_range, evaluate_key_path_on_value, extract_index_keys,
};

/// The read operations that can be executed against an index.
#[derive(Clone, Copy)]
pub(crate) enum IndexQueryKind {
    Get,
    GetKey,
    GetAll,
    GetAllKeys,
    Count,
}

/// Parameters of a script-side index read request.
///
/// The storage backend only stores object store records and cannot decode
/// their values, so index reads fetch the whole object store and the index
/// entries are derived in script when the records come back.
#[derive(Clone)]
pub(crate) struct IndexQueryParam {
    pub(crate) index: Trusted<IDBIndex>,
    pub(crate) kind: IndexQueryKind,
    /// The range of index keys the query is limited to.
    pub(crate) range: IndexedDBKeyRange,
    pub(crate) count: Option<u32>,
}

/// Derives the entries of an index from raw object store records.
///
/// Each record value is deserialized, the index key is extracted from it with
/// the index key path (expanded per member for multiEntry indexes), and every
/// entry pairs the index key with the record's primary key and serialized
/// value. Entries are sorted by index key, then by primary key. Records whose
/// key path evaluation fails or does not convert to a valid key contribute no
/// entries.
pub(crate) fn compute_index_entries(
    cx: &mut JSContext,
    global: &GlobalScope,
    index: &IDBIndex,
    records: Vec<IndexedDBRecord>,
) -> Result<Vec<IndexedDBRecord>, Error> {
    let mut entries = Vec::new();
    for record in records {
        // Deserialize the record value so the index key can be extracted from it.
        rooted!(&in(cx) let mut value = UndefinedValue());
        let deserialized = postcard::from_bytes(&record.value)
            .map_err(|_| Error::Data(None))
            .and_then(|data| structuredclone::read(cx, global, data, value.handle_mut()));
        if deserialized.is_err() {
            return Err(Error::Data(None));
        }

        // Records whose key path evaluation fails do not belong to the index.
        rooted!(&in(cx) let mut evaluated = UndefinedValue());
        if let EvaluationResult::Failure =
            evaluate_key_path_on_value(cx, value.handle(), &index.key_path, evaluated.handle_mut())?
        {
            continue;
        }

        // One entry per index key; multiEntry indexes may add several.
        for key in extract_index_keys(cx, evaluated.handle(), index.multi_entry)? {
            entries.push(IndexedDBRecord {
                key,
                primary_key: record.key.clone(),
                value: record.value.clone(),
            });
        }
    }

    // Index entries are ordered by index key, with ties broken by primary key.
    entries.sort_by(|a, b| {
        a.key.partial_cmp(&b.key).unwrap_or(Ordering::Equal).then(
            a.primary_key
                .partial_cmp(&b.primary_key)
                .unwrap_or(Ordering::Equal),
        )
    });
    Ok(entries)
}

/// Computes the result of an index read request from raw object store records.
pub(crate) fn handle_index_query(
    cx: &mut JSContext,
    global: &GlobalScope,
    param: &IndexQueryParam,
    records: Vec<IndexedDBRecord>,
) -> Result<IdbResult, Error> {
    let index = param.index.root();
    let mut entries = compute_index_entries(cx, global, &index, records)?;

    // Keep only the entries whose index key is inside the query range.
    entries.retain(|entry| param.range.contains(&entry.key));

    fn limited<T>(mut values: Vec<T>, count: Option<u32>) -> Vec<T> {
        if let Some(count) = count {
            values.truncate(count as usize);
        }
        values
    }

    // The keys an index hands out are the primary keys of its records; the index
    // key only selects them.
    Ok(match param.kind {
        IndexQueryKind::Get => match entries.first() {
            Some(entry) => IdbResult::Value(entry.value.clone()),
            None => IdbResult::None,
        },
        IndexQueryKind::GetKey => match entries.first() {
            Some(entry) => IdbResult::Key(entry.primary_key.clone()),
            None => IdbResult::None,
        },
        IndexQueryKind::GetAll => IdbResult::Values(limited(
            entries.into_iter().map(|entry| entry.value).collect(),
            param.count,
        )),
        IndexQueryKind::GetAllKeys => IdbResult::Keys(limited(
            entries.into_iter().map(|entry| entry.primary_key).collect(),
            param.count,
        )),
        IndexQueryKind::Count => IdbResult::Count(entries.len() as u64),
    })
}

#[dom_struct]
pub(crate) struct IDBIndex {
    reflector_: Reflector,
    object_store: Dom<IDBObjectStore>,
    name: DomRefCell<TracedDOMString>,
    multi_entry: bool,
    unique: bool,
    key_path: KeyPath,
    #[ignore_malloc_size_of = "mozjs"]
    cached_key_path: Heap<JSVal>,
}

impl IDBIndex {
    pub fn new_inherited(
        object_store: &IDBObjectStore,
        name: DOMString,
        multi_entry: bool,
        unique: bool,
        key_path: KeyPath,
    ) -> IDBIndex {
        IDBIndex {
            reflector_: Reflector::new(),
            object_store: Dom::from_ref(object_store),
            name: DomRefCell::new(name.traced()),
            multi_entry,
            unique,
            key_path,
            cached_key_path: Heap::default(),
        }
    }

    pub fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        object_store: &IDBObjectStore,
        name: DOMString,
        multi_entry: bool,
        unique: bool,
        key_path: KeyPath,
    ) -> DomRoot<IDBIndex> {
        reflect_dom_object(
            cx,
            Box::new(IDBIndex::new_inherited(
                object_store,
                name,
                multi_entry,
                unique,
                key_path,
            )),
            global,
        )
    }

    pub(crate) fn object_store(&self) -> DomRoot<IDBObjectStore> {
        DomRoot::from_ref(&self.object_store)
    }

    pub(crate) fn verify_not_deleted(&self) -> ErrorResult {
        let stored_name = self.name.borrow().clone().root();
        let transaction = self.object_store.transaction();
        if !self.object_store.has_index(&stored_name) ||
            !transaction
                .get_db()
                .object_store_exists(&self.object_store.get_name())
        {
            return Err(Error::InvalidState(Some(
                "Index or its object store has been deleted".to_owned(),
            )));
        }
        Ok(())
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbindex-opencursor>
    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbindex-openkeycursor>
    fn open_cursor(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        direction: IDBCursorDirection,
        key_only: bool,
    ) -> Fallible<DomRoot<IDBRequest>> {
        // Step 1. Let transaction be this’s object store's transaction.
        let transaction = self.object_store.transaction();

        // Step 2. If index or its object store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // Step 3. If transaction is not active, throw a "TransactionInactiveError" DOMException.
        if !transaction.is_active() || !transaction.is_usable() {
            return Err(Error::TransactionInactive(Some(
                "Transaction is not active".to_owned(),
            )));
        }

        // Step 4. Let range be the result of running the steps to convert a value to a key range with query.
        let range = convert_value_to_key_range(cx, query, Some(false))?;

        // Step 5. Let cursor be a new cursor with transaction, direction, source: Index, range.
        let cursor = if key_only {
            IDBCursor::new(
                cx,
                &self.global(),
                &transaction,
                direction,
                false,
                ObjectStoreOrIndex::Index(Dom::from_ref(self)),
                range.clone(),
                key_only,
            )
        } else {
            DomRoot::upcast(IDBCursorWithValue::new(
                cx,
                &self.global(),
                &transaction,
                direction,
                false,
                ObjectStoreOrIndex::Index(Dom::from_ref(self)),
                range.clone(),
                key_only,
            ))
        };

        // Step 6. Asynchronously execute a request with iteration_param.
        let iteration_param = IterationParam {
            cursor: Trusted::new(&cursor),
            key: None,
            primary_key: None,
            count: None,
        };

        IDBRequest::execute_async(
            cx,
            &self.object_store,
            |callback| {
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Iterate {
                    callback,
                    // The backend can only filter by primary key, which would
                    // corrupt index semantics; the whole store is fetched and
                    // the cursor range is applied in script by iterate_cursor
                    // once the index entries are derived.
                    key_range: IndexedDBKeyRange::default(),
                })
            },
            None,
            Some(iteration_param),
        )
        .inspect(|request| cursor.set_request(request))
    }

    /// Shared steps of the index read operations
    /// (get, getKey, getAll, getAllKeys and count).
    fn execute_read_query(
        &self,
        cx: &mut JSContext,
        kind: IndexQueryKind,
        query: HandleValue,
        count: Option<u32>,
    ) -> Fallible<DomRoot<IDBRequest>> {
        // If index or its object store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // If transaction is not active, throw a "TransactionInactiveError" DOMException.
        let transaction = self.object_store.transaction();
        if !transaction.is_active() || !transaction.is_usable() {
            return Err(Error::TransactionInactive(Some(
                "Transaction is not active".to_owned(),
            )));
        }

        // Let range be the result of converting a value to a key range with query.
        // The null-disallowed flag is only set for get and getKey.
        let null_disallowed = matches!(kind, IndexQueryKind::Get | IndexQueryKind::GetKey);
        let range = convert_value_to_key_range(cx, query, Some(null_disallowed))?;

        IDBRequest::execute_async_index_query(cx, self, kind, range, count)
    }
}

impl IDBIndexMethods<crate::DomTypeHolder> for IDBIndex {
    /// <https://www.w3.org/TR/IndexedDB/#dom-idbindex-name>
    fn Name(&self) -> DOMString {
        self.name.borrow().clone().root()
    }

    /// <https://www.w3.org/TR/IndexedDB/#ref-for-dom-idbindex-name%E2%91%A2>
    fn SetName(&self, name: DOMString) -> ErrorResult {
        // Step 1: Let name be the given value.
        // Step 2: Let transaction be this’s transaction.
        let transaction = self.object_store.transaction();

        // Step 3: Let index be this’s index.
        // We do not have an explicit object representing the underlying index.

        // Step 4: If transaction is not an upgrade transaction, throw an "InvalidStateError" DOMException.
        if transaction.get_mode() != IDBTransactionMode::Versionchange {
            return Err(Error::InvalidState(Some(
                "Transaction is not an upgrade transaction".to_owned(),
            )));
        }

        // Step 5: If transaction’s state is not active, then throw a "TransactionInactiveError" DOMException.
        if !transaction.is_active() {
            return Err(Error::TransactionInactive(Some(
                "Transaction is not active while updating index name".to_owned(),
            )));
        }

        // Step 6: If index or index’s object store has been deleted, throw an "InvalidStateError" DOMException.
        let mut stored_name = self.name.borrow_mut();
        if !self.object_store.has_index(&stored_name) ||
            !transaction
                .get_db()
                .object_store_exists(&self.object_store.get_name())
        {
            return Err(Error::InvalidState(Some(
                "Index or its object store has been deleted".to_owned(),
            )));
        }

        // Step 7: If index’s name is equal to name, terminate these steps.
        if *stored_name == *name {
            return Ok(());
        }

        // Step 8: If an index named name already exists in index’s object store, throw a "ConstraintError" DOMException.
        if self.object_store.has_index(&name) {
            return Err(Error::Constraint(Some(
                "An index with the given name already exists".to_owned(),
            )));
        }

        // Step 9: Set index’s name to name.
        self.object_store.rename_index(&stored_name, &name);

        // Step 10: Set this’s name to name.
        *stored_name = name.traced();
        Ok(())
    }

    /// <https://www.w3.org/TR/IndexedDB/#dom-idbindex-objectstore>
    fn ObjectStore(&self) -> DomRoot<IDBObjectStore> {
        self.object_store.as_rooted()
    }

    /// <https://www.w3.org/TR/IndexedDB/#dom-idbindex-multientry>
    fn MultiEntry(&self) -> bool {
        self.multi_entry
    }

    /// <https://www.w3.org/TR/IndexedDB/#dom-idbindex-unique>
    fn Unique(&self) -> bool {
        self.unique
    }

    /// <https://www.w3.org/TR/IndexedDB/#dom-idbindex-keypath>
    fn KeyPath(&self, cx: &mut JSContext, mut retval: MutableHandleValue) {
        if self.cached_key_path.get().is_undefined() {
            match &self.key_path {
                KeyPath::String(string) => string.to_jsval(cx, retval.reborrow()),
                KeyPath::StringSequence(sequence) => sequence.to_jsval(cx, retval.reborrow()),
            }
            self.cached_key_path.set(retval.get());
        } else {
            retval.set(self.cached_key_path.get());
        }
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbindex-opencursor>
    fn OpenCursor(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        direction: IDBCursorDirection,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.open_cursor(cx, query, direction, false)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbindex-openkeycursor>
    fn OpenKeyCursor(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        direction: IDBCursorDirection,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.open_cursor(cx, query, direction, true)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbindex-get>
    fn Get(&self, cx: &mut JSContext, query: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        self.execute_read_query(cx, IndexQueryKind::Get, query, None)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbindex-getkey>
    fn GetKey(&self, cx: &mut JSContext, query: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        self.execute_read_query(cx, IndexQueryKind::GetKey, query, None)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbindex-getall>
    fn GetAll(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        count: Option<u32>,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.execute_read_query(cx, IndexQueryKind::GetAll, query, count)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbindex-getallkeys>
    fn GetAllKeys(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        count: Option<u32>,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.execute_read_query(cx, IndexQueryKind::GetAllKeys, query, count)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbindex-count>
    fn Count(&self, cx: &mut JSContext, query: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        self.execute_read_query(cx, IndexQueryKind::Count, query, None)
    }
}
