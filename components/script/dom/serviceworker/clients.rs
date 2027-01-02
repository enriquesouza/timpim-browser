/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use script_bindings::str::USVString;
use servo_base::generic_channel::{GenericCallback, GenericSender};
use servo_base::id::ServiceWorkerId;
use servo_constellation_traits::{
    OpenWindowResult, ServiceWorkerClientFrameType, ServiceWorkerClientInfo,
    ServiceWorkerClientType, ServiceWorkerMsg,
};
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::ClientBinding::{ClientType, FrameType};
use crate::dom::bindings::codegen::Bindings::ClientsBinding::ClientsMethods;
use crate::dom::bindings::codegen::GenericBindings::ClientsBinding::ClientQueryOptions;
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

    /// Create the `Client` (or `WindowClient`) object for one
    /// enumerated client snapshot. The object returned is a new
    /// instance on every call. Window clients get a `WindowClient`;
    /// worker clients are the only ones whose frame type is "none"
    /// (<https://w3c.github.io/ServiceWorker/#get-frame-type>).
    /// Note: `visibilityState` and `focused` are not in this base's
    /// WebIDL or in `ServiceWorkerClientInfo` yet.
    fn make_client(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        info: ServiceWorkerClientInfo,
    ) -> DomRoot<Client> {
        let frame_type = match info.frame_type {
            ServiceWorkerClientFrameType::Auxiliary => FrameType::Auxiliary,
            ServiceWorkerClientFrameType::TopLevel => FrameType::Top_level,
            ServiceWorkerClientFrameType::Nested => FrameType::Nested,
            ServiceWorkerClientFrameType::None => FrameType::None,
        };
        match frame_type {
            FrameType::None => Client::new(
                cx,
                global,
                self.swmanager_sender.clone(),
                info.url,
                frame_type,
                self.worker_id,
                info.pipeline_id,
                info.id.into(),
                ClientType::Worker,
            ),
            _ => DomRoot::upcast(WindowClient::new(
                cx,
                global,
                self.swmanager_sender.clone(),
                info.url,
                frame_type,
                self.worker_id,
                info.pipeline_id,
                info.id.into(),
            )),
        }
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
        let client = self.make_client(cx, &global, info);
        promise.resolve_native(cx, &*client);
    }

    /// Continuation of the parallel steps of
    /// <https://w3c.github.io/ServiceWorker/#dom-clients-matchall>,
    /// resolving the promise of the one `matchAll()` call this response
    /// belongs to with the enumerated clients.
    fn resolve_match_all_promise(
        &self,
        cx: &mut JSContext,
        promise: RootedPromise,
        client_infos: Vec<ServiceWorkerClientInfo>,
    ) {
        let global = promise.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();
        // Note: the spec orders window clients by most-recent focus;
        // the constellation does not track focus order, so clients are
        // resolved in pipeline enumeration order.
        let clients: Vec<DomRoot<Client>> = client_infos
            .into_iter()
            .map(|info| self.make_client(cx, &global, info))
            .collect();
        promise.resolve_native(cx, &clients);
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
        let Ok(callback) = GenericCallback::new(move |message| {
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
        }) else {
            warn!("Failed to create Clients.get callback.");
            promise.resolve_native(cx, &());
            return promise;
        };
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

    /// <https://w3c.github.io/ServiceWorker/#dom-clients-matchall>
    fn MatchAll(&self, cx: &mut JSContext, options: &ClientQueryOptions) -> RootedPromise {
        // Step 1: Let promise be a new promise.
        let global = self.global();
        let promise = Promise::new(cx, &global);
        // Step 2: Run the following steps in parallel: invoke Get the
        // Clients with this service worker's registration and options
        // (performed by the service worker manager and constellation).
        // The per-request callback captures this call's own promise, as
        // in `Get`, so out-of-order replies cannot resolve each other.
        let mut trusted_promise: Option<TrustedPromise> = Some(TrustedPromise::new(&promise));
        let response_listener = Trusted::new(self);
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let Ok(callback) = GenericCallback::new(move |message| {
            let Some(trusted_promise) = trusted_promise.take() else {
                return error!("Callback for Clients.matchAll called twice.");
            };
            let response_listener = response_listener.clone();
            // A callback failure resolves with the empty list: the
            // worker simply appears to have no clients.
            let client_infos = match message {
                Ok(inner) => inner,
                Err(err) => {
                    error!("Error in Clients.matchAll callback {:?}.", err);
                    Vec::new()
                },
            };
            task_source.queue(task!(resolve_match_all_clients_promise: move |cx| {
                let promise = trusted_promise.root(cx);
                let clients = response_listener.root();
                clients.resolve_match_all_promise(cx, promise, client_infos)
            }));
        }) else {
            warn!("Failed to create Clients.matchAll callback.");
            promise.resolve_native(cx, &Vec::<DomRoot<Client>>::new());
            return promise;
        };
        let client_type = match options.type_ {
            ClientType::Window => ServiceWorkerClientType::Window,
            ClientType::Worker => ServiceWorkerClientType::Worker,
            ClientType::Sharedworker => ServiceWorkerClientType::SharedWorker,
            ClientType::All => ServiceWorkerClientType::All,
        };
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::MatchAllClients {
                worker_id: self.worker_id,
                include_uncontrolled: options.includeUncontrolled,
                client_type,
                callback,
            })
            .is_err()
        {
            warn!("Failed to send MatchAllClients to the service worker manager.");
            promise.resolve_native(cx, &Vec::<DomRoot<Client>>::new());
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
        // rejected with a TypeError here. That is not where the spec
        // rejects them (they would only fail later, when navigating
        // the new context, after the activation check), so doing it
        // here means a TypeError takes precedence over the
        // InvalidAccessError of step 4; that precedence is what the
        // `clients-openwindow-invalid-url` WPT in this repository
        // expects, so it is kept deliberately.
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
        // TODO: not implemented. Transient activation lives on
        // `Window` objects in script threads, and no signal of it
        // reaches a service worker (neither the service worker
        // manager nor the constellation records Window activation),
        // so there is nothing truthful to consult here yet. Rather
        // than reject unconditionally, the decision is left to the
        // opening request itself (the embedder may refuse the new
        // webview, which resolves the promise with null below).
        // Add the step 4 check once same-origin Window activation is
        // observable from here.

        // Steps 5-7: Create a new top-level browsing context and
        // navigate it to url. The service worker manager and the
        // constellation perform this and answer through a
        // per-request callback, so this event loop does not block
        // waiting for them; the promise is settled in a task queued
        // when the callback fires.
        let scope_origin = service_worker_global.scope_url().origin();
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let mut state = Some((
            TrustedPromise::new(&promise),
            self.swmanager_sender.clone(),
            self.worker_id,
            scope_origin,
        ));
        let response_callback = GenericCallback::<Option<OpenWindowResult>>::new(move |message| {
            let Some((trusted_promise, swmanager_sender, worker_id, scope_origin)) = state.take()
            else {
                return;
            };
            let opened = match message {
                Ok(opened) => opened,
                Err(_) => None,
            };
            task_source.queue(task!(settle_open_window: move |cx| {
                let promise = trusted_promise.root(cx);
                match opened {
                    // Step 7.7.2-3: Create a WindowClient for the
                    // new context and resolve promise with it. The
                    // client's id is the pipeline the constellation
                    // created for it, so distinct windows have
                    // distinct ids.
                    Some(opened) if opened.url.origin() == scope_origin => {
                        let global = promise.global();
                        let window_client = WindowClient::new(
                            cx,
                            &global,
                            swmanager_sender,
                            opened.url,
                            FrameType::Top_level,
                            worker_id,
                            opened.pipeline_id,
                            format!("{}", opened.pipeline_id).into(),
                        );
                        promise.resolve_native(cx, &Some(window_client));
                    },
                    // Step 7.7.1: If the new context's storage key
                    // is not equal to this service worker
                    // registration's storage key (approximated here
                    // by origin), or no window was opened (e.g.
                    // the embedder refused), resolve promise with
                    // null.
                    _ => {
                        promise.resolve_native(cx, &None::<DomRoot<WindowClient>>);
                    },
                }
            }));
        });
        let sent = match response_callback {
            Ok(response_callback) => self
                .swmanager_sender
                .send(ServiceWorkerMsg::OpenWindow {
                    worker_id: self.worker_id,
                    url: parsed_url,
                    response_callback,
                })
                .is_ok(),
            Err(_) => false,
        };
        if !sent {
            // The request never reached the manager, so no callback
            // will fire; no window was opened.
            promise.resolve_native(cx, &None::<DomRoot<WindowClient>>);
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
