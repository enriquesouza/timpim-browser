/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use script_bindings::str::USVString;
use servo_base::generic_channel::{self, GenericCallback, GenericSend, GenericSender};
use servo_base::id::ServiceWorkerId;
use servo_constellation_traits::{
    ServiceWorkerClientFrameType, ServiceWorkerClientInfo, ServiceWorkerMsg,
};
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::ClientBinding::FrameType;
use crate::dom::bindings::codegen::Bindings::ClientsBinding::ClientsMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::client::Client;
use crate::dom::globalscope::GlobalScope;
use crate::dom::serviceworker::serviceworkerglobalscope::ServiceWorkerGlobalScope;
use crate::dom::windowclient::WindowClient;
use crate::dom::{Promise, RootedPromise};
use crate::realms::enter_auto_realm;

/// <https://w3c.github.io/ServiceWorker/#clients-interface>
#[dom_struct]
pub(crate) struct Clients {
    reflector_: Reflector,

    #[no_trace]
    swmanager_sender: GenericSender<ServiceWorkerMsg>,

    #[no_trace]
    worker_id: ServiceWorkerId,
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

    /// Continuation of the parallel steps of
    /// <https://w3c.github.io/ServiceWorker/#clients-get>, resolving the
    /// promise of the one `get()` call this response belongs to.
    fn resolve_get_promise(
        &self,
        cx: &mut JSContext,
        promise: RootedPromise,
        client_info: Option<ServiceWorkerClientInfo>,
    ) {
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
        // The object returned is a new instance on every call. Per
        // Resolve Get Client Promise, window clients resolve with a
        // `WindowClient`; worker clients are the only ones whose frame
        // type is "none" (<https://w3c.github.io/ServiceWorker/#get-frame-type>),
        // which is what `ServiceWorkerClientInfo` already carries.
        // Note: `visibilityState`, `focused` and `type` are not in this
        // base's WebIDL or in `ServiceWorkerClientInfo` yet.
        match frame_type {
            FrameType::None => {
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
            },
            _ => {
                let client = WindowClient::new(
                    cx,
                    &global,
                    self.swmanager_sender.clone(),
                    info.url,
                    frame_type,
                    self.worker_id,
                    info.id.into(),
                );
                promise.resolve_native(cx, &*client);
            },
        }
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
        // The callback is created per request and captures this call's own
        // promise, mirroring `IDBFactory::Databases`: the manager may
        // answer `None` directly while an earlier request still awaits
        // the constellation, so a shared FIFO of pending promises could
        // resolve the wrong one when replies arrive out of order.
        // Note: the option is required to pass the promise to a task from
        // within the generic callback, see #41356
        let mut trusted_promise: Option<TrustedPromise> = Some(TrustedPromise::new(&promise));
        let response_listener = Trusted::new(self);
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let callback = GenericCallback::new(move |message| {
            let Some(trusted_promise) = trusted_promise.take() else {
                return error!("Callback for Clients.get called twice.");
            };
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
                let promise = trusted_promise.root(cx);
                let clients = response_listener.root();
                clients.resolve_get_promise(cx, promise, client_info)
            }));
        })
        .expect("Could not create Clients.get callback");
        // If the lookup cannot even be started, fall back to the
        // not-found behavior and resolve with undefined.
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::GetClient {
                worker_id: self.worker_id,
                id: String::from(id),
                callback,
            })
            .is_err()
        {
            warn!("Failed to send GetClient to the service worker manager.");
            promise.resolve_native(cx, &());
            return promise;
        }
        // Step 3: Return promise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#clients-openwindow>
    fn OpenWindow(&self, cx: &mut JSContext, url: USVString) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 1: Let url be the result of parsing url with this's
        // relevant settings object's API base URL.
        // Step 2: If url is failure, return a promise rejected with a
        // TypeError.
        let base_url = global.api_base_url();
        let parsed_url = match ServoUrl::parse_with_base(Some(&base_url), url.as_ref()) {
            Ok(parsed_url) => parsed_url,
            Err(_) => {
                promise.reject_error(
                    cx,
                    Error::Type(c"Failed to parse URL for openWindow".to_owned()),
                );
                return promise;
            },
        };

        // Step 3: If url is `about:blank`, return a promise rejected
        // with a TypeError.
        // URLs with a non-http(s) scheme (e.g. view-source:) are also
        // rejected with a TypeError here: the spec's Navigate step for
        // the new context throws for them, and the required rejection
        // ordering (before the activation check) matches that outcome.
        let is_about_blank = parsed_url.scheme() == "about" && parsed_url.path() == "blank";
        if is_about_blank || !matches!(parsed_url.scheme(), "http" | "https") {
            promise.reject_error(
                cx,
                Error::Type(c"URL is not a valid URL for openWindow".to_owned()),
            );
            return promise;
        }

        let Some(service_worker_global) = global.downcast::<ServiceWorkerGlobalScope>() else {
            promise.reject_error(
                cx,
                Error::Type(c"openWindow called outside a service worker".to_owned()),
            );
            return promise;
        };

        // Step 4: If no Window in this origin has transient
        // activation, return a promise rejected with an
        // InvalidAccessError.
        // Service workers do not have a Window of their own and no
        // event dispatched to them grants activation yet, so this
        // checks (and below, consumes) the worker's own transient
        // activation state instead; until a granting event exists
        // this always rejects, preserving the previous behaviour of
        // never opening a window.
        if !service_worker_global.has_transient_activation() {
            promise.reject_error(cx, Error::InvalidAccess(None));
            return promise;
        }
        service_worker_global.consume_user_activation();

        // Steps 5-7: Create a new top-level browsing context and
        // navigate it to url. This is performed by the service worker
        // manager and the constellation, which ask the embedder to
        // open a new webview; like `window.open`, this blocks until
        // the constellation responds.
        let scope_origin = service_worker_global.scope_url().origin();
        let opened_url = generic_channel::channel().and_then(|(sender, receiver)| {
            self.swmanager_sender
                .send(ServiceWorkerMsg::OpenWindow {
                    worker_id: self.worker_id,
                    url: parsed_url.clone(),
                    response_sender: sender,
                })
                .ok()?;
            receiver.recv().ok().flatten()
        });

        match opened_url {
            Some(opened_url) if opened_url.origin() == scope_origin => {
                // Step 7.7.2-3: Create a WindowClient for the new
                // context and resolve promise with it.
                let window_client = WindowClient::new(
                    cx,
                    &global,
                    self.swmanager_sender.clone(),
                    opened_url,
                    FrameType::Top_level,
                    self.worker_id,
                );
                promise.resolve_native(cx, &Some(window_client));
            },
            // Step 7.7.1: If the new context's storage key is not
            // equal to this service worker registration's storage key
            // (approximated here by origin), or no window was opened
            // (e.g. the embedder refused), resolve promise with null.
            _ => {
                promise.resolve_native(cx, &None::<DomRoot<WindowClient>>);
            },
        }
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
