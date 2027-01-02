/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::JSObject;
use js::rust::{CustomAutoRooterGuard, HandleValue};
use script_bindings::error::ErrorResult;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::GenericSender;
use servo_base::id::{PipelineId, ServiceWorkerId};
use servo_constellation_traits::ServiceWorkerMsg;
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::ClientBinding::{
    ClientMethods, ClientType, FrameType,
};
use crate::dom::bindings::codegen::Bindings::MessagePortBinding::StructuredSerializeOptions;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::bindings::structuredclone;
use crate::dom::globalscope::GlobalScope;

#[dom_struct]
pub(crate) struct Client {
    reflector_: Reflector,

    /// <https://w3c.github.io/ServiceWorker/#dfn-service-worker-client-service-worker-client>
    /// Note: client concept implemented via messaging with the service worker manager.
    #[no_trace]
    swmanager_sender: GenericSender<ServiceWorkerMsg>,

    #[no_trace]
    url: ServoUrl,

    /// <https://w3c.github.io/ServiceWorker/#dfn-service-worker-client-frame-type>
    frame_type: FrameType,

    #[no_trace]
    worker_id: ServiceWorkerId,

    /// The pipeline of the client this object represents. Messages sent
    /// through `postMessage` are delivered to that client's own script
    /// thread and global object.
    #[no_trace]
    pipeline_id: PipelineId,

    /// <https://w3c.github.io/ServiceWorker/#dfn-service-worker-client-id>
    /// The client's own opaque id (the `Display` form of its `PipelineId`),
    /// not the id of the service worker that obtained this object.
    id: DOMString,

    /// <https://w3c.github.io/ServiceWorker/#dom-client-type>
    client_type: ClientType,
}

impl Client {
    pub(crate) fn new_inherited(
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        url: ServoUrl,
        frame_type: FrameType,
        worker_id: ServiceWorkerId,
        pipeline_id: PipelineId,
        id: DOMString,
        client_type: ClientType,
    ) -> Client {
        Client {
            reflector_: Reflector::new(),
            swmanager_sender,
            url,
            frame_type,
            worker_id,
            pipeline_id,
            id,
            client_type,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        url: ServoUrl,
        frame_type: FrameType,
        worker_id: ServiceWorkerId,
        pipeline_id: PipelineId,
        id: DOMString,
        client_type: ClientType,
    ) -> DomRoot<Client> {
        reflect_dom_object(
            cx,
            Box::new(Client::new_inherited(
                swmanager_sender,
                url,
                frame_type,
                worker_id,
                pipeline_id,
                id,
                client_type,
            )),
            global,
        )
    }

    pub(crate) fn swmanager_sender(&self) -> &GenericSender<ServiceWorkerMsg> {
        &self.swmanager_sender
    }

    pub(crate) fn worker_id(&self) -> ServiceWorkerId {
        self.worker_id
    }

    pub(crate) fn pipeline_id(&self) -> PipelineId {
        self.pipeline_id
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-client-postmessage-message-options>
    fn post_message_impl(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        // Step 1: Let contextObject be this.
        // Note: we're passing the worker id in the message to track contextObject.

        let data = structuredclone::write(cx, message, Some(transfer))?;
        // The message is delivered to the destination client's own script
        // thread (by pipeline), where its ServiceWorkerContainer dispatches
        // the message event in the client's global object.
        self.swmanager_sender
            .send(ServiceWorkerMsg::ForwardWorkerMessage {
                data,
                source: self.worker_id,
                destination_pipeline_id: self.pipeline_id,
            })
            .map_err(|_| {
                Error::Type(c"Failed to send message to service worker manager".to_owned())
            })
    }
}

impl ClientMethods<crate::DomTypeHolder> for Client {
    /// <https://w3c.github.io/ServiceWorker/#dom-client-postmessage>
    fn PostMessage(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        self.post_message_impl(cx, message, transfer)
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-client-postmessage-message-options>
    fn PostMessage_(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        options: &StructuredSerializeOptions,
    ) -> ErrorResult {
        auto_root!(&in(cx) let guard =
            options
                .transfer
                .iter()
                .map(|js| js.get())
                .collect::<Vec<_>>());
        self.post_message_impl(cx, message, guard)
    }

    /// <https://w3c.github.io/ServiceWorker/#client-url-attribute>
    fn Url(&self) -> USVString {
        USVString(self.url.as_str().to_owned())
    }

    /// <https://w3c.github.io/ServiceWorker/#client-frametype>
    fn FrameType(&self) -> FrameType {
        self.frame_type
    }

    /// <https://w3c.github.io/ServiceWorker/#client-id>
    fn Id(&self) -> DOMString {
        self.id.clone()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-client-type>
    fn Type(&self) -> ClientType {
        self.client_type
    }
}
