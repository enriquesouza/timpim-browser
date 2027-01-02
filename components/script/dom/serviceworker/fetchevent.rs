/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::{Dom, DomRoot};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::ExtendableEventBinding::ExtendableEventMethods;
use crate::dom::bindings::codegen::Bindings::FetchEventBinding::{
    FetchEventInit, FetchEventMethods,
};
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::extendableevent::ExtendableEvent;
use crate::dom::fetch::request::Request;
use crate::dom::globalscope::GlobalScope;
use crate::dom::serviceworkerglobalscope::ServiceWorkerGlobalScope;
use crate::dom::{Promise, RootedPromise, TracedPromise};

/// <https://w3c.github.io/ServiceWorker/#fetchevent-interface>
#[dom_struct]
pub(crate) struct FetchEvent {
    event: ExtendableEvent,
    /// <https://w3c.github.io/ServiceWorker/#fetch-event-request>
    request: Dom<Request>,
    /// <https://w3c.github.io/ServiceWorker/#fetch-event-client-id>
    client_id: DOMString,
    /// <https://w3c.github.io/ServiceWorker/#fetch-event-resulting-client-id>
    resulting_client_id: DOMString,
    /// <https://w3c.github.io/ServiceWorker/#fetch-event-replaces-client-id>
    replaces_client_id: DOMString,
    /// <https://w3c.github.io/ServiceWorker/#fetch-event-handled>
    handled: TracedPromise,
    /// The promise passed to `respondWith`, if it was called.
    respond_with_promise: RefCell<Option<TracedPromise>>,
    /// Whether the event is currently being dispatched by the user agent,
    /// and thus accepting a `respondWith` call.
    accepting_respond_with: Cell<bool>,
}

impl FetchEvent {
    fn new_with_proto(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        request: DomRoot<Request>,
        client_id: DOMString,
        resulting_client_id: DOMString,
        replaces_client_id: DOMString,
        handled: Option<TracedPromise>,
    ) -> DomRoot<Self> {
        let global = worker.upcast::<GlobalScope>();
        let handled = handled.unwrap_or_else(|| Promise::new_resolved(cx, global, ()).to_traced());
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                event: ExtendableEvent::new_inherited(),
                request: Dom::from_ref(&*request),
                client_id,
                resulting_client_id,
                replaces_client_id,
                handled,
                respond_with_promise: RefCell::new(None),
                accepting_respond_with: Cell::new(false),
            }),
            worker,
            proto,
        );
        ev.upcast::<Event>().init_event(type_, bubbles, cancelable);
        ev
    }

    /// Create the event for a fetch being handled by this worker.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        request: DomRoot<Request>,
        client_id: DOMString,
        resulting_client_id: DOMString,
        replaces_client_id: DOMString,
        handled: Option<TracedPromise>,
    ) -> DomRoot<Self> {
        Self::new_with_proto(
            cx,
            worker,
            None,
            atom!("fetch"),
            false,
            true,
            request,
            client_id,
            resulting_client_id,
            replaces_client_id,
            handled,
        )
    }

    pub(crate) fn set_accepting_respond_with(&self, accepting: bool) {
        self.accepting_respond_with.set(accepting);
    }

    /// Take the promise passed to `respondWith`, if any.
    pub(crate) fn take_respond_with_promise(&self) -> Option<TracedPromise> {
        self.respond_with_promise.take()
    }
}

impl FetchEventMethods<crate::DomTypeHolder> for FetchEvent {
    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-fetchevent>
    fn Constructor(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &FetchEventInit,
    ) -> DomRoot<Self> {
        let bubbles = init.parent.parent.bubbles;
        let cancelable = init.parent.parent.cancelable;
        Self::new_with_proto(
            cx,
            worker,
            proto,
            Atom::from(type_),
            bubbles,
            cancelable,
            DomRoot::from_ref(&*init.request),
            init.clientId.clone(),
            init.resultingClientId.clone(),
            init.replacesClientId.clone(),
            init.handled.clone(),
        )
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-request>
    fn Request(&self) -> DomRoot<Request> {
        DomRoot::from_ref(&*self.request)
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-clientid>
    fn ClientId(&self) -> DOMString {
        self.client_id.clone()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-resultingclientid>
    fn ResultingClientId(&self) -> DOMString {
        self.resulting_client_id.clone()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-replacesclientid>
    fn ReplacesClientId(&self) -> DOMString {
        self.replaces_client_id.clone()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-handled>
    fn Handled(&self, cx: &mut JSContext) -> RootedPromise {
        self.handled.root(cx)
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-respondwith>
    fn RespondWith(&self, cx: &mut JSContext, r: &Promise) -> ErrorResult {
        // Step 1: If this's dispatch flag is unset, throw an InvalidStateError.
        if !self.accepting_respond_with.get() {
            return Err(Error::InvalidState(None));
        }
        // Step 2: If this's respond-with entered flag is set, throw an
        // InvalidStateError.
        if self.respond_with_promise.borrow().is_some() {
            return Err(Error::InvalidState(None));
        }
        *self.respond_with_promise.borrow_mut() = Some(r.duplicate(cx).to_traced());
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
