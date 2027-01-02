/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::WindowClientBinding::WindowClientMethods;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::root::DomRoot;
use script_bindings::str::USVString;
use servo_base::generic_channel::{GenericCallback, GenericSender};
use servo_base::id::{PipelineId, ServiceWorkerId};
use servo_constellation_traits::{
    NavigateWindowClientResult, ServiceWorkerClientFrameType, ServiceWorkerClientInfo,
    ServiceWorkerMsg,
};
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::ClientBinding::{ClientType, FrameType};
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentVisibilityState;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::TrustedPromise;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::client::Client;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::serviceworker::serviceworkerglobalscope::ServiceWorkerGlobalScope;
use crate::realms::enter_auto_realm;

fn frame_type_from_constellation(frame_type: ServiceWorkerClientFrameType) -> FrameType {
    match frame_type {
        ServiceWorkerClientFrameType::Auxiliary => FrameType::Auxiliary,
        ServiceWorkerClientFrameType::TopLevel => FrameType::Top_level,
        ServiceWorkerClientFrameType::Nested => FrameType::Nested,
        ServiceWorkerClientFrameType::None => FrameType::None,
    }
}

#[dom_struct]
pub(crate) struct WindowClient {
    client: Client,

    /// <https://w3c.github.io/ServiceWorker/#windowclient-focused>
    focused: bool,

    /// <https://w3c.github.io/ServiceWorker/#windowclient-visibilitystate>
    visibility_state: DocumentVisibilityState,
}

impl WindowClient {
    #[allow(clippy::too_many_arguments)]
    fn new_inherited(
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        url: ServoUrl,
        frame_type: FrameType,
        worker_id: ServiceWorkerId,
        pipeline_id: PipelineId,
        id: DOMString,
        focused: bool,
        visible: bool,
    ) -> WindowClient {
        let visibility_state = if visible {
            DocumentVisibilityState::Visible
        } else {
            DocumentVisibilityState::Hidden
        };
        WindowClient {
            client: Client::new_inherited(
                swmanager_sender,
                url,
                frame_type,
                worker_id,
                pipeline_id,
                id,
                ClientType::Window,
            ),
            focused,
            visibility_state,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        url: ServoUrl,
        frame_type: FrameType,
        worker_id: ServiceWorkerId,
        pipeline_id: PipelineId,
        id: DOMString,
        focused: bool,
        visible: bool,
    ) -> DomRoot<WindowClient> {
        reflect_dom_object(
            cx,
            Box::new(WindowClient::new_inherited(
                swmanager_sender,
                url,
                frame_type,
                worker_id,
                pipeline_id,
                id,
                focused,
                visible,
            )),
            global,
        )
    }
}

impl WindowClientMethods<crate::DomTypeHolder> for WindowClient {
    /// <https://w3c.github.io/ServiceWorker/#windowclient-visibilitystate>
    fn VisibilityState(&self) -> DocumentVisibilityState {
        self.visibility_state
    }

