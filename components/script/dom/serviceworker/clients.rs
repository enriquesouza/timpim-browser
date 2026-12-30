/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::collections::VecDeque;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::{GenericCallback, GenericSend, GenericSender};
use servo_base::id::ServiceWorkerId;
use servo_constellation_traits::{
    ServiceWorkerClientFrameType, ServiceWorkerClientInfo, ServiceWorkerMsg,
};

use crate::dom::bindings::codegen::Bindings::ClientBinding::FrameType;
use crate::dom::bindings::codegen::Bindings::ClientsBinding::ClientsMethods;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::client::Client;
use crate::dom::globalscope::GlobalScope;
use crate::dom::{Promise, RootedPromise, TracedPromise};
use crate::realms::enter_auto_realm;

/// <https://w3c.github.io/ServiceWorker/#clients-interface>
#[dom_struct]
pub(crate) struct Clients {
    reflector_: Reflector,

    #[no_trace]
    swmanager_sender: GenericSender<ServiceWorkerMsg>,

    #[no_trace]
    worker_id: ServiceWorkerId,

    #[no_trace]
    callback: RefCell<Option<GenericCallback<Option<ServiceWorkerClientInfo>>>>,

    // Dequeue of pending promises for `get()` operations.
    pending_promises: RefCell<VecDeque<TracedPromise>>,
}

impl Clients {
    fn new_inherited(
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        worker_id: ServiceWorkerId,
    ) -> Clients {
        Clients {
            reflector_: Reflector::new(),
            swmanager_sender,
            worker_id,
            callback: Default::default(),
            pending_promises: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        worker_id: ServiceWorkerId,
    ) -> DomRoot<Clients> {
        reflect_dom_object(
            cx,
            Box::new(Clients::new_inherited(swmanager_sender, worker_id)),
            global,
        )
    }

    /// Setup the callback for `get()` results, if this hasn't been done already.
    fn get_or_setup_callback(&self) -> GenericCallback<Option<ServiceWorkerClientInfo>> {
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
            // A callback failure is indistinguishable from "no such client"
            // for `get()`, which resolves with undefined in that case.
            let client_info = match message {
                Ok(inner) => inner,
                Err(err) => {
                    error!("Error in Clients.get callback {:?}.", err);
                    None
                },
            };
            task_source.queue(task!(resolve_get_client_promise: move |cx| {
                let clients = response_listener.root();
                clients.handle_get_response(cx, client_info)
            }));
        })
        .expect("Could not create Clients callback");

        *self.callback.borrow_mut() = Some(callback.clone());

        callback
    }

    /// Continuation of the parallel steps of
    /// <https://w3c.github.io/ServiceWorker/#clients-get>
    fn handle_get_response(
        &self,
        cx: &mut JSContext,
        client_info: Option<ServiceWorkerClientInfo>,
    ) {
        let Some(promise) = self
            .pending_promises
            .borrow_mut()
            .pop_front()
            .map(|promise| promise.root(cx))
        else {
            error!("No pending promise for Clients.get response.");
            return;
        };
        // If no matching client was found, resolve promise with undefined.
        let Some(info) = client_info else {
            promise.resolve_native(cx, &());
            return;
        };
        // Note: the spec's Resolve Get Client Promise can reject with a
        // SecurityError for a matched client that is not a secure context;
        // clients are only enumerated for the requesting worker's own
        // storage key, and `Clients` is itself only exposed in secure
        // contexts, so that branch is not reachable here yet.
        let global = promise.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();
        let frame_type = match info.frame_type {
            ServiceWorkerClientFrameType::Auxiliary => FrameType::Auxiliary,
            ServiceWorkerClientFrameType::TopLevel => FrameType::Top_level,
            ServiceWorkerClientFrameType::Nested => FrameType::Nested,
            ServiceWorkerClientFrameType::None => FrameType::None,
        };
        // The object returned is a new instance on every call.
        // Note: window clients should eventually be `WindowClient`
        // objects; that requires visibility/focus data the constellation
        // does not track yet, so a plain `Client` is returned for now.
        let client = Client::new(
            cx,
            &global,
            self.swmanager_sender.clone(),
            info.url,
            frame_type,
            self.worker_id,
            info.id.into(),
        );
        promise.resolve_native(cx, &*client);
    }
}

impl ClientsMethods<crate::DomTypeHolder> for Clients {
    /// <https://w3c.github.io/ServiceWorker/#dom-clients-get>
    fn Get(&self, cx: &mut JSContext, id: DOMString) -> RootedPromise {
        // Step 1: Let promise be a new promise.
        let global = self.global();
        let promise = Promise::new(cx, &global);
        // Step 2: Run the following steps in parallel: look up the client
        // with the given id among this worker's registration's clients
        // (performed by the service worker manager and constellation).
        // If the lookup cannot even be started, fall back to the
        // not-found behavior and resolve with undefined.
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::GetClient {
                worker_id: self.worker_id,
                id: String::from(id),
                callback: self.get_or_setup_callback(),
            })
            .is_err()
        {
            warn!("Failed to send GetClient to the service worker manager.");
            promise.resolve_native(cx, &());
            return promise;
        }
        self.pending_promises
            .borrow_mut()
            .push_back(promise.to_traced());
        // Step 3: Return promise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-clients-claim>
    fn Claim(&self, cx: &mut JSContext) -> RootedPromise {
        // Step 1: Let promise be a new promise.
        let global = self.global();
        let promise = Promise::new(cx, &global);
        // Step 2: Run the following steps in parallel: invoke Claim Clients
        // with this service worker's registration (performed by the service
        // worker manager and constellation).
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::ClaimClients(self.worker_id))
            .is_err()
        {
            warn!("Failed to send ClaimClients to the service worker manager.");
        }
        // Step 3: Resolve promise with undefined.
        promise.resolve_native(cx, &());
        promise
    }
}
