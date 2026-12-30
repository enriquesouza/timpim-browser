/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::GenericSender;
use servo_base::id::ServiceWorkerId;
use servo_constellation_traits::ServiceWorkerMsg;

use crate::dom::bindings::codegen::Bindings::ClientsBinding::ClientsMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::globalscope::GlobalScope;
use crate::dom::{Promise, RootedPromise};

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
}

impl ClientsMethods<crate::DomTypeHolder> for Clients {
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