    /// <https://w3c.github.io/ServiceWorker/#windowclient-focused>
    fn Focused(&self) -> bool {
        self.focused
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-windowclient-focus>
    fn Focus(&self, cx: &mut JSContext) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        if !global.is::<ServiceWorkerGlobalScope>() {
            promise.reject_error(
                cx,
                Error::InvalidAccess(Some("focus called outside a service worker".to_owned())),
            );
            return promise;
        }

        let swmanager_sender = self.client.swmanager_sender().clone();
        let worker_id = self.client.worker_id();
        let pipeline_id = self.client.pipeline_id();
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let mut state = Some((
            TrustedPromise::new(&promise),
            swmanager_sender.clone(),
            worker_id,
        ));
        let response_callback =
            GenericCallback::<Option<ServiceWorkerClientInfo>>::new(move |message| {
                let Some((trusted_promise, swmanager_sender, worker_id)) = state.take() else {
                    return;
                };
                let focused_info = match message {
                    Ok(info) => info,
                    Err(err) => {
                        error!("Error in WindowClient.focus callback {:?}.", err);
                        None
                    },
                };
                task_source.queue(task!(settle_window_client_focus: move |cx| {
                    let promise = trusted_promise.root(cx);
                    let global = promise.global();
                    let mut realm = enter_auto_realm(cx, &*global);
                    let cx = &mut realm.current_realm();
                    match focused_info {
                        Some(info) => {
                            let window_client = WindowClient::new(
                                cx,
                                &global,
                                swmanager_sender,
                                info.url,
                                frame_type_from_constellation(info.frame_type),
                                worker_id,
                                info.pipeline_id,
                                info.id.into(),
                                info.focused,
                                info.visible,
                            );
                            promise.resolve_native(cx, &window_client);
                        },
                        None => {
                            promise.reject_error(
                                cx,
                                Error::InvalidAccess(Some(
                                    "Failed to focus window client".to_owned(),
                                )),
                            );
                        },
                    }
                }));
            });

        let sent = match response_callback {
            Ok(response_callback) => swmanager_sender
                .send(ServiceWorkerMsg::FocusWindowClient {
                    worker_id,
                    pipeline_id,
                    response_callback,
                })
                .is_ok(),
            Err(_) => false,
        };
        if !sent {
            warn!("Failed to send FocusWindowClient to the service worker manager.");
            promise.reject_error(
                cx,
                Error::InvalidAccess(Some("Failed to focus window client".to_owned())),
            );
        }

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-windowclient-navigate>
    fn Navigate(&self, cx: &mut JSContext, url: USVString) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 1-2: Parse url against relevant settings object's API base URL.
        let base_url = global.api_base_url();
        let parsed_url = match ServoUrl::parse_with_base(Some(&base_url), url.as_ref()) {
            Ok(parsed_url) => parsed_url,
            Err(_) => {
                promise.reject_error(
                    cx,
                    Error::Type(c"Failed to parse URL for navigate".to_owned()),
                );
                return promise;
            },
        };

        // Step 3: Reject `about:blank` and non-http(s) URLs with TypeError.
        let is_about_blank = parsed_url.scheme() == "about" && parsed_url.path() == "blank";
        if is_about_blank || !matches!(parsed_url.scheme(), "http" | "https") {
            promise.reject_error(
                cx,
                Error::Type(c"URL is not a valid URL for navigate".to_owned()),
            );
            return promise;
        }

        if !global.is::<ServiceWorkerGlobalScope>() {
            promise.reject_error(
                cx,
                Error::Type(c"navigate called outside a service worker".to_owned()),
            );
            return promise;
        }

        let swmanager_sender = self.client.swmanager_sender().clone();
        let worker_id = self.client.worker_id();
        let pipeline_id = self.client.pipeline_id();
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let mut state = Some((
            TrustedPromise::new(&promise),
            swmanager_sender.clone(),
            worker_id,
        ));
        let response_callback =
            GenericCallback::<NavigateWindowClientResult>::new(move |message| {
                let Some((trusted_promise, swmanager_sender, worker_id)) = state.take() else {
                    return;
                };
                let outcome = match message {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        error!("Error in WindowClient.navigate callback {:?}.", err);
                        NavigateWindowClientResult::Failed
                    },
                };
                task_source.queue(task!(settle_window_client_navigate: move |cx| {
                    let promise = trusted_promise.root(cx);
                    let global = promise.global();
                    let mut realm = enter_auto_realm(cx, &*global);
                    let cx = &mut realm.current_realm();
                    match outcome {
                        NavigateWindowClientResult::Navigated(info) => {
                            let window_client = WindowClient::new(
                                cx,
                                &global,
                                swmanager_sender,
                                info.url,
                                frame_type_from_constellation(info.frame_type),
                                worker_id,
                                info.pipeline_id,
                                info.id.into(),
                                info.focused,
                                info.visible,
                            );
                            promise.resolve_native(cx, &Some(window_client));
                        },
                        NavigateWindowClientResult::CrossOrigin => {
                            promise.resolve_native(cx, &None::<DomRoot<WindowClient>>);
                        },
                        NavigateWindowClientResult::Failed => {
                            promise.reject_error(
                                cx,
                                Error::Type(c"Failed to navigate window client".to_owned()),
                            );
                        },
                    }
                }));
            });

        let sent = match response_callback {
            Ok(response_callback) => swmanager_sender
                .send(ServiceWorkerMsg::NavigateWindowClient {
                    worker_id,
                    pipeline_id,
                    url: parsed_url,
                    response_callback,
                })
                .is_ok(),
            Err(_) => false,
        };
        if !sent {
            warn!("Failed to send NavigateWindowClient to the service worker manager.");
            promise.reject_error(
                cx,
                Error::Type(c"Failed to navigate window client".to_owned()),
            );
        }

        promise
    }
}
